//! Selectors, keys and digests of files. Digests are remembered between processes by
//! the full stat identity of the file.
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Stamp = (u64, u64, u64, u32, i64, i64, i64, i64);
pub fn stamp(m: &fs::Metadata) -> Stamp {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec(),
    )
}
/// Every selector and key is made here, from its parts in order.
pub fn key(parts: &impl Serialize) -> Result<Blob> {
    Blob::of(parts)
}
/// A stat identity only proves unchanged contents once the clock has moved on.
pub fn settled(m: &fs::Metadata) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|n| n.as_secs() as i64 > m.ctime() + 1)
}
/// The memory of digests that were already made.
pub struct Digests {
    dir: Option<PathBuf>,
}
impl Digests {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self { dir }
    }
    /// A digest that is made once for each `key`. Losing the memory only costs time.
    pub fn remembered(
        &self,
        key: &impl Serialize,
        settled: bool,
        make: impl FnOnce() -> Result<Blob>,
    ) -> Result<Blob> {
        let slot = match &self.dir {
            Some(d) if settled => Some((d.join(Blob::of(key)?.hash), d)),
            _ => None,
        };
        if let Some(b) = slot
            .as_ref()
            .and_then(|(p, _)| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Blob>(&b).ok())
            .filter(|b| b.validate().is_ok())
        {
            return Ok(b);
        }
        let b = make()?;
        if let Some((p, d)) = slot {
            let _ = (|| -> Result<()> {
                let mut t = tempfile::NamedTempFile::new_in(d)?;
                t.write_all(&serde_json::to_vec(&b)?)?;
                t.persist(p)?;
                Ok(())
            })();
        }
        Ok(b)
    }
    /// What takes long to find out. Others who need it at the same time wait for it.
    pub fn once<T: Serialize + DeserializeOwned>(
        &self,
        key: &impl Serialize,
        settled: bool,
        make: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if !settled {
            return make();
        }
        if let Some(known) = self.recall(key) {
            return Ok(known);
        }
        let turn = |d: &PathBuf| {
            let f = File::create(d.join(format!("{}.turn", Blob::of(key)?.hash)))?;
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
            anyhow::Ok(f)
        };
        let _turn = self.dir.as_ref().map(turn);
        if let Some(known) = self.recall(key) {
            return Ok(known);
        }
        let made = make()?;
        self.remember(key, &made);
        Ok(made)
    }
    /// Something found out about a file whose digest is in `key`.
    pub fn recall<T: DeserializeOwned>(&self, key: &impl Serialize) -> Option<T> {
        let slot = self.dir.as_ref()?.join(Blob::of(key).ok()?.hash);
        serde_json::from_slice(&fs::read(slot).ok()?).ok()
    }
    pub fn remember(&self, key: &impl Serialize, value: &impl Serialize) {
        let _ = (|| -> Result<()> {
            let Some(d) = &self.dir else { return Ok(()) };
            let mut t = tempfile::NamedTempFile::new_in(d)?;
            t.write_all(&serde_json::to_vec(value)?)?;
            t.persist(d.join(Blob::of(key)?.hash))?;
            Ok(())
        })();
    }
    /// The digest of a file.
    pub fn of(&self, p: &Path) -> Result<Blob> {
        let f = File::open(p)?;
        let m = f.metadata()?;
        ensure!(m.is_file(), "input is not a regular file");
        let stamp = stamp(&m);
        let read = || -> Result<Blob> {
            let b = Blob::read(&f)?;
            let now = f.metadata()?;
            // Not ctime: hard links to finished files come and go all the time.
            ensure!(
                (now.len(), now.mtime(), now.mtime_nsec()) == (m.len(), m.mtime(), m.mtime_nsec()),
                "input changed while reading"
            );
            Ok(b)
        };
        if m.len() < 64 << 10 {
            return read();
        }
        self.remembered(&("file/1", p, stamp), settled(&m), read)
    }
}
