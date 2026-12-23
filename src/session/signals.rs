//! While Cargo runs: a signal ends Kiri and everything below it together.
use crate::process::Process;
use anyhow::Result;
use std::{
    io::Read,
    os::fd::IntoRawFd,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Mutex,
    },
};

static PIPE: AtomicI32 = AtomicI32::new(-1);

/// If Kiri is killed outright, Cargo goes too, as it would have on its own. Elsewhere the
/// session sees to that.
#[cfg(target_os = "linux")]
pub(super) fn end_together(cargo: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let kiri = std::process::id();
    unsafe {
        cargo.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // It may have been killed before that.
            if libc::getppid() as u32 != kiri {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn end_together(_: &mut std::process::Command) {}

/// A signal that another process sent to Kiri alone, and what ran below Cargo then.
/// The terminal signals the whole group itself, so its signals are not passed on.
#[derive(Default)]
pub(super) struct Cancelled(Arc<Mutex<Option<Signalled>>>);
type Signalled = (i32, Vec<Process>);

impl Cancelled {
    pub(super) fn watch(cargo: u32) -> Result<Self> {
        extern "C" fn note(sig: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
            unsafe {
                if (*info).si_pid() != 0 && !from_terminal(sig) {
                    libc::write(PIPE.load(Ordering::Relaxed), (&raw const sig).cast(), 1);
                }
            }
        }
        let process = Process::read(cargo);
        let (mut signals, pipe) = std::os::unix::net::UnixStream::pair()?;
        PIPE.store(pipe.into_raw_fd(), Ordering::Relaxed);
        let cancelled = Self::default();
        let seen = Arc::clone(&cancelled.0);
        std::thread::spawn(move || {
            let mut sig = [0];
            while signals.read_exact(&mut sig).is_ok() {
                let sig = i32::from(sig[0]);
                // Cargo first: what it runs may want to end in its own order.
                *seen.lock().unwrap() =
                    Some((sig, process.iter().flat_map(Process::below).collect()));
                unsafe { libc::kill(cargo as i32, sig) };
            }
        });
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction =
                note as extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        }
        Ok(cancelled)
    }

    /// Cargo has ended; its compilers and tests need not go on.
    pub(super) fn finish(self) {
        if let Some((sig, rest)) = self.0.lock().unwrap().take() {
            rest.iter().for_each(|p| p.signal(sig));
        }
    }
}

/// macOS names the terminal program as the sender of what its keys send. So take these for
/// keys when the terminal would have sent them to us, and then Cargo has them too.
#[cfg(target_os = "macos")]
fn from_terminal(sig: i32) -> bool {
    if sig == libc::SIGTERM {
        return false;
    }
    unsafe {
        let tty = libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        let front = libc::tcgetpgrp(tty);
        libc::close(tty);
        front == libc::getpgrp()
    }
}
#[cfg(not(target_os = "macos"))]
fn from_terminal(_: i32) -> bool {
    false
}
