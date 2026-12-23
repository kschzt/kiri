//! One session for each build. Every compile that Cargo starts asks it, so what is slow to
//! set up is set up once: the store connection, digests, the compiler's identity.
//!
//! It belongs to a process: to the `kiri` command, which starts it, or, if something else
//! started Cargo, to that Cargo, and then the first compile starts it. It is a process of its
//! own, because uploads may go on after the build has ended.
use super::wire::{recv, send, Ask, Reply, ENDPOINT};
use crate::{
    process::{briefly, Process},
    worker::{
        events::Events,
        executor::{when_idle, Request, Run},
        limit, serve,
        services::{ci, folder, Services},
        Host, Streams,
    },
};
use anyhow::Result;
use std::{
    env,
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{id, ExitStatus},
    sync::{Condvar, Mutex},
    thread,
    time::Duration,
};

/// Where the session of `owner` listens.
fn endpoint(owner: &Process) -> Option<PathBuf> {
    Some(folder()?.join(format!("{}-{}", owner.pid, owner.started)))
}
/// Where the session of this `kiri` command will listen.
pub(super) fn own() -> Option<PathBuf> {
    endpoint(&Process::read(id())?)
}
/// The owner of the session for this process, and where that listens.
fn place() -> Option<(Process, PathBuf)> {
    let named = || {
        let path = PathBuf::from(env::var_os(ENDPOINT)?);
        let (pid, started) = path.file_name()?.to_str()?.split_once('-')?;
        let owner = Process::read(pid.parse().ok()?)?;
        (owner.started == started).then_some((owner, path))
    };
    named().or_else(|| {
        let cargo = cargo()?;
        let path = endpoint(&cargo)?;
        Some((cargo, path))
    })
}
/// The Cargo process that started this one. Another wrapper, or a build script, may stand
/// between them.
fn cargo() -> Option<Process> {
    let cargo = env::var_os("CARGO").and_then(|p| fs::canonicalize(p).ok());
    let found = above().find(|p| cargo.is_some() && p.program() == cargo);
    found.or_else(|| above().next())
}
/// The processes that this one runs below, the nearest first.
fn above() -> impl Iterator<Item = Process> {
    let parent = Process::read(std::os::unix::process::parent_id());
    std::iter::successors(parent, |p| Process::read(p.parent))
}

/// The session for this process, which starts it if nobody has. Only one thread may exist,
/// as this forks.
pub(super) fn reach() -> Option<UnixStream> {
    let (owner, path) = place()?;
    connect(&path)
        .or_else(|_| {
            // Whether the owner is a `kiri` command, which can tell the user something at its
            // end, and which Cargo it runs.
            let command = env::var_os(ENDPOINT).is_some_and(|p| *p == *path);
            let cargo = above().find(|p| command && p.parent == owner.pid);
            start(owner, &path, cargo)
        })
        .ok()
}
/// The session for this `kiri` command, which runs `cargo`.
pub(super) fn start_for(cargo: u32, path: &Path) -> Option<UnixStream> {
    start(Process::read(id())?, path, Process::read(cargo)).ok()
}
fn connect(path: &Path) -> io::Result<UnixStream> {
    named(path, |p| UnixStream::connect(p))
}
fn start(owner: Process, path: &Path, cargo: Option<Process>) -> io::Result<UnixStream> {
    // Whoever cleans up temporary files may have removed it.
    path.parent().map_or(Ok(()), fs::create_dir_all)?;
    let turn = File::create(path.with_file_name("starting"))?;
    turn.lock()?;
    // Someone else may have been quicker.
    if let Ok(session) = connect(path) {
        return Ok(session);
    }
    let _ = fs::remove_file(path); // Of a session that was killed.
    let listener = named(path, |p| UnixListener::bind(p))?;
    let session = connect(path)?;
    drop(turn);
    match unsafe { libc::fork() } {
        -1 => {
            let _ = fs::remove_file(path);
            Err(io::Error::last_os_error())
        }
        0 => {
            detach(listener.as_raw_fd());
            // Without services everybody sees that the session is gone.
            if let Ok(services) = Services::new() {
                listen(&services, &listener, &owner, cargo, path);
            }
            unsafe { libc::_exit(0) }
        }
        _ => Ok(session),
    }
}
fn named<T>(path: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let (folder, name) = path
        .parent()
        .zip(path.file_name())
        .ok_or(io::ErrorKind::NotFound)?;
    briefly(folder, |short| f(&short.join(name)))
}

/// Cargo has ended, so tell its session. A machine that runs CI may be gone in a moment, so
/// wait there until the store has everything; elsewhere the session goes on alone.
pub(super) fn finish(path: &Path, started: Option<UnixStream>) {
    let end = |mut session: UnixStream| -> Result<()> {
        send(&mut session, &Ask::End)?;
        let (said, left): (String, usize) = recv(&mut session)?;
        tell(&said);
        if ci() && left > 0 {
            let s = if left == 1 { "" } else { "s" };
            tell(&format!("saving {left} result{s} to the store"));
            tell(&recv::<String>(&mut session)?);
        }
        Ok(())
    };
    // The same one, except if its name was gone and a compile started another.
    for session in [connect(path).ok(), started].into_iter().flatten() {
        let _ = end(session);
    }
}
pub(super) fn tell(text: &str) {
    if !text.is_empty() {
        eprintln!("kiri: {text}");
    }
}

