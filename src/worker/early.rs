//! The hint: what the last build of this request used, fetched before its commands ask for it.
//!
//! It answers nothing. Each command makes its own key as always, and a hint only saves the way to
//! the store for what that key leads to. Without one, or with one that is old or wrong, a command
//! asks the store itself.
use super::{
    digest::{each, Digests},
    services::Services,
    space::{Space, Taken},
    stage::Item,
    store::{InPieces, Store, Stored, Tier},
};
use crate::{
    remote::{Unreachable, MAX_BATCH, MOST, SMALL},
    Blob,
};
use anyhow::{ensure, Result};
use futures_util::future::{select, try_join, Either};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    ops::{ControlFlow, Deref},
    path::{Path, PathBuf},
    pin::pin,
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout},
};

/// How many transfers a server gets at once, while the line has room for them.
const AT_ONCE: usize = 24;
/// It has none if a transfer takes longer. And a command that waits so long for something small
/// asks for it itself.
const SOON: Duration = Duration::from_secs(1);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hint {
    /// What was fetched or stored, in this order.
    results: Vec<Led>,
    /// The project's files that they were made of, with the beginning of their digests.
    files: Vec<(String, String)>,
    /// How many milliseconds each command took when it ran, whatever its files were then.
    took: Vec<(Blob, u64)>,
}
/// What is stored under one key, or under a selector.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Led {
    entry: Blob,
    record: Blob,
    /// The record too.
    contents: BTreeSet<Blob>,
    /// How many commands use it.
    times: usize,
    /// Which of the files it was made of, and which of the results.
    files: Vec<usize>,
    results: Vec<usize>,
}
impl Hint {
    /// Two builds of the same source ask in another order.
    fn same(&self, other: &Self) -> bool {
        let all = |h: &Self| {
            let led = h.results.iter();
            BTreeMap::from_iter(led.map(|r| (r.entry.clone(), r.record.clone())))
        };
        all(self) == all(other)
    }
    /// This hint for a server that has `files` in pieces. The list of the pieces is a result too,
    /// made of the one that has the file.
    fn in_pieces(&self, files: &BTreeMap<Blob, InPieces>) -> Self {
        let (mut new, mut lists) = (self.clone(), vec![]);
        for (n, r) in new.results.iter_mut().enumerate() {
            for (_, p) in files.iter().filter(|(b, _)| r.contents.remove(b)) {
                lists.push(Led {
                    entry: p.list.0.clone(),
                    record: p.list.1.clone(),
                    contents: p.contents.iter().cloned().collect(),
                    times: r.times,
                    files: vec![],
                    results: vec![n],
                });
            }
        }
        new.results.extend(lists);
        new
    }
    /// For each result, whether this build can ask for it. Not if a file that it was made of has
    /// changed, and then for nothing that was made of it either. Only what is the same is worth
    /// the line: another build may need that now.
    fn wanted(&self, digests: &Digests) -> Result<Vec<bool>> {
        let same = each(0..self.files.len(), |n| {
            let (file, then) = &self.files[n];
            // What is not there yet a build script makes.
            Ok(digests
                .of(Path::new(file))
                .map_or(true, |b| begin_of(&b) == then))
        })?;
        let same = |r: &Led| r.files.iter().all(|n| same.get(n) != Some(&false));
        let mut wanted: Vec<_> = self.results.iter().map(same).collect();
        // One can be stored later than what was made of it.
        loop {
            let before = wanted.clone();
            for (n, r) in self.results.iter().enumerate() {
                wanted[n] &= r.results.iter().all(|n| wanted.get(*n) != Some(&false));
            }
            if wanted == before {
                return Ok(wanted);
            }
        }
    }
}
/// Enough to see a change by. A mistake costs one transfer or one question.
fn begin_of(b: &Blob) -> &str {
    &b.hash[..16]
}
/// What a result was made of, as far as a hint has a use for it.
#[derive(Default)]
pub struct MadeOf {
    pub files: BTreeMap<PathBuf, Blob>,
    /// Contents of what other commands made.
    pub made: BTreeSet<Blob>,
    /// The folder of the build script, and whether this is what the script made there.
    pub script: Option<(PathBuf, bool)>,
}
/// The request that `kiri` was given. What is another one here only has a hint of its own: two
/// that take turns with the same would each fetch what the other needs.
pub fn request(args: &[impl Serialize], folder: &Path) -> Result<Blob> {
    let counts = |name: &str| {
        let builds = ["CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_"];
        let flags = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTUP_TOOLCHAIN"];
        builds.iter().any(|p| name.starts_with(p)) || flags.contains(&name)
    };
    let set = env::vars_os().filter(|(k, _)| k.to_str().is_some_and(counts));
    let mut set = Vec::from_iter(set);
    set.sort();
    let machine = (env::consts::OS, env::consts::ARCH);
    Blob::of(&("kiri/hint/3", machine, args, folder, set))
}

