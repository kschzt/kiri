//! The local and the shared store: which there are, and one entry in either.
use super::{
    executor::when_idle,
    limit::{self, Filed},
    services::{ci, folder, Marks},
    stage::Stage,
};
use crate::{
    remote::{is_packed, Copying, Remote},
    Blob,
};
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs::{self, File},
    future::Future,
    io::{self, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, SystemTime},
};
use tokio::{runtime::Runtime, sync::OnceCell};

pub const LOOKUP: Duration = Duration::from_secs(3);
/// Between two questions whether a store answers again.
const PAUSE: Duration = Duration::from_secs(1);
pub const TRANSFER: Duration = Duration::from_secs(300);
/// What a command wrote to stdout and stderr.
pub type Streams = (Vec<u8>, Vec<u8>);

/// The configured stores.
pub struct Stores {
    tiers: Vec<Arc<Tier>>,
    dir: Option<PathBuf>,
    pub marks: Marks,
    /// In a session: the connections live on it.
    runtime: Option<Runtime>,
}
pub struct Tier {
    pub name: &'static str,
    url: String,
    instance: String,
    kept: Option<Kept>,
}
/// The connection of a session.
struct Kept {
    /// All compiles wait for the same first attempt.
    first: OnceCell<()>,
    /// Or why there is none now.
    now: Mutex<Result<Arc<Store>, String>>,
    /// Whether somebody asks if the store answers again.
    asking: AtomicBool,
    /// How long to wait before asking the next time.
    pause: Mutex<Duration>,
}
impl Stores {
    /// `dir` is shared by all processes of this user.
    pub fn from_env(dir: Option<PathBuf>, marks: Marks) -> Self {
        let set = |k| env::var(k).ok().filter(|v| !v.is_empty());
        let local = set("KIRI_LOCAL_STORE").map(|d| ("local", format!("file://{d}")));
        let shared = set("KIRI_STORE_URL").map(|u| ("shared", u));
        let tiers = [local, shared].into_iter().flatten();
        Self {
            tiers: tiers
                .map(|(name, url)| Tier::new(name, url, set("KIRI_STORE_INSTANCE")))
                .collect(),
            dir,
            marks,
            runtime: None,
        }
    }
    #[cfg(test)]
    pub fn at(dir: &Path) -> Self {
        let mut stores = Self {
            tiers: vec![Tier::new(
                "local",
                format!("file://{}", dir.display()),
                None,
            )],
            dir: None,
            marks: Marks::default(),
            runtime: None,
        };
        stores.keep_open().unwrap();
        stores
    }
    /// For a session: without a local store of the user's, the one that Kiri keeps. In
    /// CI a copy of what the shared store has would be thrown away.
    pub fn with_own(&mut self) {
        let shared = ci() && !self.tiers.is_empty();
        if shared || self.tiers.iter().any(|t| t.url.starts_with("file://")) {
            return;
        }
        let Some(dir) = limit::folder() else { return };
        let url = format!("file://{}", dir.join("store").display());
        self.tiers.insert(0, Tier::new("local", url, None));
    }
    /// Connect once. Not for a process that forks: a runtime has threads.
    pub fn keep_open(&mut self) -> io::Result<()> {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        self.runtime = Some(runtime.worker_threads(2).enable_all().build()?);
        for tier in &mut self.tiers {
            Arc::get_mut(tier).expect("not in use yet").kept = Some(Kept {
                first: OnceCell::new(),
                now: Mutex::new(Err(String::new())),
                asking: AtomicBool::new(false),
                pause: Mutex::default(),
            });
        }
        Ok(())
    }
    pub fn block_on<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        match &self.runtime {
            Some(runtime) => runtime.block_on(f),
            // For one exchange: no thread of it may be left when the process forks.
            None => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(f),
        }
    }
    /// Whether there is no store at all. While one only does not answer, compiles go on
    /// as usual: it may answer again when they end.
    pub fn none(&self) -> bool {
        self.tiers.is_empty()
    }
    /// Those that answer, the nearest first.
    pub fn tiers(&self) -> Vec<&Arc<Tier>> {
        let up = |t: &&Arc<Tier>| match &t.kept {
            Some(k) => !k.first.initialized() || k.now.lock().unwrap().is_ok(),
            None => !self.marks.is_set(&format!("down-{}", t.name)),
        };
        self.tiers.iter().filter(up).collect()
    }
    /// Wait until fewer than eight uploads run. Test programs can take longer to upload
    /// than to compile, and would otherwise pile up and slow the build down.
    pub fn turn(&self, key: &Blob) -> Option<File> {
        let slot = format!("upload.{}", key.hash.as_bytes()[0] % 8);
        let f = File::create(self.dir.as_ref()?.join(slot)).ok()?;
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        Some(f)
    }
    /// Store something in every store that answers. One that has it is enough, and one
    /// that fails does not stop the others.
    pub fn everywhere(
        &self,
        send: impl AsyncFn(&Store) -> Result<()>,
        failed: impl Fn(&Arc<Tier>, &anyhow::Error),
    ) -> Result<()> {
        let mut stored = Err(anyhow!("no store answers"));
        for tier in self.tiers() {
            let sent = self.block_on(async {
                let db = tier.open().await?;
                within(TRANSFER, send(&db)).await
            });
            if let Err(e) = &sent {
                self.failed(tier, e);
                failed(tier, e);
            }
            if stored.is_err() {
                stored = sent;
            }
        }
        stored
    }
    /// Where a large file can be made: /tmp may be in memory.
    pub fn space(&self) -> PathBuf {
        let mut dirs = self
            .tiers
            .iter()
            .filter_map(|t| t.url.strip_prefix("file://"));
        let objects = dirs.next().map(|d| Path::new(d).join("objects"));
        let there = objects.filter(|d| fs::create_dir_all(d).is_ok());
        there.unwrap_or_else(env::temp_dir)
    }
    /// Nobody waits again for a store that did not answer, until it does. One slow answer on
    /// a busy machine is no reason to lose what the rest of the build makes.
    pub fn failed(&self, tier: &Arc<Tier>, e: &anyhow::Error) {
        if !e.is::<Unreachable>() {
            return;
        }
        let (Some(kept), Some(runtime)) = (&tier.kept, &self.runtime) else {
            self.marks.set(&format!("down-{}", tier.name));
            return;
        };
        *kept.now.lock().unwrap() = Err(format!("{:#}", e.root_cause()));
        if !kept.asking.swap(true, Relaxed) {
            let tier = Arc::clone(tier);
            // One that fails again and again is asked less and less often: each time that it
            // is taken back, somebody may wait for it.
            let mut next = kept.pause.lock().unwrap();
            let pause = *next;
            *next = PAUSE.max(pause * 2);
            runtime.spawn(async move {
                tokio::time::sleep(pause).await;
                let kept = tier.kept.as_ref().unwrap();
                loop {
                    let store = tier.connect(true).await;
                    if store.is_ok() {
                        // First this: another failure after it needs somebody who asks.
                        kept.asking.store(false, Relaxed);
                        *kept.now.lock().unwrap() = store.map_err(|_| String::new());
                        return;
                    }
                    tokio::time::sleep(PAUSE).await;
                }
            });
        }
    }
}
impl Tier {
    fn new(name: &'static str, url: String, instance: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            name,
            url,
            instance: instance.unwrap_or_default(),
            kept: None,
        })
    }
    pub async fn open(&self) -> Result<Arc<Store>> {
        let Some(kept) = &self.kept else {
            return self.connect(false).await;
        };
        let first = || async {
            let store = self.connect(false).await;
            *kept.now.lock().unwrap() = store.map_err(|e| format!("{:#}", e.root_cause()));
        };
        kept.first.get_or_init(first).await;
        let now = kept.now.lock().unwrap().clone();
        now.map_err(|e| anyhow!(e).context(Unreachable))
    }
    /// With `ask`, only a store that also answers a question counts.
    async fn connect(&self, ask: bool) -> Result<Arc<Store>> {
        let store = within(LOOKUP, async {
            let store = Store::new(&self.url, &self.instance).await?;
            if ask {
                store.answers().await?;
            }
            Ok(store)
        });
        store.await.map(Arc::new).context(Unreachable)
    }
}
/// A store that does not answer, as opposed to one damaged entry.
#[derive(Debug)]
struct Unreachable;
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no answer")
    }
}
pub async fn within<T>(limit: Duration, f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, f).await.context(Unreachable)?
}

