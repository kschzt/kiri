//! Selectors, keys and digests of files. Digests are remembered between processes by
//! the full stat identity of the file.
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

type Stamp = (u64, u64, u64, u32, i64, i64, i64, i64);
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
    compilers: Option<Mutex<BTreeMap<PathBuf, (PathBuf, Blob)>>>,
    /// Held while an answer is found out.
    asked: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>,
}
impl Digests {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            compilers: None,
            asked: Mutex::default(),
        }
    }
    pub fn keep_compilers(&mut self) {
        self.compilers = Some(Mutex::default());
    }
    /// What `make` finds out about a compiler. A session asks once: a toolchain does
    /// not change while it builds. `make` says whether this file is the compiler
    /// itself; what a proxy starts depends on more than the file.
    pub fn compiler(
        &self,
        file: PathBuf,
        make: impl FnOnce() -> Result<(PathBuf, Blob, bool)>,
    ) -> Result<(PathBuf, Blob)> {
        let known = |k: &Mutex<BTreeMap<_, _>>| k.lock().unwrap().get(&file).cloned();
        if let Some(found) = self.compilers.as_ref().and_then(known) {
            return Ok(found);
        }
        let (sysroot, id, itself) = make()?;
        if let (Some(kept), true) = (&self.compilers, itself) {
            let mut kept = kept.lock().unwrap();
            kept.insert(file, (sysroot.clone(), id.clone()));
        }
        Ok((sysroot, id))
    }
    /// A digest that is made once for each `key`. Losing the memory only costs time.
    pub fn remembered(
        &self,
        key: &impl Serialize,
        settled: bool,
        make: impl FnOnce() -> Result<Blob>,
    ) -> Result<Blob> {
        self.kept(key, settled, |b: &Blob| b.validate().is_ok(), make)
    }
    /// The same for any answer that depends on `key` alone.
    pub fn kept<T: Serialize + DeserializeOwned>(
        &self,
        key: &impl Serialize,
        settled: bool,
        valid: impl Fn(&T) -> bool,
        make: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let slot = match &self.dir {
            Some(d) if settled => Some((d.join(Blob::of(key)?.hash), d)),
            _ => None,
        };
        let Some((p, d)) = slot else {
            return make();
        };
        let known = || {
            let found = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
            valid(&found).then_some(found)
        };
        if let Some(found) = known() {
            return Ok(found);
        }
        // One finds it out, and the others wait: after an edit, everything above the
        // edited crate asks the same questions at once.
        let asked = self
            .asked
            .lock()
            .unwrap()
            .entry(p.clone())
            .or_default()
            .clone();
        let _asked = asked.lock();
        if let Some(found) = known() {
            return Ok(found);
        }
        let b = make()?;
        let _ = (|| -> Result<()> {
            let mut t = tempfile::NamedTempFile::new_in(d)?;
            t.write_all(&serde_json::to_vec(&b)?)?;
            t.persist(&p)?;
            Ok(())
        })();
        Ok(b)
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
