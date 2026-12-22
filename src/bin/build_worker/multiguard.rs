//! Per-occurrence local custody. Event stream watches named edges (including
//! negative module and crate search candidates); no whole target digest.
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};
const MAX: usize = 2048;
static FDS: [AtomicI32; MAX] = [const { AtomicI32::new(-1) }; MAX];
static BROKEN: AtomicBool = AtomicBool::new(false);
extern "C" fn notify(_: i32) {
    BROKEN.store(true, Ordering::SeqCst);
    for a in &FDS {
        let fd = a.load(Ordering::SeqCst);
        if fd >= 0 {
            unsafe {
                libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK);
            }
        }
    }
}
type Stamp = (u64, u64, u32, u64, i64, i64, i64, i64);
fn stamp(m: &fs::Metadata) -> Stamp {
    (
        m.dev(),
        m.ino(),
        m.mode(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}
struct Pinned {
    file: File,
    stamp: Stamp,
    id: Blob,
}
pub(super) struct Group {
    fd: File,
    old: libc::sigaction,
    files: BTreeMap<PathBuf, Pinned>,
    edges: BTreeMap<i32, BTreeSet<Vec<u8>>>,
}
impl Drop for Group {
    fn drop(&mut self) {
        for (i, p) in self.files.values().enumerate() {
            unsafe {
                libc::fcntl(p.file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK);
            }
            FDS[i].store(-1, Ordering::SeqCst);
        }
        unsafe {
            libc::sigaction(libc::SIGIO, &self.old, std::ptr::null_mut());
        }
    }
}
impl Group {
    pub fn new() -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        ensure!(fd >= 0);
        let fd = unsafe { File::from_raw_fd(fd) };
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut old = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = notify as *const () as usize;
        unsafe { libc::sigemptyset(&mut sa.sa_mask) };
        ensure!(unsafe { libc::sigaction(libc::SIGIO, &sa, &mut old) } == 0);
        BROKEN.store(false, Ordering::SeqCst);
        Ok(Self {
            fd,
            old,
            files: BTreeMap::new(),
            edges: BTreeMap::new(),
        })
    }
    fn watch(&self, p: &Path) -> Result<i32> {
        let wd = unsafe {
            libc::inotify_add_watch(
                self.fd.as_raw_fd(),
                CString::new(p.as_os_str().as_bytes())?.as_ptr(),
                libc::IN_ONLYDIR
                    | libc::IN_MOVE
                    | libc::IN_CREATE
                    | libc::IN_DELETE
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF,
            )
        };
        ensure!(wd >= 0, "cannot watch path component");
        Ok(wd)
    }
    fn chain(&mut self, p: &Path) -> Result<()> {
        ensure!(p.is_absolute() && p.canonicalize()?.as_os_str() == p.as_os_str());
        let mut d = PathBuf::from("/");
        for c in p.components().skip(1) {
            let n = c.as_os_str();
            let wd = self.watch(&d)?;
            self.edges
                .entry(wd)
                .or_default()
                .insert(n.as_bytes().into());
            d.push(n);
        }
        Ok(())
    }
    pub fn pin(&mut self, p: &Path) -> Result<Blob> {
        if let Some(row) = self.files.get(p) {
            return Ok(row.id.clone());
        }
        ensure!(self.files.len() < MAX);
        self.chain(p)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(p)?;
        let md = file.metadata()?;
        ensure!(md.is_file() && md.len() <= 256 << 20 && md.uid() == unsafe { libc::geteuid() });
        let mut st = unsafe { std::mem::zeroed() };
        ensure!(
            unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } == 0
                && matches!(st.f_type, 0xef53 | 0x58465342 | 0x01021994),
            "unsupported mutable filesystem"
        );
        let fd = file.as_raw_fd();
        ensure!(
            unsafe { libc::fcntl(fd, libc::F_SETOWN, libc::getpid()) } == 0
                && unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) } == 0,
            "cannot lease input"
        );
        let id = Blob::read(&file)?;
        let i = self.files.len();
        FDS[i].store(fd, Ordering::SeqCst);
        self.files.insert(
            p.into(),
            Pinned {
                file,
                stamp: stamp(&md),
                id: id.clone(),
            },
        );
        self.check()?;
        Ok(id)
    }
    pub fn get(&self, p: &Path) -> Option<Blob> {
        self.files.get(p).map(|p| p.id.clone())
    }
    pub fn check(&self) -> Result<()> {
        let _tim = crate::worker::clock::span("lease_check");
        ensure!(
            !BROKEN.load(Ordering::SeqCst),
            "selected input lease revoked"
        );
        for (p, f) in &self.files {
            let current = stamp(&f.file.metadata()?);
            ensure!(
                unsafe { libc::fcntl(f.file.as_raw_fd(), libc::F_GETLEASE) } == libc::F_RDLCK
                    && stamp(&p.symlink_metadata()?) == current,
                "selected binding/lease changed: {}",
                p.display()
            );
            if current != f.stamp {
                let old = f.stamp;
                ensure!(
                    (current.0, current.1, current.2, current.3, current.4, current.5)
                        == (old.0, old.1, old.2, old.3, old.4, old.5)
                        && Blob::read(File::open(format!(
                            "/proc/self/fd/{}",
                            f.file.as_raw_fd()
                        ))?)?
                            == f.id
                        && stamp(&f.file.metadata()?) == current
                        && stamp(&p.symlink_metadata()?) == current,
                    "selected input bytes/mode/identity changed: {}",
                    p.display()
                );
            };
        }
        let mut b = [0u8; 65536];
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
            if n < 0 {
                ensure!(io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock);
                break;
            }
            ensure!(n > 0);
            let mut i = 0;
            while i < n as usize {
                let e = unsafe {
                    std::ptr::read_unaligned(b.as_ptr().add(i).cast::<libc::inotify_event>())
                };
                let j = i + std::mem::size_of::<libc::inotify_event>();
                let end = j + e.len as usize;
                ensure!(end <= n as usize);
                let name = b[j..end].split(|b| *b == 0).next().unwrap_or(&[]);
                ensure!(
                    e.mask
                        & (libc::IN_IGNORED
                            | libc::IN_Q_OVERFLOW
                            | libc::IN_UNMOUNT
                            | libc::IN_DELETE_SELF
                            | libc::IN_MOVE_SELF)
                        == 0
                        && !self.edges.get(&e.wd).is_some_and(|s| s.contains(name)),
                    "selected path binding or watch changed wd={} mask={} entry={}",
                    e.wd,
                    e.mask,
                    String::from_utf8_lossy(name)
                );
                i = end;
            }
        }
        ensure!(!BROKEN.load(Ordering::SeqCst));
        Ok(())
    }
}

#[cfg(test)]
mod selected_generation_tests {
    use super::*;
    #[test]
    fn named_rename_survives_roundtrip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let d = tmp.path().canonicalize()?;
        let p = d.join("selected.rmeta");
        fs::write(&p, b"old")?;
        let mut held = Group::new()?;
        let old = held.pin(&p)?;
        let mut reader = File::open(&p)?;
        fs::write(d.join("unrelated"), b"x")?;
        fs::rename(d.join("unrelated"), d.join("different.rmeta"))?;
        held.check()?;
        fs::rename(&p, d.join("saved"))?;
        fs::write(&p, b"new")?;
        assert_ne!(Blob::read(File::open(&p)?)?, old);
        fs::remove_file(&p)?;
        fs::rename(d.join("saved"), &p)?;
        assert_eq!(Blob::read(&mut reader)?, old);
        assert!(held.check().is_err());
        Ok(())
    }
}
