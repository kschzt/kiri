//! One session per `kiri` command. Every compile that Cargo starts asks it, so what is
//! slow to set up is set up once: the store connection, digests, the compiler's identity.
//!
//! It is a process of its own, because uploads may go on after the command has ended.
use super::wire::{recv, send, Reply};
use crate::worker::{
    executor::{when_idle, Request, Run},
    limit, serve,
    services::{ci, Services},
    Host, Streams,
};
use anyhow::Result;
use std::{
    cell::RefCell,
    env, fs, io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{Condvar, Mutex},
    thread,
};
use tempfile::TempDir;
use tokio::io::{unix::AsyncFd, Interest};

/// The command's end of the session.
pub(super) struct Session {
    endpoint: PathBuf,
    link: UnixStream,
}

impl Session {
    /// Call this before starting any thread: it forks.
    pub(super) fn start() -> Result<Self> {
        let dir = tempfile::Builder::new().prefix("kiri-").tempdir()?;
        let endpoint = dir.path().join("session");
        let listener = UnixListener::bind(&endpoint)?;
        let (link, theirs) = UnixStream::pair()?;
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error().into()),
            0 => {
                detach(&[listener.as_raw_fd(), theirs.as_raw_fd()]);
                // If it cannot start, every compile does its work by itself.
                if let Ok(services) = Services::for_session() {
                    listen(&services, &listener, theirs, dir);
                }
                unsafe { libc::_exit(0) }
            }
            _ => {}
        }
        let _ = dir.keep(); // the session removes it
        Ok(Self { endpoint, link })
    }

    pub(super) fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Cargo has ended. A machine that runs CI may be gone in a moment, so wait
    /// there until the store has everything; elsewhere the session goes on alone.
    pub(super) fn finish(mut self) {
        let _ = (|| -> Result<()> {
            send(&mut self.link, &())?;
            let (said, left): (String, usize) = recv(&mut self.link)?;
            tell(&said);
            if ci() && left > 0 {
                let s = if left == 1 { "" } else { "s" };
                tell(&format!("saving {left} result{s} to the store"));
                tell(&recv::<String>(&mut self.link)?);
            }
            Ok(())
        })();
    }
}
fn tell(text: &str) {
    if !text.is_empty() {
        eprintln!("kiri: {text}");
    }
}

/// Keep nothing of the caller's: a pipe, a lock or a directory it waits for.
fn detach(keep: &[RawFd]) {
    unsafe {
        libc::setsid();
        // Results that wait for their upload are open files.
        let mut files: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) == 0 {
            files.rlim_cur = files.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &files);
        }
    }
    let _ = env::set_current_dir("/");
    if let Ok(null) = fs::File::options().read(true).write(true).open("/dev/null") {
        for fd in 0..3 {
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
    let open: Vec<RawFd> = fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    for fd in open {
        if fd > 2 && !keep.contains(&fd) {
            unsafe { libc::close(fd) };
        }
    }
}

#[derive(Default)]
struct State {
    served: u32,
    restored: u32,
    active: usize,
}

/// Ends the process when the command has ended and all uploads are done.
fn listen(services: &Services, listener: &UnixListener, mut command: UnixStream, dir: TempDir) {
    let (state, changed) = (&Mutex::new(State::default()), &Condvar::new());
    thread::scope(|scope| {
        scope.spawn(move || {
            for conn in listener.incoming() {
                let mut s = state.lock().unwrap();
                let Ok(conn) = conn else { continue };
                s.served += 1;
                s.active += 1;
                scope.spawn(move || {
                    // Whatever goes wrong, Cargo's process sees the end of the stream
                    // and does the work itself.
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        answer(services, conn, || state.lock().unwrap().restored += 1)
                    }));
                    state.lock().unwrap().active -= 1;
                    changed.notify_all();
                });
            }
        });
        let asked = recv::<()>(&mut command).is_ok();
        let mut s = state.lock().unwrap();
        if asked {
            let _ = send(&mut command, &(services.events.take_said(), s.active));
        }
        while s.active > 0 {
            s = changed.wait(s).unwrap();
        }
        let event = serde_json::json!({"phase":"session","pid":std::process::id(),"served":s.served,"restored":s.restored,"stores":services.stores.stats()});
        services.events.note_session(event);
        drop(s);
        let _ = send(&mut command, &services.events.take_said());
        drop(dir);
        when_idle(limit::keep);
        // The listener still waits. Whoever connects now finds no session.
        unsafe { libc::_exit(0) }
    });
}

fn answer(services: &Services, conn: UnixStream, restored: impl FnMut()) -> Result<()> {
    let conn = RefCell::new(Some(conn));
    let mut asker = Asker { conn, restored };
    let request = asker.recv()?;
    if !serve(services, &request, &mut asker)? {
        asker.send(&Reply::NotReused)?;
    }
    Ok(())
}
/// The process that Cargo started for one command.
struct Asker<F> {
    conn: RefCell<Option<UnixStream>>,
    restored: F,
}
impl<F> Asker<F> {
    fn send(&self, reply: &Reply) -> io::Result<()> {
        send(
            self.conn
                .borrow_mut()
                .as_mut()
                .ok_or(io::ErrorKind::NotConnected)?,
            reply,
        )
    }
    fn recv<T: serde::de::DeserializeOwned>(&self) -> io::Result<T> {
        recv(
            self.conn
                .borrow_mut()
                .as_mut()
                .ok_or(io::ErrorKind::NotConnected)?,
        )
    }
}
impl<F: FnMut()> Host for Asker<F> {
    /// It owns the terminal, the signals and Cargo's job tokens, so it starts the
    /// compiler. If it goes away, so does this run.
    fn run(&mut self, request: &Request) -> io::Result<Run> {
        self.send(&Reply::Run(request.clone()))?;
        let (status, stdout, stderr, cost) = self.recv()?;
        Ok(Run {
            status: ExitStatus::from_raw(status),
            stdout,
            stderr,
            cost,
            printed: true,
        })
    }
    /// It sends nothing while it waits, so all there is to read is the end.
    async fn gone(&self) {
        let conn = self.conn.borrow().as_ref().map(UnixStream::try_clone);
        // Safety: the registration owns the stream, so the descriptor stays open.
        let watch = |c| unsafe { AsyncFd::register_with_interest(c, Interest::READABLE) };
        let conn = conn.and_then(|c| watch(c.ok()?).ok());
        match conn {
            Some(conn) => drop(conn.readable().await),
            None => std::future::pending().await,
        }
    }
    fn done(
        &mut self,
        status: ExitStatus,
        unsaid: Option<Streams>,
        restored: bool,
    ) -> io::Result<()> {
        if restored {
            (self.restored)();
        }
        self.send(&Reply::Done(status.into_raw(), unsaid))?;
        self.conn.take();
        Ok(())
    }
    fn later(&mut self, work: impl FnOnce()) {
        work();
    }
}