/// Keep nothing of the caller's: a pipe, a lock or a directory it waits for.
fn detach(keep: RawFd) {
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
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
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
        if fd > 2 && fd != keep {
            unsafe { libc::close(fd) };
        }
    }
}

#[derive(Default)]
struct State {
    served: u32,
    restored: u32,
    active: usize,
    ended: bool,
    /// The `kiri` command, once its Cargo has ended.
    command: Option<UnixStream>,
}
/// How often to look whether the owner still runs.
const LOOK: Duration = Duration::from_millis(100);

/// Ends the process when its owner has ended and all uploads are done.
/// `cargo`: the one that a `kiri` command runs.
fn listen(
    services: &Services,
    listener: &UnixListener,
    owner: &Process,
    cargo: Option<Process>,
    path: &Path,
) {
    let (state, changed) = (&Mutex::new(State::default()), &Condvar::new());
    let command = cargo.is_some();
    thread::scope(|scope| {
        scope.spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                scope.spawn(move || {
                    answer(services, conn, state, command);
                    changed.notify_all();
                });
            }
        });
        let mut s = state.lock().unwrap();
        while s.command.is_none() && owner.runs() {
            s = changed.wait_timeout(s, LOOK).unwrap().0;
        }
        let _ = fs::remove_file(path);
        let mut command = s.command.take();
        if let (None, Some(cargo)) = (&command, cargo) {
            // `kiri` was killed. Linux has ended its Cargo then, macOS has not.
            cargo.signal(libc::SIGKILL);
        }
        if let Some(command) = &mut command {
            let _ = send(command, &(services.events.take_said(), s.active));
        }
        while s.active > 0 {
            s = changed.wait(s).unwrap();
        }
        if s.served == 0 {
            // Everything was fresh.
            unsafe { libc::_exit(0) }
        }
        let event = serde_json::json!({"phase":"session","pid":id(),"served":s.served,"restored":s.restored});
        services.events.note_session(event);
        drop(s);
        if let Some(command) = &mut command {
            let _ = send(command, &services.events.take_said());
        }
        drop(command);
        when_idle(limit::keep);
        // The listener still waits. Whoever connects now finds no session.
        unsafe { libc::_exit(0) }
    });
}

fn answer(services: &Services, mut conn: UnixStream, state: &Mutex<State>, command: bool) {
    let request = match recv(&mut conn) {
        Ok(Ask::Do(request)) => request,
        Ok(Ask::End) => {
            let mut s = state.lock().unwrap();
            if !s.ended {
                (s.ended, s.command) = (true, Some(conn));
            }
            return;
        }
        Err(_) => return,
    };
    let mut asker = Asker {
        conn: Some(conn),
        state,
        // Cargo hides what a build script prints.
        shown: (!command && !request.script).then_some(&services.events),
    };
    {
        let mut s = state.lock().unwrap();
        s.served += 1;
        s.active += 1;
    }
    // Whatever goes wrong, Cargo's process sees the end of the stream and does the work itself.
    let _ = catch_unwind(AssertUnwindSafe(move || {
        if !serve(services, &request, &mut asker)? {
            asker.send(&Reply::NotReused)?;
        }
        io::Result::Ok(())
    }));
    state.lock().unwrap().active -= 1;
}
/// The process that Cargo started for one command.
struct Asker<'a> {
    conn: Option<UnixStream>,
    state: &'a Mutex<State>,
    /// If the user sees what it prints: what to tell.
    shown: Option<&'a Events>,
}
impl Asker<'_> {
    fn conn(&mut self) -> io::Result<&mut UnixStream> {
        Ok(self.conn.as_mut().ok_or(io::ErrorKind::NotConnected)?)
    }
    fn send(&mut self, reply: &Reply) -> io::Result<()> {
        send(self.conn()?, reply)
    }
}
impl Host for Asker<'_> {
    /// It owns the terminal, the signals and Cargo's job tokens, so it starts the
    /// compiler. If it goes away, so does this run.
    fn run(&mut self, request: &Request) -> io::Result<Run> {
        self.send(&Reply::Run(request.clone()))?;
        let (status, stdout, stderr, cost) = recv(self.conn()?)?;
        Ok(Run {
            status: ExitStatus::from_raw(status),
            stdout,
            stderr,
            cost,
        })
    }
    fn done(&mut self, status: ExitStatus, restored: Option<Streams>) -> io::Result<()> {
        if restored.is_some() {
            self.state.lock().unwrap().restored += 1;
        }
        let said = self.shown.map(Events::take_said).unwrap_or_default();
        self.send(&Reply::Done(status.into_raw(), restored, said))?;
        self.conn.take();
        Ok(())
    }
}
