//! Files that Kiri makes itself before it can store them. They are on the disk of the store,
//! never in TMPDIR, which can be small or in memory. A disk must not get full because of them.
use super::services::at;
use anyhow::{bail, Result};
use std::{
    fmt, fs, io,
    mem::zeroed,
    os::fd::AsRawFd,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
};
use tempfile::TempDir;

pub const FOLDER: &str = "waiting";

pub struct Space {
    dir: TempDir,
    /// Locked while this process runs.
    _lock: fs::File,
    taken: AtomicU64,
}
impl Space {
    /// A folder below `parent`. Those of processes that were killed go.
    pub fn new(parent: &Path) -> io::Result<Arc<Self>> {
        let all = parent.join(FOLDER);
        fs::create_dir_all(&all).map_err(|e| at(&all, e))?;
        clean(&all, "")?;
        let (dir, _lock) = folder(&all, "")?;
        Ok(Arc::new(Self {
            dir,
            _lock,
            taken: AtomicU64::new(0),
        }))
    }
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
    /// For the end of this process, which drops nothing.
    pub fn end(&self) {
        let _ = fs::remove_dir_all(self.dir());
        // A process that was killed just before this one started may still have had its lock.
        if let Some(all) = self.dir().parent() {
            let _ = clean(all, "");
        }
    }
    /// Room for a copy of so many bytes until `Taken` is dropped.
    pub fn take(self: &Arc<Self>, bytes: u64) -> Result<Taken> {
        let before = self.taken.fetch_add(bytes, Relaxed);
        let taken = Taken(self.clone(), bytes);
        fits(self.dir(), before + bytes, before)?;
        Ok(taken)
    }
}
/// A new folder in `all` that `clean` leaves alone while the file is open. Some file systems have no
/// locks. There nothing is ever deleted.
pub fn folder(all: &Path, prefix: &str) -> io::Result<(TempDir, fs::File)> {
    let _turn = turn(all)?;
    let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(all)?;
    let lock = fs::File::open(dir.path())?;
    let _ = lock.lock();
    Ok((dir, lock))
}
/// Nobody deletes a folder that is there but not locked yet.
fn turn(all: &Path) -> io::Result<fs::File> {
    let turn = fs::File::open(all)?;
    let _ = turn.lock();
    Ok(turn)
}
/// Delete the folders of processes that are gone, whose names begin with `prefix`.
pub fn clean(all: &Path, prefix: &str) -> io::Result<()> {
    let _turn = turn(all)?;
    for e in fs::read_dir(all)?.flatten() {
        let named = e
            .file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_bytes());
        if named && fs::File::open(e.path()).is_ok_and(|f| f.try_lock().is_ok()) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    Ok(())
}
pub struct Taken(Arc<Space>, u64);
impl Drop for Taken {
    fn drop(&mut self) {
        self.0.taken.fetch_sub(self.1, Relaxed);
    }
}
/// An error if `bytes`, of which `there` are written already, are more than a quarter of what
/// is free on the disk of `dir`.
pub fn fits(dir: &Path, bytes: u64, there: u64) -> Result<()> {
    if bytes > (free(&fs::File::open(dir)?) + there) / 4 {
        bail!(Full);
    }
    Ok(())
}
/// What is left on the disk of an open file.
pub fn free(f: &fs::File) -> u64 {
    let mut disk: libc::statvfs = unsafe { zeroed() };
    unsafe { libc::fstatvfs(f.as_raw_fd(), &mut disk) };
    #[allow(clippy::unnecessary_cast)]
    let free = disk.f_bavail as u64 * disk.f_frsize as u64;
    free
}
#[derive(Debug)]
pub struct Full;
impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not enough free disk space")
    }
}
impl std::error::Error for Full {}
/// Whether something failed for lack of space.
pub fn is_full(e: &anyhow::Error) -> bool {
    let full = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        )
    };
    e.chain()
        .any(|e| e.is::<Full>() || e.downcast_ref().is_some_and(full))
}
/// Whether Kiri made the file `p` below `parent`.
pub fn made(parent: &Path, p: &Path) -> bool {
    let all = parent.join(FOLDER).canonicalize();
    let p = p.canonicalize();
    matches!((all, p), (Ok(all), Ok(p)) if p.starts_with(&all))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_a_process_left_goes_also_if_it_ended_a_little_later() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join(FOLDER).join("left");
        fs::create_dir_all(&left).unwrap();
        let ending = fs::File::open(&left).unwrap();
        ending.lock().unwrap();
        let (one, two) = (Space::new(dir.path()), Space::new(dir.path()));
        assert!(left.exists());
        drop(ending);
        one.unwrap().end();
        assert!(!left.exists() && two.unwrap().dir().exists());
    }
    #[test]
    fn what_a_killed_process_left_goes_and_a_disk_stays_usable() {
        let dir = tempfile::tempdir().unwrap();
        let one = Space::new(dir.path()).unwrap();
        let left = dir.path().join(FOLDER).join("left");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("archive"), "x").unwrap();
        let two = Space::new(dir.path()).unwrap();
        assert!(!left.exists());
        assert!(one.dir().exists() && two.dir().exists());
        let all = free(&fs::File::open(dir.path()).unwrap());
        let first = one.take(all / 6).unwrap();
        assert!(is_full(&one.take(all / 6).err().unwrap()));
        drop(first);
        one.take(all / 6).unwrap();
    }
}
