//! The files of one result, on their way between a build's folders and a store.
use super::digest::Digests;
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
    sync::Mutex,
    thread,
    time::Duration,
};
use tempfile::TempDir;

/// Files in a directory of their own, and finished outputs that are only kept open. An
/// open file needs no copy and no space, and stays when its name is deleted or replaced.
pub struct Stage {
    dir: TempDir,
    held: BTreeMap<String, (File, fs::Metadata)>,
    /// Digests that were already made.
    known: Mutex<BTreeMap<String, Blob>>,
}
impl Stage {
    /// For collecting a result. Nothing is left in the build's folders.
    pub fn new() -> io::Result<Self> {
        Ok(Self::in_dir(tempfile::tempdir()?))
    }
    /// For restoring to `out`: on the same file system, so that files can be moved there.
    pub fn beside(out: &Path) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(".kiri-")
            .tempdir_in(out.parent().unwrap_or(out))?;
        Ok(Self::in_dir(dir))
    }
    fn in_dir(dir: TempDir) -> Self {
        let held = BTreeMap::new();
        let known = Mutex::default();
        Self { dir, held, known }
    }
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
    pub fn join(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }
    /// Keep the finished file `path` under `name`, as it is now.
    pub fn hold(&mut self, name: &str, path: &Path) -> io::Result<()> {
        let f = File::open(path)?;
        let m = f.metadata()?;
        self.known.lock().unwrap().remove(name);
        let _ = fs::remove_file(self.join(name));
        self.held.insert(name.into(), (f, m));
        Ok(())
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
        let mut known = self.known.lock().unwrap();
        known.insert(name.into(), contents.clone());
    }
    /// Where to read `name` while this process runs. Each opening starts at the beginning.
    pub fn source(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.join(name);
        match self.held.get(name) {
            Some((f, _)) => reopen(f, path),
            None => Ok(path),
        }
    }
    /// The same, as a path that ends in `name`.
    pub fn named(&self, name: &str) -> io::Result<PathBuf> {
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
        fs::write(&path, change(&fs::read(&path)?))
    }
    /// Make the digest of `name` with `read`, which can look at the contents meanwhile.
    pub fn read(&self, name: &str, read: impl FnOnce(&File) -> Result<Blob>) -> Result<()> {
        let blob = read(&File::open(self.source(name)?)?)?;
        self.known.lock().unwrap().insert(name.into(), blob);
        Ok(())
    }
    pub fn is_read(&self, name: &str) -> bool {
        self.known.lock().unwrap().contains_key(name)
    }
    /// Read the held files, and tell `digests` what they contain, for the commands that
    /// need it next. `dir` is where the build has them. One that was replaced is left out.
    pub fn teach(
        &self,
        digests: &Digests,
        dir: &Path,
        read: impl Fn(&File) -> Result<Blob>,
    ) -> Result<()> {
        // File times move in steps of a few milliseconds. A change from now on shows in them.
        thread::sleep(Duration::from_millis(20));
        for (name, (_, finished)) in &self.held {
            self.read(name, &read)?;
            let contents = self.describe(name)?.0;
            let _ = digests.learn(&dir.join(name), finished, &contents);
        }
        Ok(())
    }
    /// Its contents and mode.
    pub fn describe(&self, name: &str) -> Result<(Blob, u32)> {
        let f = File::open(self.source(name)?).with_context(|| name.to_owned())?;
        let known = self.known.lock().unwrap().get(name).cloned();
        let contents = known.map_or_else(|| Blob::read(&f), Ok)?;
        let held = self.held.get(name);
        let now = held.map_or(&f, |(f, _)| f).metadata()?;
        // Some tools write into a finished file. Its change time says nothing: it also
        // moves when Cargo links the file or the launcher of a build script renames it.
        let same = held.is_none_or(|(_, m)| {
            // Cargo sets back the time of checked metadata. Writing only moves it on.
            m.len() == now.len() && (now.mtime(), now.mtime_nsec()) <= (m.mtime(), m.mtime_nsec())
        });
        ensure!(same, "a later build replaced the outputs");
        if self.held.contains_key(name) {
            self.know(name, &contents);
        }
        Ok((contents, now.mode() & 0o7777))
    }
}
/// A path that leads to an open file.
#[cfg(not(target_os = "macos"))]
fn reopen(f: &File, _: PathBuf) -> io::Result<PathBuf> {
    Ok(format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd()).into())
}
/// An open file has no path there. So make a clone at `to`, which shares the contents until
/// one of them changes. From another volume it is a copy.
#[cfg(target_os = "macos")]
fn reopen(mut f: &File, to: PathBuf) -> io::Result<PathBuf> {
    use std::{ffi::CString, io::Seek, os::unix::ffi::OsStrExt};
    let name = CString::new(to.as_os_str().as_bytes())?;
    let clone = || unsafe { libc::fclonefileat(f.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) };
    if to.exists() || clone() == 0 {
        return Ok(to);
    }
    let mut copy = tempfile::NamedTempFile::new_in(to.parent().unwrap_or(&to))?;
    f.rewind()?;
    io::copy(&mut f, &mut copy)?;
    copy.as_file()
        .set_permissions(f.metadata()?.permissions())?;
    copy.persist(&to)?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_held_file_outlives_its_name_but_not_a_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (out, other) = (dir.path().join("out"), dir.path().join("other"));
        let mut stage = Stage::new()?;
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&other, "six")?;
        assert!(stage.describe("out").is_err(), "written in place");
        stage.hold("out", &other)?;
        drop(dir);
        assert_eq!(stage.describe("out")?.0, Blob::bytes(b"six"), "deleted");
        Ok(())
    }
}