/// Fetch what the last build of `request` used, beside this one.
pub fn begin(services: &'static Services, request: &Blob) {
    let new = Early::new(request.clone(), services);
    // Cargo can ask twice.
    if new.is_ok_and(|new| services.early.set(new).is_ok()) {
        thread::spawn(move || services.early.get().map(|e| e.fetch(services)));
    }
}
/// The hint, for one command.
#[derive(Clone, Copy)]
pub struct Asks<'a> {
    early: &'a Early,
    command: Option<&'a Blob>,
    may_skip: bool,
    /// Of the result that it fetches.
    rest: Option<&'a Rest<'a>>,
}
impl<'a> Asks<'a> {
    /// What this command will ask for, with the pieces that the last build found in `lists`. Nobody
    /// waits for any of it if the command gives up, also before it asks for the first.
    pub fn rest(
        &self,
        db: &Store,
        objects: &BTreeMap<Blob, PathBuf>,
        lists: &[Blob],
    ) -> Option<Rest<'a>> {
        let found = self.early.found(db)?;
        let lists = found
            .hint
            .results
            .iter()
            .filter(|r| lists.contains(&r.entry));
        let pieces = lists.flat_map(|r| &r.contents);
        let all = objects.keys().chain(pieces).cloned().collect();
        Some(Rest(found, Mutex::new(all)))
    }
    /// The same command, which now fetches that.
    pub fn with<'b>(&self, rest: Option<&'b Rest<'b>>) -> Asks<'b>
    where
        'a: 'b,
    {
        Asks { rest, ..*self }
    }
    /// Put those of `objects` in place that are here or just come, and return the others.
    pub async fn take<'b>(
        &self,
        db: &Store,
        objects: &'b BTreeMap<Blob, PathBuf>,
    ) -> Cow<'b, BTreeMap<Blob, PathBuf>> {
        let Some(found) = self.found(db) else {
            return Cow::Borrowed(objects);
        };
        let mut others = BTreeMap::new();
        let mine = Rest(found, Mutex::new(objects.keys().cloned().collect()));
        if let Some(rest) = self.rest {
            rest.1.lock().unwrap().retain(|b| !objects.contains_key(b));
        }
        for (b, to) in objects {
            mine.1.lock().unwrap().remove(b);
            if !self.early.put(found, b, to).await {
                others.insert(b.clone(), to.clone());
            }
        }
        Cow::Owned(others)
    }
    /// How long the command takes if it runs here. The hint can come after it began to ask, and
    /// without one the store says it with the result.
    pub fn without(&self) -> Option<Duration> {
        let command = self.command.filter(|_| self.may_skip)?;
        let hinted = self.found.get().and_then(|f| f.took.get(command).copied());
        let stored = || self.used.lock().unwrap().before.get(command).copied();
        hinted.or_else(stored).map(Duration::from_millis)
    }
    /// The store says so. What it took on this machine, or what the hint says, counts more.
    pub fn took_before(&self, time: Duration) {
        if let Some(command) = self.command {
            let mut used = self.used.lock().unwrap();
            let took = used.before.entry(command.clone());
            took.or_insert(time.as_millis() as u64);
        }
    }
}
impl Deref for Asks<'_> {
    type Target = Early;
    fn deref(&self) -> &Early {
        self.early
    }
}
/// What this build uses, and what is here of that already.
pub struct Early {
    key: Blob,
    dir: PathBuf,
    used: Mutex<Used>,
    found: OnceLock<Found>,
    news: watch::Sender<News>,
    /// A transfer took longer than `SOON`.
    slow: watch::Sender<bool>,
    /// How many commands fetch something themselves now.
    waiting: watch::Sender<usize>,
}
pub struct Waits<'a>(&'a Early);
impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.0.waiting.send_modify(|n| *n -= 1);
    }
}
/// What the commands have found out about the hint.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum News {
    None,
    /// Some command had no result. Nobody knows then what else has changed.
    Missed,
    /// To compile was quicker than to wait for the line.
    Skipped,
}
#[derive(Default)]
struct Used {
    /// By their entries.
    results: BTreeMap<Blob, Led>,
    order: Vec<Blob>,
    made_of: BTreeMap<Blob, MadeOf>,
    /// What a server has in pieces.
    in_pieces: BTreeMap<Blob, InPieces>,
    /// None: it did not run.
    took: BTreeMap<Blob, Option<u64>>,
    /// What the store says about those.
    before: BTreeMap<Blob, u64>,
}
struct Found {
    server: bool,
    hint: Hint,
    records: BTreeMap<Blob, Blob>,
    took: BTreeMap<Blob, u64>,
    units: Vec<Unit>,
    /// The unit that has it.
    of: BTreeMap<Blob, usize>,
    /// How often somebody will still ask for it.
    left: Mutex<BTreeMap<Blob, usize>>,
    came: Mutex<BTreeSet<Blob>>,
    /// What a command came to. Not what it would have needed if it had not given up.
    used: Mutex<BTreeSet<Blob>>,
    _room: Taken,
}
/// Contents that come together.
struct Unit {
    contents: Vec<Blob>,
    size: u64,
    step: watch::Sender<Step>,
}
#[derive(Clone, Copy, PartialEq)]
enum Step {
    Waits,
    Comes,
    Here,
    /// Whoever needs it asks for it.
    Not,
}
impl Early {
    fn new(key: Blob, services: &Services) -> Result<Self> {
        let dir = services.space.dir().join("early");
        fs::create_dir(&dir)?;
        Ok(Self {
            key,
            dir,
            used: Mutex::default(),
            found: OnceLock::new(),
            news: watch::Sender::new(News::None),
            slow: watch::Sender::new(false),
            waiting: watch::Sender::new(0),
        })
    }
    /// Fetch what the nearest store that has a hint names in it.
    fn fetch(&'static self, services: &'static Services) {
        for tier in services.stores.tiers() {
            match self.fetch_from(services, tier) {
                Ok(true) => return,
                Err(e) if e.is::<Unreachable>() => {
                    services.problem(tier, &e);
                    // No command may ask this store now, and find it out.
                    let reason = format!("{e:#}");
                    let event =
                        json!({"phase":"library_store_error","tier":tier.name,"reason":reason});
                    services.events.note_session(event);
                }
                _ => (),
            }
        }
    }
    fn fetch_from(&'static self, services: &'static Services, tier: &Arc<Tier>) -> Result<bool> {
        let stores = &services.stores;
        let (db, text) = stores.with(tier, async |db| {
            let text = db.texts(std::slice::from_ref(&self.key), &self.dir);
            let text = db.answer(text, || None).await?.pop();
            Ok((db, text))
        })?;
        let Some(Ok(text)) = text else {
            return Ok(false);
        };
        let hint: Hint = serde_json::from_slice(&zstd::decode_all(&*text)?)?;
        let found = Found::new(tier.is_server(), hint, &services.digests, &services.space)?;
        ensure!(self.found.set(found).is_ok(), "two hints");
        let found = self.found.get().expect("just set");
        let done = match found.server {
            true => stores.block_on(async {
                // A server that is full drops what nobody asks for, and nobody will ask for these.
                let entries: Vec<_> = found.records.keys().cloned().collect();
                let asked = async {
                    db.ask_for(&entries).await;
                    Ok(())
                };
                let fetched = self.fetch_units(&db, found);
                db.unless_silent(async { try_join(fetched, asked).await.map(|((), ())| ()) })
                    .await
                    .inspect_err(|e| stores.failed(tier, Some(&db), e))
            }),
            false => each(0..found.units.len(), |n| {
                stores.block_on(async {
                    let _ = self.get(&db, found, n).await;
                    Ok(())
                })
            })
            .map(drop),
        };
        // Nobody waits for the rest.
        for u in &found.units {
            u.step.send_if_modified(|s| {
                let open = [Step::Waits, Step::Comes].contains(s);
                if open {
                    *s = Step::Not;
                }
                open
            });
        }
        done.map(|()| true)
    }
    /// The next transfer begins when the line has room for it, and while no command waits for
    /// one of its own: the line is then better used for that. On a slow one what nobody needs
    /// would take longer than the way to the store that this saves, so no more begin when that
    /// is likely. Those that have begun go on: somebody may wait for them. When a command has
    /// given up waiting, only those go on that somebody waits for now.
    async fn fetch_units(&'static self, db: &Arc<Store>, found: &'static Found) -> Result<()> {
        let (mut going, mut most) = (JoinSet::new(), 2);
        let mut next = 0..found.units.len();
        loop {
            tokio::select! {
                biased;
                Some(done) = going.join_next() => match done? {
                    (ControlFlow::Break(()), _) => return Ok(()),
                    (_, true) => most = AT_ONCE.min(most + 1),
                    (_, false) => most = 1.max(most / 2),
                },
                () = self.useless(News::Missed), if !next.is_empty() => next = 0..0,
                () = self.nobody_waits(), if !next.is_empty() && going.len() < most => {
                    let n = next.next().expect("not empty");
                    let db = Arc::clone(db);
                    going.spawn(async move {
                        let parts = found.units[n].size.div_ceil(MAX_BATCH).max(1);
                        let late = pin!(sleep(SOON * parts as u32));
                        match select(pin!(self.get(&db, found, n)), late).await {
                            Either::Left((there, _)) => (there, true),
                            Either::Right((_, there)) => {
                                self.slow.send_replace(true);
                                (there.await, false)
                            }
                        }
                    });
                }
                else => return Ok(()),
            }
        }
    }
    /// Until no command fetches something itself.
    async fn nobody_waits(&self) {
        let _ = self.waiting.subscribe().wait_for(|n| *n == 0).await;
    }
    /// A command fetches something itself until this is dropped.
    pub fn waits(&self) -> Waits<'_> {
        self.waiting.send_modify(|n| *n += 1);
        Waits(self)
    }
    /// Until the line is slow and there is such news. On a quick one each command that finds
    /// nothing here would lose more on its way to the store.
    async fn useless(&self, enough: News) {
        let (mut slow, mut news) = (self.slow.subscribe(), self.news.subscribe());
        let _ = slow.wait_for(|slow| *slow).await;
        let _ = news.wait_for(|n| *n >= enough).await;
    }
    /// Break: the store has an error.
    async fn get(&self, db: &Store, found: &Found, n: usize) -> ControlFlow<()> {
        let unit = &found.units[n];
        unit.step.send_replace(Step::Comes);
        let wanted: BTreeMap<_, _> = {
            let left = found.left.lock().unwrap();
            let wanted = unit.contents.iter().filter(|b| left[b] > 0);
            wanted.map(|b| (b.clone(), self.at(b))).collect()
        };
        // Somebody waited for it in vain, or all who would have used it have asked and one has
        // given up.
        let over = async {
            let mut news = self.news.subscribe();
            let nobody = || {
                let left = found.left.lock().unwrap();
                *unit.step.borrow() == Step::Not || unit.contents.iter().all(|b| left[b] == 0)
            };
            while !nobody() && news.changed().await.is_ok() {}
        };
        let useless = async {
            select(pin!(self.useless(News::Skipped)), pin!(over)).await;
            // Who waits now still gets it.
            unit.step.closed().await;
        };
        let there = match select(pin!(db.fetch_early(&wanted)), pin!(useless)).await {
            Either::Left((there, _)) => there,
            Either::Right(_) => Ok(false),
        };
        let here = matches!(there, Ok(true));
        if here {
            found.came.lock().unwrap().extend(wanted.into_keys());
        }
        unit.step
            .send_replace(if here { Step::Here } else { Step::Not });
        match there {
            Ok(_) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }
    fn at(&self, b: &Blob) -> PathBuf {
        self.dir.join(format!("{}-{}", b.hash, b.size))
    }
    fn found(&self, db: &Store) -> Option<&Found> {
        self.found.get().filter(|f| f.server == db.is_server())
    }
    /// The record that the last build found with `entry`. A folder is asked quicker.
    pub fn record(&self, db: &Store, entry: &Blob) -> Option<Blob> {
        let found = self.found(db).filter(|f| f.server)?;
        found.records.get(entry).cloned()
    }
    async fn put(&self, found: &Found, b: &Blob, to: &Path) -> bool {
        let Some(unit) = found.of.get(b).map(|n| &found.units[*n]) else {
            return false;
        };
        let last = found.asked(b);
        found.used.lock().unwrap().insert(b.clone());
        let mut step = unit.step.subscribe();
        if *step.borrow() == Step::Comes {
            let come = step.wait_for(|s| *s != Step::Comes);
            // Something large is on its way, and would only begin again.
            if unit.size > MAX_BATCH {
                let _ = come.await;
            } else {
                if timeout(SOON, come).await.is_err() {
                    // Everyone asks for their own part. To wait for it once is enough: the server
                    // may never send it.
                    unit.step.send_if_modified(|s| {
                        let comes = *s == Step::Comes;
                        if comes {
                            *s = Step::Not;
                        }
                        comes
                    });
                    self.news.send_modify(|_| ());
                }
            }
        }
        if *step.borrow() != Step::Here {
            return false;
        }
        let from = self.at(b);
        let moved = last && fs::rename(&from, to).is_ok();
        let put = || -> std::io::Result<()> {
            if !moved {
                fs::copy(&from, to)?;
            }
            // Cargo compares when things were made.
            let new = fs::File::options().append(true).open(to)?;
            new.set_modified(SystemTime::now())
        };
        let put = put().is_ok();
        if !put {
            let _ = fs::remove_file(to);
        }
        put
    }
    /// Those of `objects` that are not here.
    pub fn missing(&self, db: &Store, objects: &BTreeMap<Blob, PathBuf>) -> BTreeMap<Blob, u64> {
        let found = self.found(db);
        let here = |b| {
            let unit = found.and_then(|f| Some(&f.units[*f.of.get(b)?]));
            unit.is_some_and(|u| *u.step.borrow() == Step::Here)
        };
        let missing = objects.iter().filter(|(b, to)| !to.exists() && !here(b));
        missing.map(|(b, _)| (b.clone(), b.size)).collect()
    }
    pub fn asks<'a>(&'a self, command: Option<&'a Blob>, may_skip: bool) -> Asks<'a> {
        if let Some(command) = command {
            let mut used = self.used.lock().unwrap();
            used.took.entry(command.clone()).or_default();
        }
        Asks {
            early: self,
            command,
            may_skip,
            rest: None,
        }
    }
    /// How long it ran, without the time before its turn.
    pub fn took(&self, command: &Blob, ms: u64) {
        let mut used = self.used.lock().unwrap();
        used.took.insert(command.clone(), Some(ms));
    }
    /// To wait for an answer or for contents was not worth the time.
    pub fn skip(&self) {
        self.news.send_replace(News::Skipped);
    }
    pub fn miss(&self) {
        self.news.send_if_modified(|n| {
            let new = *n == News::None;
            if new {
                *n = News::Missed;
            }
            new
        });
    }
    /// The next build will ask for this too: `entry` led to `record`, and that to `contents`.
    pub fn used(&self, entry: &Blob, record: &Blob, contents: BTreeSet<Blob>) {
        self.note(entry, record, contents, |before| before + 1);
    }
    fn note(
        &self,
        entry: &Blob,
        record: &Blob,
        mut contents: BTreeSet<Blob>,
        times: impl Fn(usize) -> usize,
    ) {
        contents.insert(record.clone());
        let mut used = self.used.lock().unwrap();
        let before = used.results.get(entry).map(|r| r.times);
        if before.is_none() {
            used.order.push(entry.clone());
        }
        let new = Led {
            entry: entry.clone(),
            record: record.clone(),
            contents,
            times: times(before.unwrap_or_default()),
            files: vec![],
            results: vec![],
        };
        used.results.insert(entry.clone(), new);
    }
    /// What the result under `entry` was made of.
    pub fn made_of(&self, entry: Blob, of: MadeOf) {
        self.used.lock().unwrap().made_of.insert(entry, of);
    }
    pub fn in_pieces(&self, files: BTreeMap<Blob, InPieces>) {
        self.used.lock().unwrap().in_pieces.extend(files);
    }
    pub fn stored(&self, new: Stored) {
        // Perhaps a copy of what a command has just used.
        self.note(&new.entry, &new.record, new.contents, |before| {
            before.max(1)
        });
        self.in_pieces(new.in_pieces);
    }
    /// For the event of the session: how many bytes were fetched before anybody asked, and how
    /// many of them nobody asked for.
    pub fn count(&self) -> (u64, u64) {
        let Some(found) = self.found.get() else {
            return (0, 0);
        };
        let (came, used) = (found.came.lock().unwrap(), found.used.lock().unwrap());
        let size = |b: &Blob| b.size;
        let unused = came.difference(&used).map(size).sum();
        (came.iter().map(size).sum(), unused)
    }
    /// The build has succeeded, and everything is stored: store the hint for the next one.
    pub fn store(&self, services: &Services) -> Result<()> {
        let mut used = std::mem::take(&mut *self.used.lock().unwrap());
        let taken = used.order.iter().filter_map(|e| used.results.remove(e));
        let mut results = Vec::from_iter(taken);
        // Two commands can have made the same.
        let mut by: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (n, r) in results.iter().enumerate() {
            r.contents
                .iter()
                .for_each(|b| by.entry(b.clone()).or_default().push(n));
        }
        let mut scripts = BTreeMap::new();
        for (n, r) in results.iter().enumerate() {
            let of = used.made_of.get(&r.entry);
            if let Some((out, true)) = of.and_then(|of| of.script.as_ref()) {
                scripts.insert(out.clone(), n);
            }
        }
        let (mut files, mut places) = (vec![], BTreeMap::new());
        for r in &mut results {
            let Some(of) = used.made_of.remove(&r.entry) else {
                continue;
            };
            for (p, b) in of.files {
                let Some(name) = p.to_str() else { continue };
                r.files.push(*places.entry(p.clone()).or_insert_with(|| {
                    files.push((name.to_owned(), begin_of(&b).to_owned()));
                    files.len() - 1
                }));
            }
            let made = of.made.iter().filter_map(|b| by.get(b)).flatten();
            let script = of.script.filter(|(_, its_own)| !its_own);
            let script = script.and_then(|(out, _)| scripts.get(&out));
            let all = BTreeSet::from_iter(made.chain(script).copied());
            r.results = all.into_iter().collect();
        }
        // What did not run now takes what it took before.
        let hinted = |s: &Blob| self.found.get()?.took.get(s);
        let before = |s: &Blob| hinted(s).or_else(|| used.before.get(s)).copied();
        let took = used.took.into_iter();
        let took = took.filter_map(|(s, now)| now.or_else(|| before(&s)).map(|ms| (s, ms)));
        let hint = Hint {
            results,
            files,
            took: took.collect(),
        };
        if hint.results.is_empty() {
            return Ok(());
        }
        let send = async |db: &Store| {
            // A folder has all files whole.
            let mut hint = match db.is_server() {
                true => Cow::Owned(hint.in_pieces(&used.in_pieces)),
                false => Cow::Borrowed(&hint),
            };
            let same = self.found.get().filter(|f| f.hint.same(&hint));
            // What came from a server is in the local store by now, so that needs the hint too.
            if !same.is_some_and(|f| db.is_server() || !f.server) {
                // What came from a folder says nothing about the server.
                let all = hint.results.iter().flat_map(|r| &r.contents);
                let more = db.in_pieces(&all.cloned().collect(), &self.dir).await?;
                if !more.is_empty() {
                    hint = Cow::Owned(hint.in_pieces(&more));
                }
                let text = zstd::encode_all(&*serde_json::to_vec(&hint)?, 3)?;
                let path = self.dir.join("hint");
                fs::write(&path, &text)?;
                let item = Item {
                    name: "hint".into(),
                    mode: 0o644,
                    contents: Blob::bytes(&text),
                    path,
                    pieces: None,
                };
                db.publish(
                    &self.key,
                    std::slice::from_ref(&item),
                    &Default::default(),
                    None,
                    &self.dir,
                )
                .await?;
                db.file(&self.key, &self.key, &self.key, 0)?;
            }
            db.used(&self.key)
        };
        services.stores.everywhere(send, |_, _| ())
    }
}
/// What a command has not come to yet. If it gives up, it asks for none of that either.
pub struct Rest<'a>(&'a Found, Mutex<BTreeSet<Blob>>);
impl Drop for Rest<'_> {
    fn drop(&mut self) {
        for b in self.1.get_mut().unwrap().iter() {
            self.0.asked(b);
        }
    }
}
impl Found {
    /// One less will ask for it. True: that was the last one.
    fn asked(&self, b: &Blob) -> bool {
        let mut left = self.left.lock().unwrap();
        let Some(left) = left.get_mut(b) else {
            return false;
        };
        *left = left.saturating_sub(1);
        *left == 0
    }
    fn new(server: bool, hint: Hint, digests: &Digests, space: &Arc<Space>) -> Result<Self> {
        let wanted = hint.wanted(digests)?;
        let wanted = hint.results.iter().zip(wanted).filter(|(_, w)| *w);
        let (mut order, mut times, mut size) = (vec![], BTreeMap::new(), 0);
        for (r, _) in wanted {
            // The record leads to the others.
            let others = r.contents.iter().filter(|b| **b != r.record);
            for b in [&r.record].into_iter().chain(others) {
                b.validate()?;
                let n = times.entry(b.clone()).or_default();
                if *n == 0 {
                    order.push(b.clone());
                    size += b.size;
                }
                *n += r.times;
            }
        }
        let room = space.take(size)?;
        // Small ones come together. In a folder that saves nothing.
        let (small, most, many) = match server {
            true => (SMALL, MAX_BATCH, MOST),
            false => (0, 0, 1),
        };
        let unit = |contents: Vec<Blob>| Unit {
            size: contents.iter().map(|b| b.size).sum(),
            contents,
            step: watch::Sender::new(Step::Waits),
        };
        let (mut units, mut some, mut size) = (vec![], vec![], 0);
        for b in order {
            if b.size > small {
                units.push(unit(vec![b]));
                continue;
            }
            if size + b.size > most || some.len() == many {
                units.push(unit(std::mem::take(&mut some)));
                size = 0;
            }
            size += b.size;
            some.push(b);
        }
        units.push(unit(some));
        let of = units.iter().enumerate();
        let of = of.flat_map(|(n, u)| u.contents.iter().map(move |b| (b.clone(), n)));
        let records = hint.results.iter();
        Ok(Self {
            server,
            of: of.collect(),
            records: records
                .map(|r| (r.entry.clone(), r.record.clone()))
                .collect(),
            took: hint.took.iter().cloned().collect(),
            left: Mutex::new(times),
            came: Mutex::default(),
            used: Mutex::default(),
            units,
            hint,
            _room: room,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        remote::{
            pace::Slower,
            transport_tests::{with, with_line},
        },
        worker::{pieces::LARGE, store},
    };
    use tokio::task::yield_now;

    fn content(n: u8) -> Vec<u8> {
        vec![n; 600 << 10]
    }
    /// What the hint names: results of two contents each.
    fn hinted(dir: &Path, results: &[[&Blob; 2]]) -> Result<(&'static Early, &'static Found)> {
        let led = |[record, other]: &[&Blob; 2]| Led {
            entry: Blob::bytes(record.hash.as_bytes()),
            record: (*record).clone(),
            contents: [*record, *other].map(Blob::clone).into(),
            times: 1,
            files: vec![],
            results: vec![],
        };
        let hint = Hint {
            results: results.iter().map(led).collect(),
            ..Hint::default()
        };
        early(dir, hint)
    }
    fn early(dir: &Path, hint: Hint) -> Result<(&'static Early, &'static Found)> {
        let found = Found::new(true, hint, &Digests::new(None), &Space::new(dir)?)?;
        let early: &Early = Box::leak(Box::new(Early {
            key: Blob::bytes(b"request"),
            dir: dir.join("early"),
            used: Mutex::default(),
            found: found.into(),
            news: watch::Sender::new(News::None),
            slow: watch::Sender::new(false),
            waiting: watch::Sender::new(0),
        }));
        fs::create_dir(&early.dir)?;
        Ok((early, early.found.get().unwrap()))
    }
    fn all_are(found: &Found, contents: &[&Blob], step: Step) -> bool {
        let is = |b: &&Blob| *found.units[found.of[*b]].step.borrow() == step;
        contents.iter().all(is)
    }

    async fn until(found: &Found, contents: &[&Blob], step: Step) -> Result<()> {
        // This limit is only for a test that fails.
        let began = std::time::Instant::now();
        while !all_are(found, contents, step) {
            ensure!(began.elapsed() < SOON * 60, "never");
            yield_now().await;
        }
        Ok(())
    }

    #[test]
    fn the_list_of_a_program_in_pieces_goes_with_the_result_that_has_it() -> Result<()> {
        let [record, program, other, entry, list, piece, file] =
            [1, 2, 3, 4, 5, 6, 7].map(|n| Blob::bytes(&[n]));
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("main.rs");
        fs::write(&source, [7])?;
        let hint = Hint {
            results: vec![Led {
                entry: Blob::bytes(b"key"),
                record: record.clone(),
                contents: [&record, &program, &other].map(Blob::clone).into(),
                times: 2,
                files: vec![0],
                results: vec![],
            }],
            files: vec![(source.to_str().unwrap().into(), begin_of(&file).into())],
            took: vec![],
        };
        let pieces = InPieces {
            list: (entry.clone(), list.clone()),
            contents: vec![list.clone(), piece.clone()],
        };
        let new = hint.in_pieces(&[(program.clone(), pieces)].into());
        assert!(!new.same(&hint));
        let found = |h: &Hint| {
            Found::new(
                true,
                h.clone(),
                &Digests::new(None),
                &Space::new(dir.path())?,
            )
        };
        let all = |f: Found| {
            f.left
                .into_inner()
                .unwrap()
                .into_iter()
                .collect::<BTreeMap<_, _>>()
        };
        let some = |b: &[&Blob]| {
            b.iter()
                .map(|b| (Blob::clone(b), 2))
                .collect::<BTreeMap<_, _>>()
        };
        let there = found(&new)?;
        assert_eq!(there.records.get(&entry), Some(&list));
        assert_eq!(all(there), some(&[&record, &other, &list, &piece]));
        assert_eq!(all(found(&hint)?), some(&[&record, &program, &other]));
        // An edit: nothing of it is worth the line.
        fs::write(&source, [8])?;
        assert_eq!(all(found(&new)?), some(&[]));
        Ok(())
    }
    /// No time passes here: a transfer that hangs has a thread that waits for it, and then the
    /// clock stands still. So nothing is slow.
    #[tokio::test(start_paused = true)]
    async fn a_skip_ends_the_transfers_of_its_result_and_no_others() -> Result<()> {
        // The first two are of one result, and the server never ends them.
        let [a, b, next, last] = [1, 2, 3, 4].map(|n| Blob::bytes(&content(n)));
        let db = Arc::new(Store::Remote(Arc::new(with([3, 4].map(content)))));
        let dir = tempfile::tempdir()?;
        let (early, found) = hinted(dir.path(), &[[&a, &b], [&next, &last]])?;
        let fetched = tokio::spawn({
            let db = db.clone();
            async move { early.fetch_units(&db, found).await }
        });
        until(found, &[&a, &b], Step::Comes).await?;

        // The command waits for one of them, and gives up before it comes to the other.
        let objects = [&a, &b].map(|b| (b.clone(), dir.path().join(&b.hash)));
        let objects = objects.into();
        let asks = early.asks(None, true);
        let mut take = Box::pin(asks.take(&db, &objects));
        assert!(futures_util::poll!(&mut take).is_pending());
        assert!(all_are(found, &[&a, &b], Step::Comes));
        drop(take);
        early.skip();
        until(found, &[&a, &b], Step::Not).await?;
        until(found, &[&next, &last], Step::Here).await?;
        assert!(!*early.slow.borrow());
        fetched.await?
    }
    /// It sees before it has asked for anything of its result that the line is too slow.
    #[tokio::test(start_paused = true)]
    async fn nothing_comes_for_a_command_that_gives_up_at_once() -> Result<()> {
        let [small, list, piece, next, last] = [1, 2, 3, 4, 5].map(|n| Blob::bytes(&content(n)));
        let program = Blob {
            size: LARGE,
            ..Blob::bytes(b"program")
        };
        let (key, command) = (Blob::bytes(b"key"), Blob::bytes(b"command"));
        let entry = store::entry(&key)?;
        let file = |name, contents| json!({"name":name,"mode":0o644,"contents":contents});
        let files = [file("lib", &small), file("program", &program)];
        let record = json!({"action":entry,"stdout":small,"stderr":small,"files":files});
        // This server has nothing small.
        let mut record = serde_json::to_vec(&record)?;
        record.resize(600 << 10, b' ');
        let led = |entry: &Blob, record: &Blob, contents: &[&Blob]| Led {
            entry: entry.clone(),
            record: record.clone(),
            contents: contents.iter().copied().cloned().collect(),
            times: 1,
            files: vec![],
            results: vec![],
        };
        let text = Blob::bytes(&record);
        let pieces = store::entry(&store::in_pieces(&program)?)?;
        let hint = Hint {
            results: vec![
                led(&entry, &text, &[&text, &small]),
                led(&pieces, &list, &[&list, &piece]),
                led(&next, &next, &[&next, &last]),
            ],
            files: vec![],
            took: vec![(command.clone(), 100)],
        };
        // The server never ends what the command needs.
        let remote = with_line([record, content(4), content(5)], 1 << 20).await;
        let db = Arc::new(Store::Remote(Arc::new(remote)));
        let dir = tempfile::tempdir()?;
        let (early, found) = early(dir.path(), hint)?;
        let fetched = tokio::spawn({
            let db = db.clone();
            async move { early.fetch_units(&db, found).await }
        });
        until(found, &[&small, &list], Step::Comes).await?;

        let names = ["lib", "program"].map(String::from);
        let asks = early.asks(Some(&command), true);
        let to = tempfile::tempdir()?;
        let gives_up = db.restore(&key, &names, |_| false, to.path(), Some(asks));
        assert!(gives_up.await.is_err_and(|e| e.is::<Slower>()));
        early.skip();
        until(found, &[&small, &list], Step::Not).await?;
        until(found, &[&next, &last], Step::Here).await?;
        assert_eq!(found.left.lock().unwrap()[&piece], 0);
        let unused = next.size + last.size;
        assert_eq!(early.count(), (text.size + unused, unused));
        fetched.await?
    }
    #[tokio::test]
    async fn one_command_waits_for_something_small_that_never_comes_and_no_other() -> Result<()> {
        // Two need it, and the server never sends it.
        let [a, b] = [1, 2].map(|n| Blob::bytes(&content(n)));
        let db = Arc::new(Store::Remote(Arc::new(with([content(2)]))));
        let dir = tempfile::tempdir()?;
        let (early, found) = hinted(dir.path(), &[[&a, &b], [&a, &b]])?;
        let fetched = tokio::spawn({
            let db = db.clone();
            async move { early.fetch_units(&db, found).await }
        });
        until(found, &[&a], Step::Comes).await?;
        let began = std::time::Instant::now();
        let objects = [(a.clone(), dir.path().join("there"))].into();
        for _ in 0..2 {
            assert_eq!(early.asks(None, true).take(&db, &objects).await.len(), 1);
        }
        assert!(began.elapsed() < SOON * 3 / 2, "{:?}", began.elapsed());
        // And it takes no more room on the line.
        timeout(SOON * 5, fetched).await??
    }
    #[tokio::test(start_paused = true)]
    async fn nothing_begins_while_a_command_fetches_something_itself() -> Result<()> {
        let [a, b] = [1, 2].map(|n| Blob::bytes(&content(n)));
        let db = Arc::new(Store::Remote(Arc::new(with([1, 2].map(content)))));
        let dir = tempfile::tempdir()?;
        let (early, found) = hinted(dir.path(), &[[&a, &b]])?;
        let (one, two) = (early.waits(), early.waits());
        let fetched = tokio::spawn(async move { early.fetch_units(&db, found).await });
        // The clock goes on when nobody has anything to do.
        sleep(SOON).await;
        drop(one);
        sleep(SOON).await;
        assert!(all_are(found, &[&a, &b], Step::Waits));
        drop(two);
        fetched.await??;
        assert!(all_are(found, &[&a, &b], Step::Here));
        Ok(())
    }
}
