//! With remote workers Cargo starts more commands than this machine has processors, as most of
//! them only wait. Those that run here after all take turns.
use crate::worker::executor::Request;
use std::{
    io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write},
    os::fd::{AsRawFd, RawFd},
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
}
/// Until this is dropped.
pub struct Turn<'a> {
    turns: &'a Turns,
    token: Option<u8>,
}
impl Turns {
    pub fn new() -> io::Result<Self> {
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
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token {
            let _ = (&self.turns.back).write_all(&[token]);
        }
        *self.turns.now.lock().unwrap() -= 1;
    }
}
fn processors() -> usize {
    available_parallelism().map_or(1, usize::from)
}
/// Whether something above this command has a turn.
pub fn has_one(request: &Request) -> bool {
    request.var(TURN).is_some()
}
