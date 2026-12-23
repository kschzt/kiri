//! The files of one result, on their way between a build's folders and a store.
use super::digest::Digests;
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process,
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
    /// Digests of held files.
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
    /// Keep the finished file `path` open under `name`.
    pub fn hold(&mut self, name: &str, path: &Path) -> io::Result<()> {
        let f = File::open(path)?;
        let m = f.metadata()?;
        self.known.lock().unwrap().remove(name);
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
    pub fn source(&self, name: &str) -> PathBuf {
        match self.held.get(name) {
            Some((f, _)) => format!("/proc/{}/fd/{}", process::id(), f.as_raw_fd()).into(),
            None => self.join(name),
        }
    }
    /// Tell `digests` what the held files contain, for the commands that read them next.
    /// `dir` is where the build has them. One that was replaced is left out.
    pub fn teach(&self, digests: &Digests, dir: &Path) -> Result<()> {
        // File times move in steps of a few milliseconds. A change from now on shows in them.
        thread::sleep(Duration::from_millis(20));
        for (name, (_, finished)) in &self.held {
            let contents = self.describe(name)?.0;
            let _ = digests.learn(&dir.join(name), finished, &contents);
        }
        Ok(())
    }
    /// The size of the held files.
    pub fn size(&self) -> u64 {
        self.held.values().map(|(_, m)| m.len()).sum()
    }
    /// What is left on the disk where the held files are.
    pub fn space(&self) -> Option<u64> {
        let (f, _) = self.held.values().next()?;
        let mut disk: libc::statvfs = unsafe { std::mem::zeroed() };
        let known = unsafe { libc::fstatvfs(f.as_raw_fd(), &mut disk) } == 0;
        #[allow(clippy::unnecessary_cast)] // not the same types everywhere
        known.then(|| disk.f_bavail as u64 * disk.f_frsize as u64)
    }
    /// Its contents and mode.
    pub fn describe(&self, name: &str) -> Result<(Blob, u32)> {
        let f = File::open(self.source(name)).with_context(|| name.to_owned())?;
        let known = self.known.lock().unwrap().get(name).cloned();
        let contents = known.map_or_else(|| Blob::read(&f), Ok)?;
        let now = f.metadata()?;
        // Some tools write into a finished file. Its change time says nothing: it also
        // moves when Cargo links the file or the launcher of a build script renames it.
        let same = self.held.get(name).is_none_or(|(_, m)| {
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
