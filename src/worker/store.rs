//! The local and the shared store: which there are, and one entry in either.
use super::{
    early::Asks,
    executor::when_idle,
    limit::{self, Filed},
    pieces::{self, Pieces},
    remote,
    services::{ci, folder},
    space::{fits, made},
    stage::Item,
};
use crate::{
    execution::pool::{Pool, QUEUE},
    remote::{check, is_packed, pace::Slower, within, Copying, Remote, Unreachable, MOST, SILENT},
    Blob,
};
use anyhow::{anyhow, ensure, Result};
use futures_util::{
    future::{join_all, select, try_join, try_join_all, Either},
    stream, StreamExt, TryStreamExt,
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error as _,
    ffi::OsStr,
    fs::{self, File},
    future::Future,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, SystemTime},
};
use tokio::{runtime::Runtime, sync::OnceCell};

/// Whether the store has it. The next build is told so, also if this one had no time to fetch
/// it: that may be on a quicker line.
fn is_there<T>(done: &Result<Option<T>>) -> bool {
    match done {
        Ok(done) => done.is_some(),
        Err(e) => matches!(e.downcast_ref(), Some(Slower::Contents(..))),
    }
}
/// To reach a store, and for the answer of a folder. A server has no limit in all while something
/// moves, see `Remote::answer`.
const LOOKUP: Duration = SILENT;
/// Between the first two questions whether a store answers again, and between later ones.
const PAUSE: Duration = Duration::from_secs(1);
const PAUSES: Duration = Duration::from_secs(10);
/// What a command wrote to stdout and stderr.
pub type Streams = (Vec<u8>, Vec<u8>);
/// That, and every file with its digest.
pub type Restored = (Streams, Vec<(String, Blob)>);

/// The configured stores.
pub struct Stores {
    tiers: Vec<Arc<Tier>>,
    /// Those of the shared store, which can fail while that answers.
    workers: Option<Arc<Tier>>,
    /// Why the address of the shared store is not used, until somebody is told.
    refused: Mutex<Option<String>>,
    /// The connections live on it.
    runtime: Runtime,
}
pub struct Tier {
    pub name: &'static str,
    url: String,
    instance: String,
    /// If it is there to run commands.
    pub pool: Option<Arc<Pool>>,
    /// The first connection, for which everybody waits.
    first: OnceCell<()>,
    /// Or why there is none.
    store: Mutex<Result<Arc<Store>, String>>,
    /// Whether somebody asks if the store answers again.
    asking: AtomicBool,
    /// How long to wait before asking the next time.
    pause: Mutex<Duration>,
}
impl Stores {
    pub fn from_env() -> io::Result<Self> {
        let set = |k| env::var(k).ok().filter(|v| !v.is_empty());
        let instance = set("KIRI_STORE_INSTANCE").unwrap_or_default();
        let local = set("KIRI_LOCAL_STORE").map(|d| format!("file://{d}"));
        let shared = set("KIRI_STORE_URL");
        let refused = shared.as_deref().and_then(|url| check(url).err());
        // Without a local store of the user's, the one that Kiri keeps. In CI a copy of what
        // the shared store has would be thrown away.
        let enough = |url: &String| ci() || refused.is_none() && url.starts_with("file://");
        let own = || Some(format!("file://{}", limit::store()?.display()));
        let local = local.or_else(|| match &shared {
            Some(url) if enough(url) => None,
            _ => own(),
        });
        let shared = shared.filter(|_| refused.is_none());
        let served = shared.clone().filter(|u| !u.starts_with("file://"));
        // Only for tests, which cannot wait that long.
        let queue = set("KIRI_REMOTE_QUEUE").and_then(|v| v.parse().ok());
        let queue = queue.map_or(QUEUE, Duration::from_secs);
        let platform = set("KIRI_REMOTE_PLATFORM").unwrap_or_default();
        let pool = || Pool::new(queue, &platform);
        let workers = served.map(|url| Tier::new("workers", url, &instance, Some(pool())));
        let tiers = [("local", local), ("shared", shared)];
        let tiers = tiers.into_iter().filter_map(|(n, u)| Some((n, u?)));
        let tiers = tiers.map(|(n, url)| Tier::new(n, url, &instance, None));
        let mut stores = Self::new(tiers.collect(), workers)?;
        let more = if stores.none() {
            ". This build has no store"
        } else {
            ""
        };
        let refused = refused.map(|e| format!("KIRI_STORE_URL is not used: {e}{more}"));
        stores.refused = Mutex::new(refused);
        Ok(stores)
    }
    /// What to say about the address of the shared store, once.
    pub fn refused(&self) -> Option<String> {
        self.refused.lock().unwrap().take()
    }
    fn new(tiers: Vec<Arc<Tier>>, workers: Option<Arc<Tier>>) -> io::Result<Self> {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = runtime.worker_threads(2).enable_all().build()?;
        let refused = Mutex::default();
        Ok(Self {
            tiers,
            workers,
            refused,
            runtime,
        })
    }
    #[cfg(test)]
    pub fn at(url: &str) -> Self {
        Self::new(vec![Tier::new("local", url.into(), "", None)], None).unwrap()
    }
    pub fn block_on<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        self.runtime.block_on(f)
    }
    /// Whether there is no store at all. While one only does not answer, compiles go on
    /// as usual: it may answer again when they end.
    pub fn none(&self) -> bool {
        self.tiers.is_empty()
    }
    /// Those that answer, the nearest first.
    pub fn tiers(&self) -> Vec<&Arc<Tier>> {
        self.tiers.iter().filter(|t| t.up()).collect()
    }
    /// If they answer. While the shared store does not, nobody finds that out a second time.
    pub fn workers(&self) -> Option<&Arc<Tier>> {
        let silent = || self.tiers.iter().any(|t| t.is_server() && !t.up());
        let workers = self.workers.as_ref();
        workers.filter(|t| t.up() && (t.first.initialized() || !silent()))
    }
    /// Whether one of them does not answer.
    pub fn down(&self) -> bool {
        self.tiers().len() < self.tiers.len()
    }
    /// Do `f` with the store of `tier`. If that does not answer, nobody waits for it again.
    pub fn with<T>(
        &self,
        tier: &Arc<Tier>,
        f: impl AsyncFnOnce(Arc<Store>) -> Result<T>,
    ) -> Result<T> {
        let mut used = None;
        let done = self.block_on(async {
            let db = tier.open().await?;
            used = Some(Arc::clone(&db));
            f(db).await
        });
        done.inspect_err(|e| self.failed(tier, used.as_ref(), e))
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
            let sent = self.with(tier, async |db| db.unless_silent(send(&db)).await);
            if let Err(e) = &sent {
                failed(tier, e);
            }
            if stored.is_err() {
                stored = sent;
            }
        }
        stored
    }
    /// Of the nearest store that is one.
    pub fn folder(&self) -> Option<PathBuf> {
        let mut folders = self.tiers.iter().map(|t| t.url.strip_prefix("file://"));
        folders.find_map(|d| d.map(Into::into))
    }
    /// The server among those that answer.
    pub fn server(&self) -> Option<&Arc<Tier>> {
        self.tiers().into_iter().find(|t| t.is_server())
    }
    /// Nobody waits again for a store that did not answer, until it does. One slow answer on
    /// a busy machine is no reason to lose what the rest of the build makes. Many can wait on
    /// one connection. Who gives up late says nothing about the next one: `used` is the store that
    /// failed, or none if it could not be reached.
    pub fn failed(&self, tier: &Arc<Tier>, used: Option<&Arc<Store>>, e: &anyhow::Error) {
        if !e.is::<Unreachable>() {
            return;
        }
        let why = e.root_cause().to_string();
        let mut store = tier.store.lock().unwrap();
        if matches!(&*store, Ok(now) if used.is_none_or(|used| !Arc::ptr_eq(used, now))) {
            return;
        }
        *store = Err(why.clone());
        drop(store);
        if let Some(pool) = &tier.pool {
            pool.lose(why);
        }
        if !tier.asking.swap(true, Relaxed) {
            let tier = Arc::clone(tier);
            // One that fails again and again is asked less and less often: each time that it
            // is taken back, somebody may wait for it.
            let mut next = tier.pause.lock().unwrap();
            let pause = *next;
            *next = PAUSE.max(pause * 2);
            drop(next);
            self.runtime.spawn(async move {
                tokio::time::sleep(pause).await;
                let mut pause = PAUSE;
                loop {
                    let store = tier.connect(true).await;
                    if store.is_ok() {
                        // First this: another failure after it needs somebody who asks.
                        tier.asking.store(false, Relaxed);
                        if let Some(pool) = &tier.pool {
                            pool.regain();
                        }
                        *tier.store.lock().unwrap() = store;
                        return;
                    }
                    tokio::time::sleep(pause).await;
                    pause = PAUSES.min(pause * 2);
                }
            });
        }
    }
}
impl Tier {
    fn new(name: &'static str, url: String, instance: &str, pool: Option<Pool>) -> Arc<Self> {
        Arc::new(Self {
            name,
            url,
            instance: instance.into(),
            pool: pool.map(Arc::new),
            first: OnceCell::new(),
            store: Mutex::new(Err(String::new())),
            asking: AtomicBool::new(false),
            pause: Mutex::default(),
        })
    }
    /// A server that other machines use too. Kiri's own store has rules for what goes first.
    pub fn is_server(&self) -> bool {
        !self.url.starts_with("file://")
    }
    fn up(&self) -> bool {
        !self.first.initialized() || self.store.lock().unwrap().is_ok()
    }
    pub async fn open(&self) -> Result<Arc<Store>> {
        let first = || async {
            let store = self.connect(false).await;
            *self.store.lock().unwrap() = store;
        };
        self.first.get_or_init(first).await;
        let store = self.store.lock().unwrap().clone();
        store.map_err(|why| anyhow!(why).context(Unreachable))
    }
    /// With `ask`, only a store that also answers a question counts.
    async fn connect(&self, ask: bool) -> Result<Arc<Store>, String> {
        if let Some(pool) = &self.pool {
            pool.platform()?;
        }
        let store = within(LOOKUP, async {
            let store = Store::new(&self.url, &self.instance).await?;
            if self.pool.is_some() {
                ensure!(store.runs().await?, "the service has no workers");
            } else if ask {
                store.answers().await?;
            }
            Ok(Arc::new(store))
        });
        let asks = async {
            let store = store.await?;
            if let (Some(pool), true, Store::Remote(r)) = (&self.pool, ask, &*store) {
                remote::ask(r.clone(), pool).await?;
            }
            Ok(store)
        };
        asks.await.map_err(|e: anyhow::Error| format!("{e:#}"))
    }
}

