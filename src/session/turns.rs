//! With remote workers Cargo starts more commands than this machine has processors, as most of
//! them only wait. Those that run here after all take turns.
use crate::worker::executor::Request;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write},
    os::fd::{AsRawFd, RawFd},
    path::PathBuf,
    process::id,
    sync::Mutex,
    thread::available_parallelism,
    time::Duration,
};

/// A command with this has its turn, and what it starts needs none.
pub const TURN: &str = "KIRI_TURN";
/// How often to look whether a token was lost.
const LOOK: Duration = Duration::from_millis(100);

/// A pipe with one token for each processor.
pub struct Turns {
    tokens: PipeReader,
    back: PipeWriter,
    /// How many commands run.
    now: Mutex<usize>,
    /// Whether Cargo's own job server allows more than there are processors, only because its
    /// commands wait elsewhere.
    more_jobs: bool,
}
/// Where another process opens the pipe.
#[derive(Serialize, Deserialize)]
pub struct Shared(PathBuf, PathBuf);
/// Until this is dropped.
pub struct Turn<'a> {
    turns: &'a Turns,
    token: Option<u8>,
}
impl Turns {
    pub fn new(more_jobs: bool) -> io::Result<Self> {
        let (tokens, mut back) = io::pipe()?;
        back.write_all(&vec![b'+'; processors()])?;
        // Those who wait look for the end of their command too.
        let set = unsafe { libc::fcntl(tokens.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            tokens,
            back,
            now: Mutex::default(),
            more_jobs,
        })
    }
    /// Wait for one, unless `caller` goes away.
    pub fn take(&self, caller: RawFd) -> io::Result<Turn<'_>> {
        loop {
            {
                let (mut now, mut token) = (self.now.lock().unwrap(), [0]);
                let token = match (&self.tokens).read(&mut token) {
                    Ok(_) => Some(token[0]),
                    Err(e) if e.kind() != ErrorKind::WouldBlock => return Err(e),
                    // Whoever had it was killed.
                    Err(_) if *now == 0 => None,
                    Err(_) => {
                        drop(now);
                        self.wait(caller)?;
                        continue;
                    }
                };
                *now += 1;
                return Ok(Turn { turns: self, token });
            }
        }
    }
    fn wait(&self, caller: RawFd) -> io::Result<()> {
        let wanted = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut both = [wanted(self.tokens.as_raw_fd()), wanted(caller)];
        unsafe { libc::poll(both.as_mut_ptr(), 2, LOOK.as_millis() as i32) };
        // It says nothing while it waits.
        match both[1].revents {
            0 => Ok(()),
            _ => Err(ErrorKind::BrokenPipe.into()),
        }
    }
}
impl Turn<'_> {
    pub fn mark(&self, request: &mut Request) {
        request.env.insert(TURN.into(), "1".into());
        // Only build scripts have it.
        if let Some(n) = request.env.get_mut(OsStr::new("NUM_JOBS")) {
            if self.turns.more_jobs {
                *n = processors().to_string().into();
            }
        }
    }
    /// A compiler takes a token for each further thread, so it needs these and not Cargo's.
    pub fn shared(&self) -> Option<Shared> {
        let at = |fd| format!("/proc/{}/fd/{fd}", id()).into();
        let turns = self.turns;
        let both = || Shared(at(turns.tokens.as_raw_fd()), at(turns.back.as_raw_fd()));
        turns.more_jobs.then(both)
    }
}
impl Shared {
    /// For `request` and what it starts, while the files are open.
    pub fn join(self, request: &mut Request) -> io::Result<(File, File)> {
        let both = (
            File::open(self.0)?,
            File::options().write(true).open(self.1)?,
        );
        let fds = [both.0.as_raw_fd(), both.1.as_raw_fd()];
        for fd in fds {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // Both names, as Cargo does: `make` changed it.
        let [from, to] = fds;
        let flags = format!("-j --jobserver-fds={from},{to} --jobserver-auth={from},{to}");
        request.env.insert("CARGO_MAKEFLAGS".into(), flags.into());
        Ok(both)
    }
}
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token {
            let _ = (&self.turns.back).write_all(&[token]);
        }
        *self.turns.now.lock().unwrap() -= 1;
    }
}
pub fn processors() -> usize {
    available_parallelism().map_or(1, usize::from)
}
/// Whether something above this command has a turn.
pub fn has_one(request: &Request) -> bool {
    request.var(TURN).is_some()
}
