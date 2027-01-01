//! Finished files that are kept open. A file stays when its name is deleted or replaced.
use super::{
    digest::{settled, stamp, Digests},
    files::{at, identity, same},
};
use crate::Blob;
use anyhow::{ensure, Result};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

pub struct Held {
    path: PathBuf,
    pub file: File,
    /// As it was when it was finished.
    pub finished: Metadata,
}
/// What this process has open. Most libraries are read by many compiles.
static OPEN: LazyLock<Mutex<HashMap<PathBuf, Weak<Held>>>> = LazyLock::new(Mutex::default);

impl Held {
    /// Hold the file `path` as it is now.
    pub fn new(path: &Path) -> Result<Arc<Self>> {
        let known = OPEN.lock().unwrap().get(path).and_then(Weak::upgrade);
        if let Some(held) = known {
            if stamp(&at(path, fs::metadata(path))?) == stamp(&held.finished) {
                return Ok(held);
            }
        }
        let new = Arc::new(Self::alone(path)?);
        let weak = Arc::downgrade(&new);
        OPEN.lock().unwrap().insert(path.into(), weak);
        Ok(new)
    }
    /// For one question.
    pub fn alone(path: &Path) -> Result<Self> {
        let file = at(path, File::open(path))?;
        let finished = file.metadata()?;
        Ok(Self {
            path: path.into(),
            file,
            finished,
        })
    }
    pub fn bytes(&self) -> Result<Vec<u8>> {
        let mut all = vec![];
        Contents(&self.file, 0).read_to_end(&mut all)?;
        self.unwritten()?;
        Ok(all)
    }
    /// Whether its name still leads to it.
    pub fn is_there(&self) -> bool {
        let id = |m: &Metadata| (m.dev(), m.ino());
        fs::metadata(&self.path).is_ok_and(|m| id(&m) == id(&self.finished))
    }
    /// The digest of what it contained when it was finished, or an error.
    pub fn digest(&self, digests: &Digests) -> Result<Blob> {
        let (p, then) = (self.path.display(), &self.finished);
        ensure!(then.is_file(), "input is not a regular file");
        let touched = stamp(&self.file.metadata()?) != stamp(then);
        let known = digests.known(&self.path, then);
        if let (Some(known), false) = (&known, touched) {
            return Ok(known.clone());
        }
        // Linked, renamed or deleted, or written and given its old time. The last two together
        // can only be told from the contents.
        let sure = !touched || known.is_some() || self.is_there();
        ensure!(sure, "gone before it was read: {p}");
        let settled = settled(then);
        // Commands that start together need the same tools. One reads, and the others wait.
        let alone = known.is_none() && settled && !touched;
        let turn = alone.then(|| digests.reading(&self.path, then)).flatten();
        if let (Some(_), Some(known)) = (&turn, digests.known(&self.path, then)) {
            return Ok(known);
        }
        let now = self.read()?;
        match known {
            Some(known) => ensure!(known == now, "written after it was finished: {p}"),
            None if settled && !touched => digests.know(&self.path, then, &now),
            None => (),
        }
        Ok(now)
    }
    fn read(&self) -> Result<Blob> {
        ahead(&self.file);
        let blob = Blob::read(Contents(&self.file, 0))?;
        self.unwritten()?;
        Ok(blob)
    }
    /// An error if it was written, unless it got its old time back.
    fn unwritten(&self) -> Result<()> {
        let (then, now) = (&self.finished, self.file.metadata()?);
        let same = same(&self.path, &identity(then), &identity(&now));
        ensure!(same, "written while it was read: {}", self.path.display());
        Ok(())
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap();
        if open.get(&self.path).is_some_and(|h| h.strong_count() == 0) {
            open.remove(&self.path);
        }
    }
}
/// An open file from this place on. Others can read it at the same time.
pub struct Contents<'a>(pub &'a File, pub u64);
impl Read for Contents<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read_at(buf, self.1)?;
        self.1 += n as u64;
        Ok(n)
    }
}
/// Ask the system to read all of a file now. On a slow disk, one request after another
/// takes several times as long.
fn ahead(f: &File) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::fd::AsRawFd;
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = f;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::digest::STEP;
    use std::thread::sleep;
    #[test]
    fn a_file_is_only_read_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("file");
        for (size, kept) in [(1, false), (64 << 10, true)] {
            let digests = Digests::new(Some(dir.path().into()));
            fs::write(&file, vec![1; size])?;
            sleep(STEP);
            let made = digests.of(&file)?;
            let now = fs::metadata(&file)?;
            assert_eq!(digests.known(&file, &now), Some(made.clone()));
            let next = Digests::new(Some(dir.path().into()));
            assert_eq!(next.known(&file, &now), kept.then_some(made.clone()));
            fs::write(&file, vec![2; size])?;
            assert_eq!(digests.known(&file, &fs::metadata(&file)?), None);
            assert_ne!(digests.of(&file)?, made);
        }
        Ok(())
    }
    #[test]
    fn others_wait_for_the_one_that_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let digests = Digests::new(Some(dir.path().into()));
        let file = dir.path().join("file");
        fs::write(&file, vec![1; 64 << 10])?;
        sleep(STEP);
        let then = fs::metadata(&file)?;
        // Not what is in it, so it shows who has read the file.
        let told = Blob::bytes(b"told");
        std::thread::scope(|s| {
            let turn = digests.reading(&file, &then);
            assert!(turn.is_some());
            let other = s.spawn(|| digests.of(&file));
            sleep(10 * STEP);
            digests.know(&file, &then, &told);
            drop(turn);
            assert_eq!(other.join().unwrap()?, told);
            Ok(())
        })
    }
    #[test]
    fn a_held_file_is_what_it_was() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let memory = dir.path().join("memory");
        fs::create_dir(&memory)?;
        let digests = Digests::new(Some(memory));
        let (file, other) = (dir.path().join("file"), dir.path().join("other"));
        let one = Blob::bytes(b"one");
        // Write into it and give it its old time, as `cp -p` can.
        let rewrite = || -> Result<()> {
            let old = fs::metadata(&file)?.modified()?;
            fs::write(&file, "two")?;
            let written = File::options().write(true).open(&file)?;
            Ok(written.set_modified(old)?)
        };
        for known in [false, true] {
            for change in ["link", "delete", "replace", "rewrite", "rewrite, delete"] {
                let _ = (fs::remove_file(&file), fs::remove_file(&other));
                fs::write(&file, "one")?;
                sleep(STEP);
                let held = Held::new(&file)?;
                assert!(Arc::ptr_eq(&held, &Held::new(&file)?));
                if known {
                    digests.learn(&file, &held.finished, &one)?;
                }
                if change.starts_with("rewrite") {
                    rewrite()?;
                }
                match change {
                    "link" => fs::hard_link(&file, &other)?,
                    "replace" => {
                        fs::write(&other, "two")?;
                        fs::rename(&other, &file)?;
                    }
                    "rewrite" => (),
                    _ => fs::remove_file(&file)?,
                }
                let found = held.digest(&digests).ok();
                match (known, change) {
                    (_, "link") | (true, "delete" | "replace") => {
                        assert_eq!(found, Some(one.clone()), "{known} {change}")
                    }
                    // Its times cannot tell, and its contents only with a digest.
                    (false, "rewrite") => (),
                    _ => assert_eq!(found, None, "{known} {change}"),
                }
            }
        }
        assert!(OPEN.lock().unwrap().get(&file).is_none());
        Ok(())
    }
}
