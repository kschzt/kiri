//! While Cargo runs: a signal ends Kiri and everything below it together.
use anyhow::Result;
use std::{
    fs,
    io::Read,
    os::fd::IntoRawFd,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Mutex,
    },
};

static PIPE: AtomicI32 = AtomicI32::new(-1);

/// If Kiri is killed outright, Cargo goes too, as it would have on its own.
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

/// A signal that another process sent to Kiri alone, and what ran below Cargo then.
/// The terminal signals the whole group itself, so its signals are not passed on.
#[derive(Default)]
pub(super) struct Cancelled(Arc<Mutex<Option<Signalled>>>);
type Signalled = (i32, Vec<Process>);

impl Cancelled {
    pub(super) fn watch(cargo: u32) -> Result<Self> {
        extern "C" fn note(sig: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
            unsafe {
                if (*info).si_pid() != 0 {
                    libc::write(PIPE.load(Ordering::Relaxed), (&raw const sig).cast(), 1);
                }
            }
        }
        let (mut signals, pipe) = std::os::unix::net::UnixStream::pair()?;
        PIPE.store(pipe.into_raw_fd(), Ordering::Relaxed);
        let cancelled = Self::default();
        let seen = Arc::clone(&cancelled.0);
        std::thread::spawn(move || {
            let mut sig = [0];
            while signals.read_exact(&mut sig).is_ok() {
                let sig = i32::from(sig[0]);
                // Cargo first: what it runs may want to end in its own order.
                *seen.lock().unwrap() = Some((sig, below(cargo)));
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
            for p in rest
                .iter()
                .filter(|p| Process::read(p.pid).as_ref() == Some(p))
            {
                unsafe { libc::kill(p.pid as i32, sig) };
            }
        }
    }
}

#[derive(PartialEq)]
struct Process {
    pid: u32,
    started: String,
}
impl Process {
    /// None where there is no /proc: then only Cargo gets the signal.
    fn read(pid: u32) -> Option<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let started = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.into();
        Some(Self { pid, started })
    }
}
fn below(pid: u32) -> Vec<Process> {
    let mut found = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
        for child in children.split_whitespace().filter_map(|c| c.parse().ok()) {
            found.extend(Process::read(child));
            found.extend(below(child));
        }
    }
    found
}
