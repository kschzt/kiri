//! Selectors, keys and digests of files. Digests are remembered between processes by
//! the full stat identity of the file.
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::Write,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    thread::{self, available_parallelism},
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
/// A shorter file is read faster than looked up.
const SMALL: u64 = 64 << 10;
/// The memory of digests that were already made.
pub struct Digests {
    dir: Option<PathBuf>,
    /// For a session, whose commands read the same sources again and again.
    files: Mutex<HashMap<PathBuf, (Stamp, Blob)>>,
}
impl Digests {
    pub fn new(dir: Option<PathBuf>) -> Self {
        let files = Mutex::default();
        Self { dir, files }
    }
    /// A digest that is made once for each `key`. Losing the memory only costs time.
    /// `settled` says whether a new one may be remembered.
    pub fn remembered(
        &self,
        key: &impl Serialize,
        settled: bool,
        make: impl FnOnce() -> Result<Blob>,
    ) -> Result<Blob> {
        let known = self.recall::<Blob>(key);
        if let Some(b) = known.filter(|b| b.validate().is_ok()) {
            return Ok(b);
        }
        let b = make()?;
        if settled {
            self.remember(key, &b);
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
    /// Something found out before, if `key` names all that it depends on.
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
    /// The digests of many files. Before a link, all the libraries that were just compiled
    /// are read while Cargo waits, so this uses several processors.
    pub fn all<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<BTreeMap<&'a PathBuf, Blob>> {
        let paths: Vec<_> = BTreeSet::from_iter(paths).into_iter().collect();
        let (next, found) = (AtomicUsize::new(0), Mutex::new(BTreeMap::new()));
        let work = || -> Result<()> {
            while let Some(p) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                let b = self.of(p)?;
                found.lock().unwrap().insert(*p, b);
            }
            Ok(())
        };
        let most = available_parallelism().map_or(1, usize::from).min(8);
        thread::scope(|s| {
            let others: Vec<_> = (1..most.min(paths.len())).map(|_| s.spawn(work)).collect();
            let mine = work();
            others
                .into_iter()
                .fold(mine, |r, t| r.and(t.join().expect("no panics")))
        })?;
        Ok(found.into_inner().unwrap())
    }
    /// Remember the contents of a file that was just finished, for the commands that read
    /// it next. Only for the process that knows it is finished, and that read `contents`
    /// long enough after `finished` for a later change to show in the file's times.
    pub fn learn(&self, p: &Path, finished: &fs::Metadata, contents: &Blob) -> Result<()> {
        let m = fs::metadata(p)?;
        let same = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        ensure!(same(&m) == same(finished), "replaced");
        if m.len() >= SMALL {
            self.remember(&("file/1", p, stamp(&m)), contents);
        }
        Ok(())
    }
    /// The digest of a file.
    pub fn of(&self, p: &Path) -> Result<Blob> {
        let known = |m| match self.files.lock().unwrap().get(p) {
            Some((s, b)) if *s == stamp(&m) => Some(b.clone()),
            _ => None,
        };
        if let Some(b) = fs::metadata(p).ok().and_then(known) {
            return Ok(b);
        }
        let f = File::open(p)?;
        let m = f.metadata()?;
        ensure!(m.is_file(), "input is not a regular file");
        let (stamp, settled) = (stamp(&m), settled(&m));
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
        let b = match m.len() < SMALL {
            true => read()?,
            false => self.remembered(&("file/1", p, stamp), settled, read)?,
        };
        if settled {
            let mut files = self.files.lock().unwrap();
            files.insert(p.into(), (stamp, b.clone()));
        }
        Ok(b)
    }
}
