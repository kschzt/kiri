//! Selectors, keys and digests of files. Digests are remembered between processes by
//! the full stat identity of the file.
use super::{
    files::{identity, same},
    held::Held,
};
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, Metadata},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::{self, available_parallelism},
    time::{Duration, SystemTime, UNIX_EPOCH},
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
/// File times move in steps of a few milliseconds. A change so long after another shows in
/// them.
pub const STEP: Duration = Duration::from_millis(20);
/// A stat identity only proves unchanged contents once the clock has moved on.
pub fn settled(m: &fs::Metadata) -> bool {
    // Some file systems only have whole seconds.
    let step = match m.ctime_nsec() {
        0 => Duration::from_secs(2),
        _ => STEP,
    };
    let changed = Duration::new(m.ctime().max(0) as u64, m.ctime_nsec() as u32);
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now >= changed + step)
}
/// The memory of digests that were already made.
pub struct Digests {
    dir: Option<PathBuf>,
    /// The files that this process has read. One edit makes it ask for the files of a package
    /// again and again.
    read: Mutex<HashMap<PathBuf, (Stamp, Blob)>>,
}
/// Reading a shorter file is faster than looking for its digest on the disk.
const SHORT: u64 = 64 << 10;
impl Digests {
    pub fn new(dir: Option<PathBuf>) -> Self {
        let read = Mutex::default();
        Self { dir, read }
    }
    /// What the processes of this user share.
    pub fn folder(&self) -> Option<&Path> {
        self.dir.as_deref()
    }
    /// A digest that is made once for each `key`. Losing the memory only costs time.
    pub fn remembered(
        &self,
        key: &impl Serialize,
        make: impl FnOnce() -> Result<Blob>,
    ) -> Result<Blob> {
        let known = self.recall::<Blob>(key);
        if let Some(b) = known.filter(|b| b.validate().is_ok()) {
            return Ok(b);
        }
        let b = make()?;
        self.remember(key, &b);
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
        let _turn = self.turn(&Blob::of(key)?.hash);
        if let Some(known) = self.recall(key) {
            return Ok(known);
        }
        let made = make()?;
        self.remember(key, &made);
        Ok(made)
    }
    /// Waits until no other process has this turn, and has it until the file is dropped.
    pub fn turn(&self, name: &str) -> Option<File> {
        let f = File::create(self.dir.as_ref()?.join(format!("{name}.turn"))).ok()?;
        f.lock().ok().map(|()| f)
    }
    /// The turn to read `p`, which looks like `then`. A short file is read without one.
    pub fn reading(&self, p: &Path, then: &Metadata) -> Option<File> {
        let name = (then.len() >= SHORT).then(|| Blob::of(&("file/1", p, stamp(then))))?;
        self.turn(&name.ok()?.hash)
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
            let slot = d.join(Blob::of(key)?.hash);
            // ext4 writes a file that replaces another one to the disk before anybody else can
            // make a file in the folder.
            let _ = fs::remove_file(&slot);
            t.persist(slot)?;
            Ok(())
        })();
    }
    /// Remember the contents of a file that was just finished, for the commands that read
    /// it next. Only for the process that knows it is finished, and that read `contents`
    /// long enough after `finished` for a later change to show in the file's times.
    pub fn learn(&self, p: &Path, finished: &fs::Metadata, contents: &Blob) -> Result<()> {
        let m = fs::metadata(p)?;
        ensure!(same(p, &identity(finished), &identity(&m)), "replaced");
        self.know(p, &m, contents);
        Ok(())
    }
    /// What `p` contains, if it still looks like `then`.
    pub fn know(&self, p: &Path, then: &Metadata, contents: &Blob) {
        if then.len() >= SHORT {
            self.remember(&("file/1", p, stamp(then)), contents);
        }
        let known = (stamp(then), contents.clone());
        self.read.lock().unwrap().insert(p.into(), known);
    }
    /// What `p` contained when it looked like `then`, if that is known.
    pub fn known(&self, p: &Path, then: &Metadata) -> Option<Blob> {
        if let Some((s, b)) = self.read.lock().unwrap().get(p) {
            if *s == stamp(then) {
                return Some(b.clone());
            }
        }
        let name = || ("file/1", p, stamp(then));
        let known = (then.len() >= SHORT).then(|| self.recall::<Blob>(&name()))??;
        known.validate().ok()?;
        let new = (stamp(then), known.clone());
        self.read.lock().unwrap().insert(p.into(), new);
        Some(known)
    }
    /// The digest of a file.
    pub fn of(&self, p: &Path) -> Result<Blob> {
        match fs::metadata(p).ok().and_then(|m| self.known(p, &m)) {
            Some(known) => Ok(known),
            None => Held::alone(p)?.digest(self),
        }
    }
}
/// The metadata of the libraries that this session compiled and did not restore.
#[derive(Default)]
pub struct Made(Mutex<HashMap<PathBuf, Arc<OnceLock<Option<Blob>>>>>);
impl Made {
    /// Before it is compiled.
    pub fn add(&self, metadata: PathBuf) {
        self.0.lock().unwrap().insert(metadata, Arc::default());
    }
    pub fn remove(&self, metadata: &Path) {
        self.0.lock().unwrap().remove(metadata);
    }
    pub fn has(&self, metadata: &Path) -> bool {
        self.0.lock().unwrap().contains_key(metadata)
    }
    /// The digest, if it was compiled here. It is read once for all who ask.
    pub fn digest(&self, metadata: &Path) -> Option<Blob> {
        let once = self.0.lock().unwrap().get(metadata)?.clone();
        let read = || Blob::read(File::open(metadata).ok()?).ok();
        once.get_or_init(read).clone()
    }
}
thread_local! {
    /// Set in a thread that is one of several for the same work, or should be the only one.
    static ONE_OF_MANY: Cell<bool> = const { Cell::new(false) };
}
/// `work` with this thread alone. To wake several processors for short work beside a compiler
/// makes that slower, also if others are idle.
pub fn alone<T>(work: impl FnOnce() -> T) -> T {
    let was = ONE_OF_MANY.replace(true);
    let made = work();
    ONE_OF_MANY.set(was);
    made
}
/// What `make` finds out about each of many things, with several processors: before a link,
/// all the libraries that were just compiled are read. Within another `each` it takes one.
pub fn each<K: Ord + Copy + Send + Sync, T: Send>(
    all: impl IntoIterator<Item = K>,
    make: impl Fn(K) -> Result<T> + Sync,
) -> Result<BTreeMap<K, T>> {
    let all: Vec<_> = BTreeSet::from_iter(all).into_iter().collect();
    if ONE_OF_MANY.get() || all.len() < 2 {
        return all.into_iter().map(|k| Ok((k, make(k)?))).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || -> Result<Vec<(K, T)>> {
        let mut found = vec![];
        while let Some(k) = all.get(next.fetch_add(1, Ordering::Relaxed)) {
            // After an error nobody needs the others.
            let made = make(*k).inspect_err(|_| next.store(all.len(), Ordering::Relaxed))?;
            found.push((*k, made));
        }
        Ok(found)
    };
    let one = || {
        ONE_OF_MANY.set(true);
        work()
    };
    let most = available_parallelism().map_or(1, usize::from).min(8);
    let found = thread::scope(|s| {
        let all: Vec<_> = (0..most.min(all.len())).map(|_| s.spawn(one)).collect();
        let all = all.into_iter().map(|t| t.join().expect("no panics"));
        all.collect::<Result<Vec<_>>>()
    })?;
    Ok(found.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_finds_out_about_all_or_gives_an_error() -> Result<()> {
        let found = each((0..100).chain(50..150), |n| {
            let more = each(0..n % 5, |m| Ok(n * m))?;
            Ok(more.into_values().sum::<usize>())
        })?;
        let sum = |n: usize| (n, (0..n % 5).map(|m| n * m).sum());
        assert_eq!(found, (0..150).map(sum).collect());
        assert!(each(0..0, |n: usize| Ok(n))?.is_empty());
        assert!(each(0..100, |n| {
            ensure!(n != 70, "not this one");
            Ok(())
        })
        .is_err());
        // The next one has several threads again.
        assert!(!ONE_OF_MANY.get());
        Ok(())
    }
}
