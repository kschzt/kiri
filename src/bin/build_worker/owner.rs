//! One owner per Cargo process, not a daemon. The listener is not inherited.
use anyhow::{ensure, Context, Result};
use std::{
    env, fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{SocketAddr, UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};
static CHILD: AtomicI32 = AtomicI32::new(0);
extern "C" fn forward(sig: i32) {
    let p = CHILD.load(Ordering::Acquire);
    if p > 0 {
        unsafe {
            libc::kill(p, sig);
        }
    }
}
pub(super) fn addr(pid: u32) -> Result<SocketAddr> {
    Ok(SocketAddr::from_abstract_name(format!(
        "kiri.build.owner.v2.{pid}"
    ))?)
}
pub(super) fn peer(s: &UnixStream) -> Result<libc::ucred> {
    let mut c = unsafe { std::mem::zeroed::<libc::ucred>() };
    let mut n = std::mem::size_of_val(&c) as libc::socklen_t;
    ensure!(
        unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut c as *mut libc::ucred).cast(),
                &mut n,
            )
        } == 0
    );
    Ok(c)
}
pub(super) fn parent(pid: u32) -> Result<u32> {
    let txt = fs::read_to_string(format!("/proc/{pid}/status"))?;
    Ok(txt
        .lines()
        .find_map(|s| s.strip_prefix("PPid:"))
        .context("missing parent")?
        .trim()
        .parse()?)
}
pub(super) fn same_worker(pid: u32) -> Result<bool> {
    let a = fs::metadata("/proc/self/exe")?;
    let b = fs::metadata(format!("/proc/{pid}/exe"))?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}
pub(super) fn current() -> Result<PathBuf> {
    let _tim = crate::worker::clock::span("owner_rpc");
    let cargo = unsafe { libc::getppid() } as u32;
    let owner = parent(cargo)?;
    let mut s = UnixStream::connect_addr(&addr(owner)?).context("no build owner")?;
    let c = peer(&s)?;
    ensure!(c.pid == owner as i32 && c.uid == unsafe { libc::geteuid() } && same_worker(owner)?);
    s.write_all(b"R")?;
    let mut b = Vec::new();
    s.take(8193).read_to_end(&mut b)?;
    ensure!(b.len() <= 8192);
    let p = PathBuf::from(std::str::from_utf8(&b)?);
    let m = p.symlink_metadata()?;
    ensure!(
        p.is_absolute()
            && p.canonicalize()? == p
            && m.is_dir()
            && m.uid() == c.uid
            && m.mode() & 0o077 == 0
    );
    Ok(p)
}
pub(super) fn run(cmd: Command) -> Result<i32> {
    run_or(cmd, None)
}
pub(super) fn run_or(mut cmd: Command, mut fallback: Option<Command>) -> Result<i32> {
    let setup = (|| -> Result<_> {
        let dir = tempfile::Builder::new()
            .prefix("kiri-build-owner-")
            .tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let db = dir.path().join("cas");
        fs::create_dir(&db)?;
        for n in ["objects", "entries"] {
            fs::create_dir(db.join(n))?;
        }
        let _ = super::crate_requests::prepare(dir.path());
        let path = dir.path().canonicalize()?;
        let socket = addr(std::process::id())?;
        let listener = UnixListener::bind_addr(&socket)?;
        Ok((dir, path, socket, listener))
    })();
    let (dir, path, socket, listener) = match setup {
        Ok(v) => v,
        Err(e) => {
            return match fallback.as_mut() {
                Some(c) => {
                    eprintln!("kiri: {e:#}; running plain Cargo");
                    Err(c.exec().into())
                }
                None => Err(e),
            }
        }
    };
    let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
    let mut block = unsafe { std::mem::zeroed() };
    let mut pre = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut block);
        for sig in signals {
            libc::sigaddset(&mut block, sig);
        }
        ensure!(libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut pre) == 0);
        cmd.pre_exec(move || {
            let rc = libc::pthread_sigmask(libc::SIG_SETMASK, &pre, std::ptr::null_mut());
            if rc != 0 {
                return Err(std::io::Error::from_raw_os_error(rc));
            }
            Ok(())
        });
    }
    let child = cmd.spawn();
    if child.is_err() {
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &pre, std::ptr::null_mut());
        }
    }
    let mut child = child?;
    let pid = child.id();
    CHILD.store(pid as i32, Ordering::Release);
    let mut saved = vec![];
    for sig in signals {
        unsafe {
            let mut old = std::mem::zeroed();
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, std::ptr::null(), &mut old);
            if old.sa_sigaction != libc::SIG_IGN {
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
            saved.push((sig, old));
        }
    }
    let done = AtomicBool::new(false);
    let cache = super::tool_cache::Cache::new();
    let profiles = super::tool_selection::memo::Cache::default();
    let result = std::thread::scope(|scope| {
        let done = &done;
        let cache = &cache;
        let profiles = &profiles;
        scope.spawn(move || {
            for s in listener.incoming() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut s) = s else { continue };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                let _ = (|| -> Result<()> {
                    let c = peer(&s)?;
                    ensure!(
                        c.uid == unsafe { libc::geteuid() }
                            && parent(c.pid as u32)? == pid
                            && same_worker(c.pid as u32)?
                    );
                    let mut req = [0];
                    s.read_exact(&mut req)?;
                    if req == *b"M" {
                        scope.spawn(move || {
                            let _ = profiles.serve(s);
                        });
                        return Ok(());
                    }
                    if req == *b"D" {
                        scope.spawn(move || {
                            let _ = cache.serve(s);
                        });
                        return Ok(());
                    }
                    ensure!(req == *b"R");
                    s.write_all(path.as_os_str().as_encoded_bytes())?;
                    Ok(())
                })();
            }
        });
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &pre, std::ptr::null_mut());
        }
        let r = child.wait();
        done.store(true, Ordering::Release);
        let _ = UnixStream::connect_addr(&socket);
        r
    });
    CHILD.store(0, Ordering::Release);
    for (sig, old) in saved {
        unsafe {
            libc::sigaction(sig, &old, std::ptr::null_mut());
        }
    }
    let s = result?;
    if let Some(sig) = s.signal() {
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
    Ok(s.code().unwrap_or(1))
}
