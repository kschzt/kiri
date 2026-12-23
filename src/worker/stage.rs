//! The files of one result, on their way between a build's folders and a store.
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process,
};
use tempfile::TempDir;

/// Files in a directory of their own, and finished outputs that are only kept open. An
/// open file needs no copy and no space, and stays when its name is deleted or replaced.
pub struct Stage {
    dir: TempDir,
    held: BTreeMap<String, (File, fs::Metadata)>,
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
        Self { dir, held }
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
    /// Where to read `name` while this process runs. Each opening starts at the beginning.
    pub fn source(&self, name: &str) -> PathBuf {
        match self.held.get(name) {
            Some((f, _)) => format!("/proc/{}/fd/{}", process::id(), f.as_raw_fd()).into(),
            None => self.join(name),
        }
    }
    /// Its contents and mode.
    pub fn describe(&self, name: &str) -> Result<(Blob, u32)> {
        let f = File::open(self.source(name)).with_context(|| name.to_owned())?;
        let contents = Blob::read(&f)?;
        let now = f.metadata()?;
        // Some tools write into a finished file. Its change time says nothing: it also
        // moves when Cargo links the file or the launcher of a build script renames it.
        let same = self.held.get(name).is_none_or(|(_, m)| {
            (m.len(), m.mtime(), m.mtime_nsec()) == (now.len(), now.mtime(), now.mtime_nsec())
        });
        ensure!(same, "a later build replaced the outputs");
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