/// The format of an entry, and part of its name. Change it together with `Record`.
const FORMAT: &str = "kiri/entry/1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    action: Blob,
    stdout: Blob,
    stderr: Blob,
    files: Vec<Member>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    name: String,
    mode: u32,
    pub contents: Blob,
}
impl Member {
    /// A file that is in the store, though under no key yet.
    pub fn stored(name: String, contents: &Blob) -> Self {
        Self {
            name,
            mode: 0o600,
            contents: contents.clone(),
        }
    }
    pub fn of(i: &Item) -> Self {
        Self {
            name: i.name.clone(),
            mode: i.mode,
            contents: i.contents.clone(),
        }
    }
}
impl Record {
    /// All that a restore needs.
    fn objects(&self) -> impl Iterator<Item = &Blob> {
        let files = self.files.iter().map(|f| &f.contents);
        files.chain([&self.stdout, &self.stderr])
    }
}
/// Why nothing is found under a key.
pub enum Missing {
    All,
    /// An entry is there, but not everything it leads to.
    Part,
}
/// How a server has a large file that a worker made: in pieces, which the worker left there. So
/// it need not be sent again. The list of them has an entry of its own. An older version finds
/// that the file is gone.
#[derive(Clone)]
pub struct InPieces {
    /// The entry of the list, and the record that it leads to.
    pub list: (Blob, Blob),
    /// What has to be there: the list and the pieces.
    pub contents: Vec<Blob>,
}
impl InPieces {
    fn new(list: (Blob, Blob), pieces: &[Blob]) -> Self {
        let contents = [&list.1].into_iter().chain(pieces).cloned().collect();
        Self { list, contents }
    }
}
/// Files that could not be made from the pieces that a server has. It gets those whole.
static SPOILED: Mutex<BTreeSet<Blob>> = Mutex::new(BTreeSet::new());
/// None after an error that says so. A store that does not answer says nothing about the file,
/// nor does a connection that breaks: only then a status has a source.
fn or_spoil<T>(made: Result<T>, b: &Blob) -> Result<Option<T>> {
    let broken = |e: &anyhow::Error| {
        let status = e.downcast_ref::<tonic::Status>();
        e.is::<Unreachable>() || status.is_some_and(|s| s.source().is_some())
    };
    match made {
        Ok(made) => Ok(Some(made)),
        Err(e) if broken(&e) => Err(e),
        Err(_) => {
            SPOILED.lock().unwrap().insert(b.clone());
            Ok(None)
        }
    }
}
/// Where a piece is put. A server need not pack a file with such a name.
fn piece(b: &Blob) -> String {
    format!("{}.zst", name(b))
}
/// The key of the list for a file.
pub(super) fn in_pieces(whole: &Blob) -> Result<Blob> {
    Blob::of(&("kiri/pieces/1", whole))
}
/// What a store has under one key.
pub struct Stored {
    pub entry: Blob,
    pub record: Blob,
    pub contents: BTreeSet<Blob>,
    /// Those of them that it has in pieces.
    pub in_pieces: Packed,
}
pub type Packed = BTreeMap<Blob, InPieces>;
/// Entries lead from a key to the digest of a `Record`; objects are named by digest.
pub enum Store {
    Directory(PathBuf),
    Remote(Arc<Remote>),
}
impl Store {
    async fn new(url: &str, instance: &str) -> Result<Self> {
        let Some(dir) = url.strip_prefix("file://").map(PathBuf::from) else {
            let mut r = Remote::connect(url, instance, true).await?;
            r.fetching = folder().ok().map(|d| d.join("fetching"));
            return Ok(Self::Remote(Arc::new(r)));
        };
        for n in ["objects", "entries", "results"] {
            fs::create_dir_all(dir.join(n))?;
        }
        Ok(Self::Directory(dir))
    }
    pub fn is_server(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
    /// How many bytes a second it sends. None for a folder, and as long as nobody can know.
    pub fn speed(&self) -> Option<f64> {
        match self {
            Self::Directory(_) => None,
            Self::Remote(r) => r.speed(),
        }
    }
    async fn runs(&self) -> Result<bool> {
        match self {
            Self::Directory(_) => Ok(false),
            Self::Remote(r) => r.runs().await,
        }
    }
    /// Wait for `f`, unless this store hangs. A folder does not.
    pub async fn unless_silent<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        match self {
            Self::Directory(_) => f.await,
            Self::Remote(r) => r.unless_silent(f).await,
        }
    }
    /// Wait for the answer to a question, see `Remote::answer`.
    pub async fn answer<T>(
        &self,
        f: impl Future<Output = Result<T>>,
        without: impl Fn() -> Option<Duration>,
    ) -> Result<T> {
        match self {
            Self::Directory(_) => within(LOOKUP, f).await,
            Self::Remote(r) => r.answer(f, without).await,
        }
    }
    async fn lookup(&self, entry: &Blob) -> Result<Option<Blob>> {
        Ok(self.lookup_timed(entry).await?.map(|(record, _)| record))
    }
    /// Also how long the command ran, if a server was told. A folder is asked so quickly that
    /// nobody has a use for it.
    async fn lookup_timed(&self, entry: &Blob) -> Result<Option<(Blob, Option<Duration>)>> {
        match self {
            Self::Directory(d) => match fs::read(d.join("entries").join(name(entry))) {
                Ok(b) => Ok(Some((serde_json::from_slice(&b)?, None))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::Remote(r) => r.lookup(entry).await,
        }
    }
    /// So that the store sees that somebody uses them.
    pub async fn ask_for(&self, entries: &[Blob]) {
        let asked = stream::iter(entries).map(|e| self.lookup(e));
        asked.buffer_unordered(MOST).for_each(async |_| ()).await;
    }
    /// Put each object at its path and check its contents. False if one is gone: a store
    /// may drop objects that an entry still names.
    async fn fetch(&self, objects: &BTreeMap<Blob, PathBuf>) -> Result<bool> {
        self.fetch_with(objects, async |r, objects| r.fetch(objects).await)
            .await
    }
    /// The same for what nobody waits for yet.
    pub async fn fetch_early(&self, objects: &BTreeMap<Blob, PathBuf>) -> Result<bool> {
        self.fetch_with(objects, async |r, objects| r.fetch_early(objects).await)
            .await
    }
    async fn fetch_with(
        &self,
        objects: &BTreeMap<Blob, PathBuf>,
        remote: impl AsyncFn(&Remote, &BTreeMap<Blob, PathBuf>) -> Result<()>,
    ) -> Result<bool> {
        let done = match self {
            Self::Directory(d) => objects.iter().try_for_each(|(b, to)| {
                b.validate()?;
                let mut to = File::create(to)?;
                let made = open(d, b).map_err(Into::into);
                let made = made.and_then(|f| Blob::read(Copying(f, &mut to)));
                if made.as_ref().is_ok_and(|made| made == b) {
                    return Ok(());
                }
                // But perhaps only `to` has no space.
                if open(d, b).is_ok_and(|f| !is(f, b)) {
                    DAMAGED.lock().unwrap().insert(d.clone());
                    let _ = fs::remove_file(object(d, b));
                }
                made.and_then(|_| Err(anyhow!("corrupt object")))
            }),
            Self::Remote(r) => remote(r, objects).await,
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
    /// Which of these are not there. Asking counts as using them: a server that is full drops
    /// what nobody has used for the longest time.
    async fn gone(&self, objects: &BTreeSet<Blob>) -> Result<BTreeSet<Blob>> {
        match self {
            Self::Directory(d) => {
                let gone = || objects.iter().filter(|b| !holds(d, b)).cloned().collect();
                Ok(when_idle(gone))
            }
            Self::Remote(r) => r.missing(objects).await,
        }
    }
    /// Whether all of these are there. Only asks for their names.
    pub async fn has(&self, objects: &BTreeSet<Blob>) -> Result<bool> {
        match self {
            Self::Directory(d) => Ok(objects.iter().all(|b| object(d, b).exists())),
            Self::Remote(_) => Ok(self.gone(objects).await?.is_empty()),
        }
    }
    /// Fetch what is not here already.
    async fn fetch_rest(
        &self,
        objects: &BTreeMap<Blob, PathBuf>,
        early: Option<Asks<'_>>,
    ) -> Result<bool> {
        let rest = match early {
            Some(e) => e.take(self, objects).await,
            None => Cow::Borrowed(objects),
        };
        self.fetch_now(&rest, early).await
    }
    /// The hint gives way to this.
    async fn fetch_now(
        &self,
        objects: &BTreeMap<Blob, PathBuf>,
        early: Option<Asks<'_>>,
    ) -> Result<bool> {
        if objects.is_empty() {
            return Ok(true);
        }
        let _waits = early.as_ref().map(|e| e.waits());
        self.fetch(objects).await
    }
    /// The contents of those that are there, by way of files in a folder in `dir`.
    async fn read(
        &self,
        objects: &BTreeSet<Blob>,
        dir: &Path,
        early: Option<Asks<'_>>,
    ) -> Result<BTreeMap<Blob, Vec<u8>>> {
        if objects.is_empty() {
            return Ok(BTreeMap::new());
        }
        let dir = tempfile::tempdir_in(dir)?;
        let at = |b: &Blob| (b.clone(), dir.path().join(name(b)));
        let mut there: BTreeMap<_, _> = objects.iter().map(at).collect();
        if !self.fetch_rest(&there, early).await? {
            let gone = self.gone(objects).await?;
            for f in there.values() {
                let _ = fs::remove_file(f);
            }
            there.retain(|b, _| !gone.contains(b));
            if gone.is_empty() || !self.fetch(&there).await? {
                there.clear();
            }
        }
        let read = |(b, at)| Ok((b, fs::read(at)?));
        there.into_iter().map(read).collect()
    }
    /// What is stored under each of `keys`. `dir` is for the documents.
    async fn records(&self, keys: &[Blob], dir: &Path) -> Result<Vec<Result<Record, Missing>>> {
        let entries: Vec<_> = keys.iter().map(entry).collect::<Result<_>>()?;
        let asked = stream::iter(&entries).map(|e| self.lookup(e));
        let found: Vec<_> = asked.buffered(MOST).try_collect().await?;
        self.read_records(&entries, &found, dir, None).await
    }
    async fn read_records(
        &self,
        entries: &[Blob],
        found: &[Option<Blob>],
        dir: &Path,
        early: Option<Asks<'_>>,
    ) -> Result<Vec<Result<Record, Missing>>> {
        let manifests = found.iter().flatten().cloned().collect();
        let read = self.read(&manifests, dir, early).await?;
        let record = |(entry, manifest): (&Blob, &Option<Blob>)| {
            let Some(manifest) = manifest else {
                return Ok(Err(Missing::All));
            };
            let Some(text) = read.get(manifest) else {
                return Ok(Err(Missing::Part));
            };
            let r: Record = serde_json::from_slice(text)?;
            ensure!(r.action == *entry, "not the expected entry");
            Ok(Ok(r))
        };
        entries.iter().zip(found).map(record).collect()
    }
    /// Whether `restore` takes the last build's record of `key` first.
    pub fn was_known(&self, key: &Blob, early: Option<Asks<'_>>) -> Result<bool> {
        let entry = entry(key)?;
        Ok(early.is_some_and(|e| e.record(self, &entry).is_some()))
    }
    /// What is stored under `key`, put in place by `put`, which gives None if some of it is gone.
    /// The last build's record comes first, if there is one: it is here already.
    async fn first_whole<T>(
        &self,
        key: &Blob,
        dir: &Path,
        early: Option<Asks<'_>>,
        put: impl AsyncFn(Record) -> Result<Option<T>>,
    ) -> Result<Result<T, Missing>> {
        let entry = entry(key)?;
        let known = early.and_then(|e| e.record(self, &entry));
        if let Some(known) = &known {
            let found = [Some(known.clone())];
            let read = self.read_records(std::slice::from_ref(&entry), &found, dir, early);
            if let Some(Ok(r)) = read.await.ok().and_then(|mut r| r.pop()) {
                let contents = r.objects().cloned().collect();
                let done = put(r).await;
                if is_there(&done) {
                    if let Some(e) = early {
                        e.used(&entry, known, contents);
                    }
                    return Ok(done?.ok_or(Missing::Part));
                }
            }
        }
        let without = || early.and_then(|e| e.without());
        let found = self.answer(self.lookup_timed(&entry), without).await?;
        let (record, took) = found.unzip();
        if let (Some(e), Some(took)) = (early, took.flatten()) {
            e.took_before(took);
        }
        let found = [record];
        let read = self.read_records(std::slice::from_ref(&entry), &found, dir, early);
        let record = match read.await?.pop().unwrap_or(Err(Missing::All)) {
            Ok(r) => r,
            Err(missing) => return Ok(Err(missing)),
        };
        let contents = record.objects().cloned().collect();
        let done = put(record).await;
        if let (Some(e), Some(record), true) = (early, &found[0], is_there(&done)) {
            e.used(&entry, record, contents);
        }
        Ok(done?.ok_or(Missing::Part))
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
    /// What is stored under each of `keys`, if all of it is there. A server answers for the
    /// contents of what it has.
    pub async fn whole(&self, keys: &[Blob], dir: &Path) -> Result<Vec<Option<Stored>>> {
        let records = self.records(keys, dir).await?;
        let all = records.iter().flatten().flat_map(Record::objects);
        let mut gone = self.gone(&all.cloned().collect()).await?;
        let packed = self.packed(&gone, dir).await?;
        gone.retain(|b| !packed.contains_key(b));
        let whole = |r: Result<Record, _>| {
            let r = r.ok().filter(|r| r.objects().all(|b| !gone.contains(b)));
            let stored = |r: Record| -> Result<_> {
                let contents: BTreeSet<_> = r.objects().cloned().collect();
                let in_pieces = packed.iter().filter(|(b, _)| contents.contains(b));
                Ok(Stored {
                    record: Blob::bytes(&sorted(&r)?),
                    in_pieces: in_pieces.map(|(b, p)| (b.clone(), p.clone())).collect(),
                    entry: r.action,
                    contents,
                })
            };
            r.map(stored).transpose()
        };
        records.into_iter().map(whole).collect()
    }
    /// Those of `gone` that are there in pieces.
    async fn packed(&self, gone: &BTreeSet<Blob>, dir: &Path) -> Result<Packed> {
        let large = gone.iter().filter(|b| self.may_split(b));
        let packed = large.map(async |b| {
            let Some((list, pieces)) = self.pieces_of(b, None, dir, None).await? else {
                return Ok(None);
            };
            let there = self.gone(&pieces.iter().cloned().collect()).await?;
            let there = there.is_empty();
            anyhow::Ok(there.then(|| (b.clone(), InPieces::new(list, &pieces))))
        });
        Ok(try_join_all(packed).await?.into_iter().flatten().collect())
    }
    /// Those of `files` that a server has only in pieces.
    pub async fn in_pieces(&self, files: &BTreeSet<Blob>, dir: &Path) -> Result<Packed> {
        let large = files.iter().filter(|b| self.may_split(b));
        let large: BTreeSet<_> = large.cloned().collect();
        if large.is_empty() {
            return Ok(Packed::new());
        }
        self.packed(&self.gone(&large).await?, dir).await
    }
    /// For each of `keys`, the first file stored under it, which is small.
    pub async fn texts(&self, keys: &[Blob], dir: &Path) -> Result<Vec<Result<Vec<u8>, Missing>>> {
        let records = self.records(keys, dir).await?;
        let first = |r: &Record| Some(r.files.first()?.contents.clone());
        let all = records.iter().flatten().filter_map(first).collect();
        let read = self.read(&all, dir, None).await?;
        let text = |r: Result<Record, _>| {
            let text = first(&r?).and_then(|b| read.get(&b));
            text.cloned().ok_or(Missing::Part)
        };
        Ok(records.into_iter().map(text).collect())
    }
    /// The names and digests of the files under `key`, if there are any. Their contents may be
    /// gone.
    pub async fn members(&self, key: &Blob, dir: &Path) -> Result<Vec<Member>> {
        let found = self.records(std::slice::from_ref(key), dir).await?.pop();
        Ok(found.and_then(Result::ok).map_or(vec![], |r| r.files))
    }
    /// The contents of each of `files`, unless they are gone or damaged.
    pub async fn contents(&self, files: &[Member], dir: &Path) -> Vec<Vec<u8>> {
        let all: BTreeSet<_> = files.iter().map(|f| f.contents.clone()).collect();
        let mut read = match self.read(&all, dir, None).await {
            Ok(read) => read,
            // One that is damaged spoils only itself.
            Err(_) => {
                let alone = all.iter().map(|b| BTreeSet::from([b.clone()]));
                let alone = alone.map(async |b| self.read(&b, dir, None).await);
                let read = join_all(alone).await.into_iter().flatten();
                read.flatten().collect()
            }
        };
        let files = files.iter();
        files.filter_map(|f| read.remove(&f.contents)).collect()
    }
    /// Like `restore`, for the first of `keys` under which something whole is stored. Tells which
    /// one that is.
    pub async fn restore_first(
        &self,
        keys: &[Blob],
        names: &[String],
        also: impl Fn(&str) -> bool,
        dir: &Path,
        early: Option<Asks<'_>>,
    ) -> Result<Option<(usize, Restored)>> {
        if let [key] = keys {
            let found = self.restore(key, names, also, dir, early).await;
            return Ok(found?.ok().map(|r| (0, r)));
        }
        let asked = keys.iter().map(std::slice::from_ref);
        let found = join_all(asked.map(|k| self.records(k, dir))).await;
        let mut failed = None;
        for (i, found) in found.into_iter().enumerate() {
            let put = async {
                let Some(Ok(r)) = found?.pop() else {
                    return Ok(None);
                };
                let (entry, record) = (r.action.clone(), Blob::bytes(&sorted(&r)?));
                let contents = r.objects().cloned().collect();
                let done = self.put(r, names, &also, dir, early).await;
                if let (Some(e), true) = (early, is_there(&done)) {
                    e.used(&entry, &record, contents);
                }
                done
            };
            match put.await {
                Ok(Some(files)) => return Ok(Some((i, files))),
                Ok(None) => (),
                Err(e) if e.is::<Slower>() => return Err(e),
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(None), Err)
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
        early: Option<Asks<'_>>,
    ) -> Result<Result<Restored, Missing>> {
        let put = async |r| self.put(r, names, &also, dir, early).await;
        self.first_whole(key, dir, early, put).await
    }
    /// None if some of it is gone.
    async fn put(
        &self,
        r: Record,
        names: &[String],
        also: impl Fn(&str) -> bool,
        dir: &Path,
        early: Option<Asks<'_>>,
    ) -> Result<Option<Restored>> {
        let other = tempfile::tempdir_in(dir)?;
        let at = |b: &Blob| other.path().join(name(b));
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
        let large = objects.keys().filter(|b| self.may_split(b));
        let lists = large.map(|b| entry(&in_pieces(b)?));
        let lists: Vec<_> = lists.collect::<Result<_>>()?;
        // It may give up before it has begun.
        let rest = early.and_then(|e| e.rest(self, &objects, &lists));
        let early = early.map(|e| e.with(rest.as_ref()));
        let packed = Mutex::new(Packed::new());
        let fetch = self.fetch_all(&objects, other.path(), early, &packed);
        let there = match (self, early) {
            (Self::Remote(r), Some(e)) => {
                let mine = || {
                    let mut all = objects.clone();
                    for (b, p) in &*packed.lock().unwrap() {
                        if all.remove(b).is_some_and(|to| !to.exists()) {
                            all.extend(
                                p.contents
                                    .iter()
                                    .map(|b| (b.clone(), other.path().join(piece(b)))),
                            );
                        }
                    }
                    e.missing(self, &all)
                };
                r.unless_slower(fetch, mine, || e.without()).await
            }
            _ => fetch.await,
        };
        let there = there.map(|there| there.then_some(()));
        if let (Some(e), true) = (early, is_there(&there)) {
            e.in_pieces(packed.into_inner().unwrap());
        }
        if !matches!(there, Ok(Some(()))) {
            // Something else may be put there next.
            for to in objects.values() {
                let _ = fs::remove_file(to);
            }
            return there.map(|_| None);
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
    /// Like `fetch_rest`. A large file can be there in pieces instead.
    async fn fetch_all(
        &self,
        objects: &BTreeMap<Blob, PathBuf>,
        dir: &Path,
        early: Option<Asks<'_>>,
        packed: &Mutex<Packed>,
    ) -> Result<bool> {
        let rest = match early {
            Some(e) => e.take(self, objects).await,
            None => Cow::Borrowed(objects),
        };
        let rest = rest.into_owned().into_iter();
        let (large, rest): (BTreeMap<_, _>, BTreeMap<_, _>) =
            rest.partition(|(b, _)| self.may_split(b));
        // The first that is gone ends the others.
        let there = |there: Result<bool>| match there {
            Ok(true) => Ok(()),
            Ok(false) => Err(None),
            Err(e) => Err(Some(e)),
        };
        let rest = async { there(self.fetch_now(&rest, early).await) };
        let large = large
            .iter()
            .map(|(b, to)| async move { there(self.fetch_large(b, to, dir, early, packed).await) });
        match try_join(rest, try_join_all(large)).await {
            Ok(_) => Ok(true),
            Err(None) => Ok(false),
            Err(Some(e)) => Err(e),
        }
    }
    /// Whether it can be there in pieces.
    fn may_split(&self, b: &Blob) -> bool {
        let spoiled = || SPOILED.lock().unwrap().contains(b);
        self.is_server() && b.size >= pieces::LARGE && !spoiled()
    }
    /// The list is asked for together with the file, so that nobody waits for the answer that
    /// one of them is not there. If the last build had it in pieces, those come first.
    async fn fetch_large(
        &self,
        b: &Blob,
        to: &Path,
        dir: &Path,
        early: Option<Asks<'_>>,
        packed: &Mutex<Packed>,
    ) -> Result<bool> {
        let entry = entry(&in_pieces(b)?)?;
        let join = async |list| match list {
            Some(list) => self.join(b, to, dir, list, early, packed).await,
            None => Ok(false),
        };
        if let Some(known) = early.and_then(|e| e.record(self, &entry)) {
            if join(self.pieces_of(b, Some(known), dir, early).await?).await? {
                return Ok(true);
            }
        }
        let whole = [(b.clone(), to.to_owned())].into();
        let (whole, list) = (
            self.fetch_now(&whole, early),
            self.pieces_of(b, None, dir, None),
        );
        let list = match select(pin!(whole), pin!(list)).await {
            Either::Left((Ok(false), list)) => list.await,
            Either::Left((whole, _)) => return whole,
            Either::Right((list, whole)) => match whole.await? {
                true => return Ok(true),
                false => list,
            },
        };
        join(list?).await
    }
    /// The entry of the list with its record, and the pieces in their order. `known`: this is the
    /// record. None if there is no list, or a damaged one.
    async fn pieces_of(
        &self,
        b: &Blob,
        known: Option<Blob>,
        dir: &Path,
        early: Option<Asks<'_>>,
    ) -> Result<Option<((Blob, Blob), Vec<Blob>)>> {
        let entry = entry(&in_pieces(b)?)?;
        let record = match known {
            Some(known) => Some(known),
            None => or_spoil(self.lookup(&entry).await, b)?.flatten(),
        };
        let Some(record) = record else {
            return Ok(None);
        };
        let found = [Some(record.clone())];
        let read = self.read_records(std::slice::from_ref(&entry), &found, dir, early);
        let read = or_spoil(read.await, b)?.and_then(|mut r| r.pop()?.ok());
        Ok(read.map(|r| {
            let pieces = r.files.into_iter().map(|f| f.contents).collect();
            ((entry, record), pieces)
        }))
    }
    /// Make the file at `to` from its pieces. False if that fails.
    async fn join(
        &self,
        b: &Blob,
        to: &Path,
        dir: &Path,
        (list, pieces): ((Blob, Blob), Vec<Blob>),
        early: Option<Asks<'_>>,
        packed: &Mutex<Packed>,
    ) -> Result<bool> {
        let at = |b: &Blob| dir.join(piece(b));
        let objects = pieces.iter().map(|p| (p.clone(), at(p))).collect();
        let new = InPieces::new(list, &pieces);
        packed.lock().unwrap().insert(b.clone(), new);
        let (files, made) = (pieces.iter().map(at).collect(), dir.join(name(b)));
        let whole = b.clone();
        let made = async {
            if !self.fetch_rest(&objects, early).await? {
                return Ok(false);
            }
            // Not at `to`: if nobody waits any more, something else may be put there.
            let join = move || pieces::join(files, &made, &whole).map(|()| made);
            fs::rename(tokio::task::spawn_blocking(join).await??, to)?;
            anyhow::Ok(true)
        };
        let made = or_spoil(made.await, b)?.unwrap_or(false);
        if !made {
            packed.lock().unwrap().remove(b);
        }
        Ok(made)
    }
    /// Store `items` under `key`. The entry is written last. `dir` is for small files. `took`:
    /// how long the command ran that made them.
    pub async fn publish(
        &self,
        key: &Blob,
        items: &[Item],
        streams: &Streams,
        took: Option<Duration>,
        dir: &Path,
    ) -> Result<Stored> {
        let mut packed = Packed::new();
        for i in items.iter().filter(|i| self.may_split(&i.contents)) {
            packed.extend(self.list(i, dir).await?.map(|p| (i.contents.clone(), p)));
        }
        let sent = items.iter().filter(|i| !packed.contains_key(&i.contents));
        let files = items.iter().map(Member::of).collect();
        let mut stored = self.send(key, files, sent, streams, took, dir).await?;
        stored.contents.extend(packed.keys().cloned());
        stored.in_pieces = packed;
        Ok(stored)
    }
    /// If the store has the pieces of this file, store the list of them.
    async fn list(&self, i: &Item, dir: &Path) -> Result<Option<InPieces>> {
        let Some(pieces) = i.pieces.as_ref().map(|p| &p.there) else {
            return Ok(None);
        };
        if !self
            .gone(&pieces.iter().cloned().collect())
            .await?
            .is_empty()
        {
            return Ok(None);
        }
        let members = (0..).zip(pieces);
        let members = members.map(|(n, b)| Member::stored(format!("{n}.zst"), b));
        let (key, none) = (in_pieces(&i.contents)?, Streams::default());
        let list = self.publish_with(&key, &[], members.collect(), &none, dir);
        let list = list.await?;
        Ok(Some(InPieces::new((list.entry, list.record), pieces)))
    }
    /// The same with `more` files, which were stored before.
    pub async fn publish_with(
        &self,
        key: &Blob,
        items: &[Item],
        more: Vec<Member>,
        streams: &Streams,
        dir: &Path,
    ) -> Result<Stored> {
        let files = items.iter().map(Member::of).chain(more).collect();
        self.send(key, files, items, streams, None, dir).await
    }
    /// All `files`, of which only `items` may have to be sent.
    async fn send(
        &self,
        key: &Blob,
        files: Vec<Member>,
        items: impl IntoIterator<Item = &Item>,
        streams: &Streams,
        took: Option<Duration>,
        dir: &Path,
    ) -> Result<Stored> {
        let entry = entry(key)?;
        let copies = tempfile::tempdir_in(dir)?;
        let (mut objects, mut pieces) = (BTreeMap::new(), BTreeMap::new());
        for i in items {
            objects.insert(i.contents.clone(), i.path.clone());
            pieces.extend(i.pieces.as_deref().map(|p| (&i.contents, p)));
        }
        let mut add = |bytes: &[u8]| -> Result<Blob> {
            let b = Blob::bytes(bytes);
            let f = copies.path().join(name(&b));
            fs::write(&f, bytes)?;
            objects.insert(b.clone(), f);
            Ok(b)
        };
        let record = Record {
            action: entry.clone(),
            stdout: add(&streams.0)?,
            stderr: add(&streams.1)?,
            files,
        };
        let manifest = add(&sorted(&record)?)?;
        let stored = Stored {
            entry: entry.clone(),
            record: manifest.clone(),
            contents: objects.keys().cloned().collect(),
            in_pieces: Packed::new(),
        };
        match self {
            Self::Directory(d) => when_idle(|| keep(d, &entry, &manifest, &objects, &pieces)),
            Self::Remote(r) => {
                r.publish_files(&entry, &manifest, objects, took, copies.path())
                    .await
            }
        }?;
        Ok(stored)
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
/// a crash is made again, and so is an object that something wrote into while it was packed.
/// Making its digest here too would take a quarter more time.
fn keep(
    d: &Path,
    entry: &Blob,
    manifest: &Blob,
    objects: &BTreeMap<Blob, PathBuf>,
    pieces: &BTreeMap<&Blob, &Pieces>,
) -> Result<()> {
    for (b, f) in objects {
        if holds(d, b) {
            continue;
        }
        let packed = is_packed(f)?;
        let to = place(d, b, packed);
        // One that Kiri packed only needs its name. Nobody will write to it.
        let own = f.canonicalize().ok().filter(|p| packed && made(d, p));
        if own.is_some_and(|p| fs::hard_link(p, &to).is_ok()) {
            continue;
        }
        fits(d, b.size, 0)?;
        let mut made = tempfile::NamedTempFile::new_in(d.join("objects"))?;
        if packed {
            io::copy(&mut File::open(f)?, &mut made)?;
        } else if let Some(pieces) = pieces.get(b) {
            pieces.join(made.as_file_mut())?;
        } else {
            zstd::stream::copy_encode(File::open(f)?, &mut made, 1)?;
        }
        made.persist(to)?;
    }
    let mut made = tempfile::NamedTempFile::new_in(d.join("entries"))?;
    made.write_all(&sorted(manifest)?)?;
    made.persist(d.join("entries").join(name(entry)))?;
    Ok(())
}
pub fn entry(key: &Blob) -> Result<Blob> {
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
/// The stores in which this process has read something damaged. There is usually more.
static DAMAGED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
/// What is there is good, as long as nothing damaged was read: whoever reads it finds out. To
/// read it here would take longer than to store all that is new.
fn holds(store: &Path, b: &Blob) -> bool {
    let damaged = DAMAGED.lock().unwrap().contains(store);
    match damaged {
        false => object(store, b).exists(),
        true => open(store, b).is_ok_and(|f| is(f, b)),
    }
}
fn is(f: impl io::Read, b: &Blob) -> bool {
    Blob::read(f).is_ok_and(|x| x == *b)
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
    use crate::worker::{digest::STEP, space::Space, stage::Stage};
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    use std::{
        net::{TcpListener, TcpStream},
        thread::sleep,
        time::Instant,
    };

    fn open(stores: &Stores) -> bool {
        let tiers = stores.tiers();
        let tier = tiers.first().expect("skipped");
        stores.block_on(tier.open()).is_ok()
    }
    #[test]
    fn a_store_that_answers_again_is_used_again() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("place");
        // No folder can be made below a file.
        fs::write(&place, "").unwrap();
        let stores = Stores::at(&format!("file://{}/store", place.display()));
        let tier = Arc::clone(stores.tiers()[0]);
        let e = stores.block_on(tier.open()).err().unwrap();
        stores.failed(&tier, None, &e);
        sleep(PAUSE * 2);
        assert!(stores.tiers().is_empty());
        fs::remove_file(place).unwrap();
        // Then a single answer that took too long.
        for _ in 0..2 {
            let start = Instant::now();
            while stores.tiers().is_empty() {
                assert!(start.elapsed() < PAUSE * 5);
                sleep(PAUSE / 50);
            }
            let db = stores.block_on(tier.open()).unwrap();
            stores.failed(&tier, Some(&db), &e);
        }
    }
    #[test]
    fn who_gives_up_late_does_not_lose_the_next_connection() {
        let dir = tempfile::tempdir().unwrap();
        let stores = Stores::at(&format!("file://{}/store", dir.path().display()));
        let tier = Arc::clone(stores.tiers()[0]);
        let gives_up = |late: Duration| {
            let done: Result<()> = stores.with(&tier, async |_| {
                tokio::time::sleep(late).await;
                Err(anyhow!(Unreachable))
            });
            assert!(done.is_err());
        };
        std::thread::scope(|s| {
            let late = s.spawn(|| gives_up(PAUSE / 2));
            gives_up(PAUSE / 20);
            assert!(!late.is_finished());
            while stores.tiers().is_empty() {
                sleep(PAUSE / 50);
            }
            assert!(!late.is_finished());
        });
        assert!(!stores.tiers().is_empty());
        // The one that is used now counts.
        gives_up(Duration::ZERO);
        assert!(stores.tiers().is_empty());
    }
    /// Many entries are asked for at once, and each has its own answer.
    #[tokio::test]
    async fn what_is_gone_spoils_only_its_own_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (dir, objects) = (dir.path(), dir.path().join("store/objects"));
        let store = Store::new(&format!("file://{}/store", dir.display()), "").await?;
        let key = |n: &str| Blob::bytes(n.as_bytes());
        let keys = ["whole", "list", "file", "none"].map(key);
        for (key, text) in keys.iter().zip(["a", "b", "c"]) {
            let before: BTreeSet<_> = fs::read_dir(&objects)?
                .flatten()
                .map(|e| e.path())
                .collect();
            let path = dir.join(text);
            fs::write(&path, text)?;
            let item = Item {
                name: "file".into(),
                mode: 0o644,
                contents: Blob::bytes(text.as_bytes()),
                path,
                pieces: None,
            };
            store
                .publish(key, &[item], &Streams::default(), None, dir)
                .await?;
            let file = object(&objects.join(".."), &Blob::bytes(text.as_bytes()));
            for e in fs::read_dir(&objects)?.flatten().map(|e| e.path()) {
                let is_file = e.file_name() == file.file_name();
                if !before.contains(&e) && (is_file && text == "c" || !is_file && text == "b") {
                    fs::remove_file(e)?;
                }
            }
        }
        let whole = store.whole(&keys, dir).await?;
        let whole: Vec<_> = whole.iter().map(Option::is_some).collect();
        assert_eq!(whole, [true, false, false, false]);
        let texts = store.texts(&keys, dir).await?;
        let texts: Vec<_> = texts.into_iter().map(Result::ok).collect();
        assert_eq!(texts, [Some(b"a".to_vec()), None, None, None]);
        Ok(())
    }
    /// Several packed streams one after the other are one. Anything else than the file that the
    /// pieces were is packed again.
    #[tokio::test]
    async fn a_folder_gets_the_pieces_of_a_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dir = dir.path();
        let store = Store::new(&format!("file://{}/store", dir.display()), "").await?;
        let file = dir.join("program");
        let (mut there, mut here) = (vec![], vec![]);
        for n in ["one", "two", "three"] {
            // Not as Kiri packs, so that they can be told from that.
            let packed = zstd::encode_all(n.as_bytes(), 19)?;
            there.push(Blob::bytes(&packed));
            here.push(dir.join(n));
            fs::write(dir.join(n), packed)?;
        }
        fs::write(&file, "onetwothree")?;
        let pieces = Arc::new(Pieces::new(there, &here, &file)?);
        let parts: Vec<_> = here.iter().map(fs::read).collect::<io::Result<_>>()?;
        here.iter().try_for_each(fs::remove_file)?;
        for changed in [false, true] {
            if changed {
                sleep(STEP);
                fs::write(&file, "another one")?;
            }
            let text = fs::read(&file)?;
            let mut stage = Stage::new(&Space::new(dir)?)?;
            stage.hold("program", &file)?;
            stage.pieces.insert("program".into(), pieces.clone());
            let (weight, open) = (stage.weight(), parts.concat().len() + text.len());
            assert_eq!((weight.files, weight.bytes), (4, open as u64));
            let items = stage.items(&["program".into()])?;
            let (contents, key) = (&items[0].contents, Blob::bytes(&text));
            assert_eq!(*contents, key);
            store
                .publish(&key, &items, &Streams::default(), None, dir)
                .await?;
            let kept = fs::read(object(&dir.join("store"), contents))?;
            assert_eq!(kept == parts.concat(), !changed);
            let to = dir.join("back");
            assert!(store.fetch_early(&[(key, to.clone())].into()).await?);
            assert_eq!(fs::read(&to)?, text);
        }
        Ok(())
    }
    /// It takes connections and never answers.
    #[test]
    fn nobody_waits_twice_for_a_store_that_hangs() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let stores = Stores::at(&format!("grpc://{}", server.local_addr().unwrap()));
        assert!(open(&stores));
        let _first = server.accept().unwrap();
        let db = stores.block_on(stores.tiers()[0].open()).unwrap();
        stores.failed(stores.tiers()[0], Some(&db), &anyhow!(Unreachable));
        let start = Instant::now();
        while start.elapsed() < LOOKUP / 2 {
            assert!(stores.tiers().is_empty());
            sleep(PAUSE / 50);
        }
        // One attempt is still waiting for its answer.
        server.set_nonblocking(true).unwrap();
        let _second = server.accept().unwrap();
        assert!(server.accept().is_err());
    }
    /// They are at the same address.
    #[test]
    fn a_silent_store_has_no_workers_unless_they_answered() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("grpc://{}", server.local_addr().unwrap());
        let shared = Tier::new("shared", url.clone(), "", None);
        let workers = Tier::new("workers", url, "", None);
        let stores = Stores::new(vec![shared], Some(workers)).unwrap();
        assert!(stores.workers().is_some());
        let db = stores.block_on(stores.tiers()[0].open()).unwrap();
        stores.failed(stores.tiers()[0], Some(&db), &anyhow!(Unreachable));
        assert!(stores.workers().is_none());
        let workers = stores.workers.as_ref().unwrap();
        stores.block_on(workers.open()).unwrap();
        assert!(stores.workers().is_some());
    }
    /// Every compile asks for it, 32 at a time.
    #[test]
    fn a_build_waits_once_for_a_store_that_cannot_be_reached() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        // With its queue full, the system leaves further connections without an answer.
        assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 0) }, 0);
        let brief = Duration::from_millis(300);
        let queue = || TcpStream::connect_timeout(&address, brief).ok();
        let _queue: Vec<_> = std::iter::from_fn(queue).collect();
        let stores = Stores::at(&format!("grpc://{address}"));
        let start = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..32 {
                s.spawn(|| {
                    for _ in 0..10 {
                        let tiers = stores.tiers();
                        assert!(tiers.iter().all(|t| stores.block_on(t.open()).is_err()));
                    }
                });
            }
        });
        let waited = start.elapsed();
        assert!(waited >= LOOKUP, "it could be reached");
        assert!(waited < LOOKUP + LOOKUP / 2, "{waited:?}");
    }
    #[test]
    fn only_what_is_wrong_with_a_file_spoils_it() {
        let is_spoiled = |name: &str, e: anyhow::Error| {
            let b = Blob::bytes(name.as_bytes());
            let none = or_spoil::<()>(Err(e), &b).is_ok_and(|made| made.is_none());
            assert_eq!(none, SPOILED.lock().unwrap().contains(&b), "{name}");
            none
        };
        let cut = io::Error::from(io::ErrorKind::ConnectionReset);
        assert!(!is_spoiled(
            "cut",
            tonic::Status::from_error(cut.into()).into()
        ));
        assert!(!is_spoiled("silent", anyhow!("").context(Unreachable)));
        assert!(is_spoiled("refused", tonic::Status::data_loss("").into()));
        assert!(is_spoiled("damaged", anyhow!("corrupt stream")));
    }
    #[test]
    fn damaged_objects_are_deleted_when_read_and_all_made_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path().join("store");
        let stores = Stores::at(&format!("file://{}", store.display()));
        let good = [b"good".to_vec(), zstd::encode_all(&b"packed"[..], 1)?];
        let names = ["0", "1"].map(String::from);
        let item = |(n, good): (&String, &Vec<u8>)| -> Result<Item> {
            fs::write(dir.path().join(n), good)?;
            Ok(Item {
                name: n.clone(),
                mode: 0o600,
                contents: Blob::bytes(good),
                path: dir.path().join(n),
                pieces: None,
            })
        };
        let items: Vec<_> = names.iter().zip(&good).map(item).collect::<Result<_>>()?;
        let (key, none) = (Blob::bytes(b"key"), Streams::default());
        let send = async |db: &Store| {
            db.publish(&key, &items, &none, None, dir.path()).await?;
            Ok(())
        };
        let send = || stores.everywhere(send, |_, e| panic!("{e:#}"));
        let get = || -> Result<Vec<Vec<u8>>> {
            let to = tempfile::tempdir()?;
            let _ = stores.block_on(async {
                let db = stores.tiers()[0].open().await?;
                db.restore(&key, &names, |_| true, to.path(), None).await
            })?;
            let read = |n| Ok(fs::read(to.path().join(n))?);
            names.iter().map(read).collect()
        };
        let there = || items.iter().map(|i| object(&store, &i.contents));
        send()?;
        // Until something is read, what is there is not looked at.
        there().try_for_each(|p| fs::write(p, "damaged"))?;
        send()?;
        assert!(get().is_err());
        assert_eq!(there().filter(|p| p.exists()).count(), 1);
        send()?;
        assert_eq!(get()?, good);
        // As a crash can leave them.
        there().try_for_each(|p| fs::write(p, ""))?;
        assert!(get().is_err());
        send()?;
        assert_eq!(get()?, good);
        Ok(())
    }
    /// Compiler state can be gigabytes, and Kiri packs it on the disk of the store.
    #[test]
    fn what_kiri_packed_is_not_copied() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path().join("store");
        let stores = Stores::at(&format!("file://{}", store.display()));
        let packed = zstd::encode_all(&b"state"[..], 1)?;
        let space = Space::new(&store)?;
        for (place, copied) in [(space.dir(), false), (dir.path(), true)] {
            let mut made = tempfile::NamedTempFile::new_in(place)?;
            made.write_all(&packed)?;
            let item = Item {
                name: "0".into(),
                mode: 0o600,
                contents: Blob::bytes(&packed),
                path: made.path().into(),
                pieces: None,
            };
            let (key, none) = (Blob::bytes(&[copied.into()]), Streams::default());
            let items = [item];
            let send = async |db: &Store| {
                db.publish(&key, &items, &none, None, dir.path()).await?;
                Ok(())
            };
            stores.everywhere(send, |_, e| panic!("{e:#}"))?;
            let kept = object(&store, &Blob::bytes(&packed));
            let same = fs::metadata(&kept)?.ino() == made.as_file().metadata()?.ino();
            assert_eq!(same, !copied);
            drop(made);
            assert_eq!(fs::read(&kept)?, packed);
            fs::remove_file(kept)?;
        }
        Ok(())
    }
}
