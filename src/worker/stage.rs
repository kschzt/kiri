//! The files of one result, on their way between a build's folders and a store.
use super::{
    digest::{settled, stamp, Digests, Stamp, STEP},
    files::{identity, same},
    held::Held,
    space::{free, Space, Taken},
};
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{symlink, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};
use tempfile::TempDir;

/// How the names of folders begin that are gone when the work is done.
pub const TEMPORARY: &str = ".kiri-";

/// Files in a directory of their own, and finished outputs that are only kept open. An
/// open file needs no copy and no space, and stays when its name is deleted or replaced.
pub struct Stage {
    dir: TempDir,
    /// As they were when they were finished.
    held: BTreeMap<String, Arc<Held>>,
    /// Digests that were already made, and of held files what the file looked like then.
    known: Mutex<BTreeMap<String, (Blob, Option<Stamp>)>>,
    space: Option<Arc<Space>>,
    /// For what is a copy here.
    copies: Mutex<Vec<Taken>>,
}
/// One file, ready to be stored.
pub struct Item {
    pub name: String,
    pub mode: u32,
    pub contents: Blob,
    pub path: PathBuf,
}
impl Stage {
    /// For collecting a result. Nothing is left in the build's folders.
    pub fn new(space: &Arc<Space>) -> io::Result<Self> {
        let mut new = Self::in_dir(tempfile::tempdir_in(space.dir())?);
        new.space = Some(space.clone());
        Ok(new)
    }
    /// For restoring to `out`: on the same file system, so that files can be moved there.
    pub fn beside(out: &Path) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(TEMPORARY)
            .tempdir_in(out.parent().unwrap_or(out))?;
        Ok(Self::in_dir(dir))
    }
    fn in_dir(dir: TempDir) -> Self {
        let held = BTreeMap::new();
        Self {
            dir,
            held,
            known: Mutex::default(),
            space: None,
            copies: Mutex::default(),
        }
    }
    /// Before a copy of so many bytes is made here. An error if there is no room for it.
    pub fn take(&self, bytes: u64) -> Result<()> {
        if let Some(space) = &self.space {
            self.copies.lock().unwrap().push(space.take(bytes)?);
        }
        Ok(())
    }
    /// Whether anything here takes space of its own.
    pub fn copied(&self) -> bool {
        !self.copies.lock().unwrap().is_empty()
    }
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
    pub fn join(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }
    /// Keep the finished file `path` under `name`, as it is now.
    pub fn hold(&mut self, name: &str, path: &Path) -> Result<()> {
        let held = Held::new(path)?;
        self.known.lock().unwrap().remove(name);
        let _ = fs::remove_file(self.join(name));
        self.held.insert(name.into(), held);
        Ok(())
    }
    /// A held file as it was when it was finished.
    pub fn finished(&self, name: &str) -> Option<&fs::Metadata> {
        self.held.get(name).map(|h| &h.finished)
    }
    /// The length of a held file.
    pub fn size(&self, name: &str) -> u64 {
        self.held.get(name).map_or(0, |h| h.finished.len())
    }
    /// Everything handed over, sorted.
    pub fn names(&self) -> Result<BTreeSet<String>> {
        let mut names: BTreeSet<_> = self.held.keys().cloned().collect();
        for e in fs::read_dir(self.dir())? {
            names.extend(e?.file_name().into_string());
        }
        Ok(names)
    }
    /// Its contents are known already.
    pub fn know(&self, name: &str, contents: &Blob) {
        let now = self.held.get(name).and_then(|h| h.file.metadata().ok());
        self.note(name, contents, now.as_ref());
    }
    /// Until now nobody has written to the held files.
    pub fn known_as_they_are(&self) {
        let names: Vec<_> = self.known.lock().unwrap().keys().cloned().collect();
        for name in names {
            let contents = self.known.lock().unwrap()[&name].0.clone();
            self.know(&name, &contents);
        }
    }
    fn note(&self, name: &str, contents: &Blob, seen: Option<&fs::Metadata>) {
        let known = (contents.clone(), seen.map(stamp));
        self.known.lock().unwrap().insert(name.into(), known);
    }
    /// Where to read `name` while this process runs. Each opening starts at the beginning.
    pub fn source(&self, name: &str) -> Result<PathBuf> {
        let path = self.join(name);
        match self.held.get(name) {
            Some(h) => self.reopen(&h.file, path),
            None => Ok(path),
        }
    }
    /// A path that leads to an open file.
    #[cfg(not(target_os = "macos"))]
    fn reopen(&self, f: &File, _: PathBuf) -> Result<PathBuf> {
        Ok(format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd()).into())
    }
    /// An open file has no path there. So make a clone at `to`, which shares the contents until
    /// one of them changes. From another volume it is a copy.
    #[cfg(target_os = "macos")]
    fn reopen(&self, mut f: &File, to: PathBuf) -> Result<PathBuf> {
        use std::{ffi::CString, io::Seek, os::unix::ffi::OsStrExt};
        let name = CString::new(to.as_os_str().as_bytes())?;
        let clone =
            || unsafe { libc::fclonefileat(f.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) };
        if to.exists() || clone() == 0 {
            return Ok(to);
        }
        self.take(f.metadata()?.len())?;
        let mut copy = tempfile::NamedTempFile::new_in(self.dir())?;
        f.rewind()?;
        io::copy(&mut f, &mut copy)?;
        copy.as_file()
            .set_permissions(f.metadata()?.permissions())?;
        copy.persist(&to)?;
        Ok(to)
    }
    /// The same, as a path that ends in `name`.
    pub fn named(&self, name: &str) -> Result<PathBuf> {
        let path = self.join(name);
        let source = self.source(name)?;
        if source != path {
            symlink(source, &path)?;
        }
        Ok(path)
    }
    /// Change a file that is not held.
    pub fn rewrite(&self, name: &str, change: impl FnOnce(&[u8]) -> Vec<u8>) -> io::Result<()> {
        let path = self.join(name);
        let (new, mode) = (
            change(&fs::read(&path)?),
            fs::metadata(&path)?.permissions(),
        );
        // ext4 writes a file that was emptied to the disk as soon as it is closed. After a large
        // build that takes seconds.
        fs::remove_file(&path)?;
        fs::write(&path, new)?;
        fs::set_permissions(&path, mode)
    }
    /// Make the digest of `name` with `read`, which can look at the contents meanwhile.
    pub fn read(&self, name: &str, read: impl FnOnce(&File) -> Result<Blob>) -> Result<()> {
        let f = File::open(self.source(name)?)?;
        let Some(Held { file, finished, .. }) = self.held.get(name).map(|h| &**h) else {
            self.note(name, &read(&f)?, None);
            return Ok(());
        };
        let blob = read(&f)?;
        let now = file.metadata()?;
        // Some tools write into a finished file.
        let same = same(Path::new(name), &identity(finished), &identity(&now));
        ensure!(same, "a later build replaced the outputs");
        self.note(name, &blob, Some(&now));
        Ok(())
    }
    /// An error if a held file may have been written since it was finished, also if it has its old
    /// length and time again. A link that is made or deleted moves only its ctime; a write that
    /// forges the old time and comes with one is not noticed.
    pub fn untouched(&self) -> Result<()> {
        for (name, h) in &self.held {
            let (then, now) = (&h.finished, h.file.metadata()?);
            let linked = then.nlink() != now.nlink();
            let same = linked || stamp(then) == stamp(&now);
            ensure!(same, "touched before it was read: {name}");
        }
        Ok(())
    }
    pub fn is_read(&self, name: &str) -> bool {
        self.known.lock().unwrap().contains_key(name)
    }
    /// Wait until any further change to the held files shows in their times.
    pub fn settle(&self) {
        if !self.held.values().all(|h| settled(&h.finished)) {
            thread::sleep(STEP);
        }
    }
    /// Read the held files, and tell `digests` what they contain, for the commands that
    /// need it next. `dir` is where the build has them. One that was replaced is left out.
    pub fn teach(
        &self,
        digests: &Digests,
        dir: &Path,
        read: impl Fn(&File) -> Result<Blob>,
    ) -> Result<()> {
        self.settle();
        for (name, held) in &self.held {
            self.read(name, &read)?;
            let contents = self.describe(name)?.0;
            let _ = digests.learn(&dir.join(name), &held.finished, &contents);
        }
        Ok(())
    }
    /// Its contents and mode. Those of a held file are what they were when it was read and
    /// finished, or this fails.
    pub fn describe(&self, name: &str) -> Result<(Blob, u32)> {
        if !self.is_read(name) {
            self.read(name, |f| Blob::read(f))?;
        }
        let (contents, seen) = self.known.lock().unwrap()[name].clone();
        let Some(Held { file, finished, .. }) = self.held.get(name).map(|h| &**h) else {
            let m = fs::metadata(self.join(name)).with_context(|| name.to_owned())?;
            return Ok((contents, m.mode() & 0o7777));
        };
        let now = file.metadata()?;
        if seen != Some(stamp(&now)) {
            // Usually only linked or renamed.
            let again = Blob::read(File::open(self.source(name)?)?)?;
            ensure!(again == contents, "a later build replaced the outputs");
            self.note(name, &contents, Some(&now));
        }
        Ok((contents, finished.mode() & 0o7777))
    }
    /// These files, with their contents as they were when they were finished.
    pub fn items(&self, names: &[String]) -> Result<Vec<Item>> {
        let item = |name: &String| {
            let (contents, mode) = self.describe(name)?;
            Ok(Item {
                name: name.clone(),
                mode,
                contents,
                path: self.source(name)?,
            })
        };
        names.iter().map(item).collect()
    }
    /// What keeping the held files costs.
    pub fn weight(&self) -> Weight {
        let files = || self.held.values();
        Weight {
            files: files().count() as u64,
            bytes: files().map(|h| h.finished.len()).sum(),
            free: files().next().map_or(0, |h| free(&h.file)),
        }
    }
    /// How much space would be free without them: nobody else has these files any more.
    pub fn only_here(&self) -> u64 {
        let last = |h: &Arc<Held>| h.file.metadata().ok().filter(|m| m.nlink() == 0);
        self.held.values().filter_map(last).map(|m| m.len()).sum()
    }
}
/// Files that are kept open.
#[derive(Clone, Copy, Default)]
pub struct Weight {
    pub files: u64,
    pub bytes: u64,
    /// What is left on their disk.
    pub free: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn a_held_file_outlives_its_name_but_not_a_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (out, other) = (dir.path().join("out"), dir.path().join("other"));
        let mut stage = Stage::new(&Space::new(dir.path())?)?;
        fs::write(&out, "one")?;
        stage.hold("out", &out)?;
        let one = Blob::bytes(b"one");
        fs::hard_link(&out, &other)?;
        assert_eq!(stage.describe("out")?.0, one);
        fs::rename(&out, dir.path().join("moved"))?;
        fs::write(&out, "two")?;
        assert_eq!(stage.describe("out")?.0, one, "replaced");
        fs::remove_file(dir.path().join("moved"))?;
        // `other` is the last name of the held file.
        thread::sleep(STEP);
        fs::write(&other, "six")?;
        // Where a clone was made to read it, that still has the old contents.
        let written = stage.describe("out").map_or(true, |d| d.0 == one);
        assert!(written, "written in place");
        stage.hold("out", &other)?;
        assert_eq!(stage.only_here(), 0);
        fs::remove_file(&other)?;
        assert_eq!(stage.describe("out")?.0, Blob::bytes(b"six"), "deleted");
        assert_eq!(stage.only_here(), 3);
        // Put back with its old time, as `cp -p` does.
        let old = fs::metadata(&out)?.modified()?;
        stage.hold("out", &out)?;
        fs::write(&out, "One")?;
        File::options()
            .write(true)
            .open(&out)?
            .set_modified(old - Duration::from_secs(9))?;
        assert!(stage.describe("out").is_err(), "older");
        Ok(())
    }
}
