//! Observation only; no extra argv, env, compiler or linker. Link is nested in child wait.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixDatagram,
    },
    path::Path,
    thread,
};
fn now() -> u64 {
    let mut ts = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
struct State {
    start: u64,
    last: u64,
    key: &'static str,
    t: BTreeMap<&'static str, u64>,
    cpu: Option<[u64; 2]>,
    link: Option<[u64; 2]>,
}
thread_local! {static S:RefCell<Option<State>>=const{RefCell::new(None)};}
pub(super) struct Scope;
pub(super) fn begin() -> Scope {
    if std::env::var_os("KIRI_NATIVE_METRICS").is_some()
        && std::env::args_os().any(|a| a == "--test")
    {
        let n = now();
        S.with(|s| {
            *s.borrow_mut() = Some(State {
                start: n,
                last: n,
                key: "entry_setup",
                t: BTreeMap::new(),
                cpu: None,
                link: None,
            })
        });
    }
    Scope
}
pub(super) fn mark(k: &'static str) {
    S.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            let n = now();
            *v.t.entry(v.key).or_default() += n - v.last;
            v.last = n;
            v.key = k;
        }
    });
}
pub(super) fn finish() {
    mark("end");
    S.with(|s|if let Some(v)=s.borrow_mut().take(){super::editable::installed_event(serde_json::json!({"phase":"app_occurrence_clock_v1","start_mono_ns":v.start,"end_mono_ns":v.last,"exclusive_ns":v.t,"child_cpu_user_sys_us":v.cpu,"link_exec_to_exit_mono_ns":v.link}));});
}
impl Drop for Scope {
    fn drop(&mut self) {
        finish()
    }
}
pub(super) fn cpu() -> Option<[u64; 2]> {
    if S.with(|s| s.borrow().is_some()) {
        cpu_read()
    } else {
        None
    }
}
fn cpu_read() -> Option<[u64; 2]> {
    let mut u = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut u) } != 0 {
        return None;
    }
    let us = |t: libc::timeval| (t.tv_sec as u64) * 1000000 + t.tv_usec as u64;
    Some([us(u.ru_utime), us(u.ru_stime)])
}
pub(super) fn end_cpu(a: Option<[u64; 2]>) {
    if let Some((a, b)) = a.zip(cpu()) {
        S.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.cpu = Some([b[0].saturating_sub(a[0]), b[1].saturating_sub(a[1])]);
            }
        });
    }
}
pub(super) fn link_mark(dir: &Path) {
    let _ = (|| -> io::Result<()> {
        let s = UnixDatagram::unbound()?;
        s.set_nonblocking(true)?;
        let mut b = [0u8; 12];
        b[..4].copy_from_slice(&std::process::id().to_le_bytes());
        b[4..].copy_from_slice(&now().to_le_bytes());
        s.send_to(&b, dir.join("phase.sock"))?;
        Ok(())
    })();
}
pub(super) struct Watch(UnixDatagram, thread::JoinHandle<Option<[u64; 2]>>);
pub(super) fn watch(d: &Path) -> Option<Watch> {
    if !S.with(|s| s.borrow().is_some()) {
        return None;
    }
    let sock = UnixDatagram::bind(d.join("phase.sock")).ok()?;
    let (wake, done) = UnixDatagram::pair().ok()?;
    let h = thread::Builder::new()
        .spawn(move || {
            let mut b = [0; 12];
            let mut pidfd: Option<OwnedFd> = None;
            let mut start = 0;
            loop {
                let mut fds = [
                    libc::pollfd {
                        fd: sock.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: pidfd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: done.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return None;
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    return Some([start, now()]);
                }
                if fds[2].revents != 0 {
                    return None;
                }
                if fds[0].revents != 0 {
                    if pidfd.is_some() || sock.recv(&mut b).ok()? != 12 {
                        return None;
                    }
                    let p = u32::from_le_bytes(b[..4].try_into().ok()?);
                    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, p, 0) };
                    if fd < 0 {
                        return None;
                    }
                    pidfd = Some(unsafe { OwnedFd::from_raw_fd(fd as i32) });
                    start = u64::from_le_bytes(b[4..].try_into().ok()?);
                }
            }
        })
        .ok()?;
    Some(Watch(wake, h))
}
pub(super) fn stop(w: Option<Watch>) {
    if let Some(Watch(s, h)) = w {
        let _ = s.send(&[1]);
        let l = h.join().ok().flatten();
        S.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.link = l;
            }
        });
    }
}