/// The format of an entry. Change it together with `Record`.
const FORMAT: &str = "kiri/isolated-reported-dso-compiler-files/1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: String,
    action: Blob,
    stdout: Blob,
    stderr: Blob,
    files: Vec<Member>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    name: String,
    mode: u32,
    contents: Blob,
}
/// Entries lead from a key to the digest of a `Record`; objects are named by digest.
pub enum Store {
    Directory(PathBuf),
    Remote(Box<Remote>),
}
impl Store {
    async fn new(url: &str, instance: &str) -> Result<Self> {
        let Some(dir) = url.strip_prefix("file://").map(PathBuf::from) else {
            let mut r = Remote::connect(url, instance, true).await?;
            r.fetching = folder().map(|d| d.join("fetching"));
            return Ok(Self::Remote(Box::new(r)));
        };
        for n in ["objects", "entries", "results"] {
            fs::create_dir_all(dir.join(n))?;
        }
        Ok(Self::Directory(dir))
    }
    /// As `Remote::moved`. A folder does not hang.
    pub fn moved(&self) -> Option<u64> {
        match self {
            Self::Directory(_) => None,
            Self::Remote(r) => Some(r.moved()),
        }
    }
    async fn lookup(&self, entry: &Blob) -> Result<Option<Blob>> {
        match self {
            Self::Directory(d) => match fs::read(d.join("entries").join(name(entry))) {
                Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::Remote(r) => r.lookup(entry).await,
        }
    }
    /// Put each object at its path and check its contents. False if one is gone: a store
    /// may drop objects that an entry still names.
    async fn fetch(&self, objects: &BTreeMap<Blob, PathBuf>) -> Result<bool> {
        let done = match self {
            Self::Directory(d) => objects.iter().try_for_each(|(b, to)| {
                b.validate()?;
                let made = Blob::read(Copying(open(d, b)?, File::create(to)?))?;
                ensure!(made == *b, "corrupt object");
                Ok(())
            }),
            Self::Remote(r) => r.fetch(objects).await,
        };
        let gone = |e: &anyhow::Error| {
            let file = e.downcast_ref::<io::Error>();
            let object = e.downcast_ref::<tonic::Status>();
            file.is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                || object.is_some_and(|s| s.code() == tonic::Code::NotFound)
        };
        match done {
            Err(e) if gone(&e) => Ok(false),
            done => done.map(|()| true),
        }
    }
    /// What is stored under `entry`. `dir` is for its document.
    async fn record(&self, entry: &Blob, dir: &Path) -> Result<Option<Record>> {
        let Some(manifest) = self.lookup(entry).await? else {
            return Ok(None);
        };
        let at = dir.join(name(&manifest));
        if !self.fetch(&[(manifest, at.clone())].into()).await? {
            return Ok(None);
        }
        let r: Record = serde_json::from_slice(&fs::read(at)?)?;
        let same = r.action == *entry && r.format == FORMAT;
        ensure!(same, "not the expected entry");
        Ok(Some(r))
    }
    /// Stores something and reads it back: a server can keep entries, contents and the list
    /// of what it has in different places, and each of them can hang. One that refuses has
    /// answered.
    async fn answers(&self) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let asks = Blob::bytes(b"kiri asks");
        fs::write(&from, b"kiri asks")?;
        self.lookup(&asks).await?;
        if let Self::Remote(r) = self {
            let _ = r.put(&[(asks.clone(), from)].into()).await;
            self.fetch(&[(asks, to)].into()).await?;
        }
        Ok(())
    }
    /// Whether everything stored under `key` is there. A server answers for the contents
    /// of what it has.
    pub async fn whole(&self, key: &Blob) -> Result<bool> {
        let dir = tempfile::tempdir()?;
        let Some(r) = self.record(&entry(key)?, dir.path()).await? else {
            return Ok(false);
        };
        let mut objects: BTreeSet<_> = r.files.into_iter().map(|f| f.contents).collect();
        objects.extend([r.stdout, r.stderr]);
        match self {
            Self::Directory(d) => {
                let all = || objects.iter().all(|b| holds(d, b));
                Ok(when_idle(all))
            }
            Self::Remote(r) => Ok(r.missing(&objects).await?.is_empty()),
        }
    }
    /// Put the files stored under `key` into `dir`: all of them or, without a result, some.
    /// They must be `names`, and then only those that `also` allows.
    /// Returns every file with its digest too, which this has checked.
    pub async fn restore(
        &self,
        key: &Blob,
        names: &[String],
        also: impl Fn(&str) -> bool,
        dir: &Path,
    ) -> Result<Option<(Streams, Vec<(String, Blob)>)>> {
        let other = tempfile::tempdir_in(dir)?;
        let at = |b: &Blob| other.path().join(name(b));
        let Some(r) = self.record(&entry(key)?, other.path()).await? else {
            return Ok(None);
        };
        let (first, rest) = r.files.split_at(names.len().min(r.files.len()));
        let same = first.iter().map(|f| &f.name).eq(names.iter());
        ensure!(
            same && rest.iter().all(|f| also(&f.name)),
            "not the expected files"
        );
        let mut objects = BTreeMap::new();
        for f in &r.files {
            objects
                .entry(f.contents.clone())
                .or_insert(dir.join(&f.name));
        }
        for b in [&r.stdout, &r.stderr] {
            objects.entry(b.clone()).or_insert(at(b));
        }
        if !self.fetch(&objects).await? {
            return Ok(None);
        }
        for f in &r.files {
            // Separate files, also where the contents agree.
            let (from, to) = (&objects[&f.contents], dir.join(&f.name));
            if *from != to {
                fs::copy(from, &to)?;
            }
            fs::set_permissions(&to, PermissionsExt::from_mode(f.mode))?;
        }
        let read = |b| fs::read(&objects[b]);
        let streams = (read(&r.stdout)?, read(&r.stderr)?);
        let files = r.files.into_iter().map(|f| (f.name, f.contents)).collect();
        Ok(Some((streams, files)))
    }
    /// Store the files `names` of `stage` under `key`. The entry is written last.
    pub async fn publish(
        &self,
        key: &Blob,
        names: &[String],
        stage: &Stage,
        streams: &Streams,
    ) -> Result<()> {
        let entry = entry(key)?;
        let copies = tempfile::tempdir()?;
        let mut objects = BTreeMap::new();
        let mut files = Vec::new();
        for n in names {
            let (contents, mode) = stage.describe(n)?;
            files.push(Member {
                name: n.clone(),
                mode,
                contents: contents.clone(),
            });
            objects.insert(contents, stage.source(n)?);
        }
        let mut add = |bytes: &[u8]| -> Result<Blob> {
            let b = Blob::bytes(bytes);
            let f = copies.path().join(name(&b));
            fs::write(&f, bytes)?;
            objects.insert(b.clone(), f);
            Ok(b)
        };
        let record = Record {
            format: FORMAT.into(),
            action: entry.clone(),
            stdout: add(&streams.0)?,
            stderr: add(&streams.1)?,
            files,
        };
        let manifest = add(&sorted(&record)?)?;
        match self {
            Self::Directory(d) => when_idle(|| keep(d, &entry, &manifest, &objects)),
            Self::Remote(r) => {
                r.publish_files(&entry, &manifest, objects, copies.path())
                    .await
            }
        }
    }
}
/// Every use in a session has the same time, so `limit` can tell what one build used.
static BUILD: LazyLock<SystemTime> = LazyLock::new(SystemTime::now);
impl Store {
    /// For `limit`: a new result, and the other entry that belongs to it.
    pub fn file(&self, group: &Blob, key: &Blob, other: &Blob, after: usize) -> Result<()> {
        if let Self::Directory(d) = self {
            let filed = Filed {
                group: group.hash.clone(),
                list: name(&entry(other)?),
                after,
            };
            let mut f = tempfile::NamedTempFile::new_in(d.join("results"))?;
            serde_json::to_writer(&mut f, &filed)?;
            f.as_file().set_modified(*BUILD)?;
            f.persist(d.join("results").join(name(&entry(key)?)))?;
        }
        Ok(())
    }
    /// For `limit`: a result was used.
    pub fn used(&self, key: &Blob) -> Result<()> {
        if let Self::Directory(d) = self {
            let filed = File::options()
                .append(true)
                .open(d.join("results").join(name(&entry(key)?)))?;
            filed.set_modified(*BUILD)?;
        }
        Ok(())
    }
}
/// The files that the entry NAME of the store in `d` needs.
pub fn needs(d: &Path, name: &OsStr) -> Result<Vec<PathBuf>> {
    let manifest: Blob = serde_json::from_slice(&fs::read(d.join("entries").join(name))?)?;
    let at = object(d, &manifest);
    let r: Record = serde_json::from_reader(open(d, &manifest)?)?;
    let files = r.files.iter().map(|f| &f.contents);
    let files = files.chain([&r.stdout, &r.stderr]).map(|b| object(d, b));
    Ok(files.chain([at]).collect())
}
/// Atomic, and the last writer wins. Contents are checked when read, so an entry damaged by
/// a crash is made again.
fn keep(d: &Path, entry: &Blob, manifest: &Blob, objects: &BTreeMap<Blob, PathBuf>) -> Result<()> {
    for (b, f) in objects {
        if holds(d, b) {
            continue;
        }
        let mut made = tempfile::NamedTempFile::new_in(d.join("objects"))?;
        let packed = is_packed(f)?;
        if packed {
            io::copy(&mut File::open(f)?, &mut made)?;
        } else {
            zstd::stream::copy_encode(File::open(f)?, &mut made, 1)?;
        }
        made.persist(place(d, b, packed))?;
    }
    let mut made = tempfile::NamedTempFile::new_in(d.join("entries"))?;
    made.write_all(&sorted(manifest)?)?;
    made.persist(d.join("entries").join(name(entry)))?;
    Ok(())
}
fn entry(key: &Blob) -> Result<Blob> {
    Ok(Blob::bytes(&sorted(&(FORMAT, &key.hash))?))
}
fn name(b: &Blob) -> String {
    format!("{}-{}", b.hash, b.size)
}
/// Where a local store keeps an object, compressed. Reading that is faster than reading
/// the object itself, unless it is in memory already. One that is `packed` stays as it is.
fn place(store: &Path, b: &Blob, packed: bool) -> PathBuf {
    let end = if packed { "" } else { ".zst" };
    store.join("objects").join(name(b) + end)
}
fn object(store: &Path, b: &Blob) -> PathBuf {
    let packed = place(store, b, true);
    let there = packed.exists();
    if there {
        packed
    } else {
        place(store, b, false)
    }
}
fn open(store: &Path, b: &Blob) -> io::Result<Box<dyn io::Read>> {
    match File::open(place(store, b, true)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let f = File::open(place(store, b, false))?;
            Ok(Box::new(zstd::Decoder::new(f)?))
        }
        f => Ok(Box::new(f?)),
    }
}
fn holds(store: &Path, b: &Blob) -> bool {
    let read = || Blob::read(open(store, b)?);
    read().is_ok_and(|x| x == *b)
}
/// JSON with sorted object keys, which every version writes alike.
fn sorted(v: &impl Serialize) -> Result<Vec<u8>> {
    let mut j = serde_json::to_value(v)?;
    j.sort_all_objects();
    Ok(serde_json::to_vec(&j)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread, time::Instant};
    /// Otherwise each of many compiles would wait for an attempt of its own, in turn.
    #[test]
    fn a_session_tries_to_connect_only_once() {
        let there = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = there.local_addr().unwrap();
        drop(there);
        let mut stores = Stores::at(Path::new("/nowhere"));
        Arc::get_mut(&mut stores.tiers[0]).unwrap().url = format!("grpc://{at}");
        let open = || stores.block_on(stores.tiers[0].open());
        assert!(open().err().unwrap().is::<Unreachable>());
        let _back = TcpListener::bind(at).unwrap();
        assert!(open().err().unwrap().is::<Unreachable>());
    }
    #[test]
    fn a_store_that_answers_again_is_used_again() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("place");
        // No folder can be made below a file.
        fs::write(&place, "").unwrap();
        let stores = Stores::at(&place.join("store"));
        let tier = Arc::clone(stores.tiers()[0]);
        let e = stores.block_on(tier.open()).err().unwrap();
        stores.failed(&tier, &e);
        thread::sleep(PAUSE * 2);
        assert!(stores.tiers().is_empty());
        fs::remove_file(place).unwrap();
        // Then a single answer that took too long.
        for _ in 0..2 {
            let start = Instant::now();
            while stores.tiers().is_empty() {
                assert!(start.elapsed() < PAUSE * 5);
                thread::sleep(PAUSE / 50);
            }
            stores.block_on(tier.open()).unwrap();
            stores.failed(&tier, &e);
        }
    }
}
