//! The one way a result is reused: key, lookup and restore, or run and publish.
//! See docs/architecture.md.
use super::{
    executor::{announces, crashed, is_artifact, when_idle, Cost, Request, Run},
    files::{self, Listing, Time},
    places::{Bound, Places},
    queue::Step,
    remote::Job,
    services::Services,
    space::{is_full, Full},
    stage::{Item, Stage},
    store::{Store, Streams, Tier, LOOKUP},
};
use crate::{remote::within, Blob};
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Instant,
};

/// A command whose result can be stored, and what is particular to its kind.
pub trait Action: Send + Sync + 'static {
    /// Names of what a run read. Stored under the selector; contents never are.
    type Reads: Serialize + DeserializeOwned + Send + Sync;
    /// The file name under which they are stored.
    const LIST: &'static str;
    /// What has to be known before the run, to notice changes during it.
    type Before: Send;
    /// What a run read of the outputs of other commands, as it was when the run ended. Soon
    /// after they may be gone.
    type After: Send + Sync;

    fn request(&self) -> &Request;
    /// Where the outputs go.
    fn out(&self) -> &Path;
    /// The stored files.
    fn names(&self) -> &[String];
    /// True for a file that a run may also write, under a name known only afterwards.
    fn may_add(&self, _name: &str) -> bool {
        false
    }
    /// Whether compiles read the outputs.
    fn read_by_compiles(&self) -> bool;
    fn event(&self, what: &str) -> Value;

    /// The folders whose place does not count, unless a result depends on it.
    fn places(&self) -> &Places;
    /// Those stored files that are only text about the build. They name this build's
    /// folders wherever they are restored; nothing else is ever changed.
    fn text(&self) -> &[String] {
        &[]
    }
    /// The folders that the result depends on, as far as that is known before a run. A
    /// program that was told its folders can do anything with them, such as store a hash.
    fn belongs(&self) -> Bound {
        self.places().all()
    }
    /// Add the folders that this run depended on although no output may show it.
    fn used(&self, _: &Self::Reads, _: &mut Bound) -> Result<()> {
        Ok(())
    }

    /// Everything known before a run. It leads to what the last run read.
    fn selector(&self) -> Result<Blob>;
    /// Results in the same group replace each other when the store gets too large.
    fn group(&self) -> Result<Blob> {
        self.selector()
    }
    /// The full key: the present contents of what the last run read.
    /// `after` is there for a run that has just ended.
    fn key(
        &self,
        selector: &Blob,
        reads: &Self::Reads,
        after: Option<&Self::After>,
    ) -> Result<Blob>;

    /// What a run on another machine needs; an error if it cannot run there. None if this
    /// kind never does.
    fn job(&self) -> Option<Result<Job<'_>>> {
        None
    }
    /// An error means that this run cannot be stored.
    fn before(&self) -> Result<Self::Before>;
    /// Hand over the stored files of `run`, which began at `start`, and tell which files it
    /// read. Cargo waits for this, so nothing large is copied.
    fn collect(&self, start: Time, run: &Run, stage: &mut Stage) -> Result<(Listing, Self::After)>;
    /// An error means that the list may be incomplete.
    fn reads(&self, run: &Run, stage: &Stage, after: &Self::After) -> Result<Self::Reads>;
    /// Asked after the key was made: an error means that something it covers may have
    /// changed since `start`, just before the run.
    fn unchanged(
        &self,
        before: Self::Before,
        start: Time,
        reads: &Self::Reads,
        after: &Self::After,
    ) -> Result<()>;

    /// Remember what the commands that use the stored files need.
    fn teach(&self, _: &Self::Reads, _: &Stage) -> Result<()> {
        Ok(())
    }

    /// Just before a run: fill a folder with what makes it quicker. It must not change the
    /// result.
    fn prepare(&self) -> Option<PathBuf> {
        None
    }
    /// Only after a run on this machine whose result was stored: keep what makes a later run
    /// quicker. `replace`: what is stored now made the command crash.
    fn keep(&self, _: &Cost, _replace: bool) {}
    /// The server's result was used instead of a run: so was what `keep` stored there.
    fn renew(&self) {}

    /// Put the restored files in place, which are listed with their digests. `stage` is on the
    /// same file system.
    fn install(&self, stage: &Path, reads: &Self::Reads, files: &[(String, Blob)]) -> Result<()>;
}

/// What is stored under the selector. Folders have their symbols in it.
#[derive(Serialize, Deserialize)]
struct List {
    reads: Value,
    bound: Bound,
}
/// What became of an action.
pub struct Done<A: Action> {
    pub status: ExitStatus,
    /// What the command said, if nobody has printed it yet.
    pub unsaid: Option<Streams>,
    /// It did not run at all.
    pub restored: bool,
    /// What is left to do. Cargo need not wait for it.
    pub upload: Option<Upload<A>>,
}
/// Restore the result of `action`, or run it with `execute`.
pub fn run<A: Action>(
    services: &'static Services,
    action: Arc<A>,
    elsewhere: impl FnOnce() -> Option<Run>,
    mut execute: impl FnMut(&Request) -> io::Result<Run>,
) -> io::Result<Done<A>> {
    let began = Instant::now();
    let selector = selector(&*action);
    if let Ok(selector) = &selector {
        if let Some((streams, after)) = lookup(services, &action, selector, began) {
            return Ok(Done {
                status: ExitStatus::default(),
                unsaid: Some(streams),
                restored: true,
                upload: Some(after),
            });
        }
    }
    let ready = selector.and_then(|s| Ok((s, action.before()?, files::now()?)));
    // Before a worker is asked: with it this machine is quicker.
    let filled = action.prepare();
    let looked = ms(began);
    let began = Instant::now();
    // What cannot be stored runs here, where everything is as it is.
    let run = ready.is_ok().then(elsewhere).flatten();
    let (run, replace) = match run {
        Some(run) => (run, false),
        None => here(services, &*action, filled, &mut execute)?,
    };
    let status = run.status;
    let unsaid = (!run.printed).then(|| (run.stdout.clone(), run.stderr.clone()));
    let times = json!({"run_ms":ms(began),"own_ms":looked});
    let upload = status.success().then(|| {
        let (selector, before, start) = ready?;
        let mut stage = Stage::new(&services.space)?;
        let (read, after) = action.collect(start, &run, &mut stage)?;
        anyhow::Ok(Upload::Ran(Ran {
            services,
            action: Arc::clone(&action),
            selector,
            before,
            read,
            after,
            start,
            run,
            replace,
            stage,
            times: times.clone(),
        }))
    });
    let upload = upload.and_then(|u| {
        u.map_err(|e| not_stored(services, &*action, times, &e))
            .ok()
    });
    Ok(Done {
        status,
        unsaid,
        restored: false,
        upload,
    })
}
/// Run it on this machine. True: what `prepare` brought made the command crash.
fn here<A: Action>(
    services: &Services,
    action: &A,
    filled: Option<PathBuf>,
    execute: &mut impl FnMut(&Request) -> io::Result<Run>,
) -> io::Result<(Run, bool)> {
    let began = Instant::now();
    let run = execute(action.request())?;
    let Some(folder) = filled.filter(|_| crashed(run.status)) else {
        return Ok((run, false));
    };
    // Without what came from the store there would have been no crash. Cargo may have
    // started dependents already.
    let _ = fs::remove_dir_all(folder);
    let mut request = action.request().clone();
    request.announced = run.stderr.split(|b| *b == b'\n').any(announces);
    tell(services, action, "crash", json!({"run_ms":ms(began)}));
    Ok((execute(&request)?, true))
}
/// A result that is not stored yet, or was found in a store. Its files are out of the build's
/// way.
pub enum Upload<A: Action> {
    Ran(Ran<A>),
    Found(Found<A>),
}
pub struct Found<A: Action> {
    action: Arc<A>,
    /// Whether a server had it.
    far: bool,
    /// If the nearest store does not have it.
    copy: Option<Copied<A>>,
}
impl<A: Action> Upload<A> {
    /// All that takes time after a command. If this never happens, the next job misses.
    pub fn publish(self) {
        match self {
            Self::Ran(u) => u.publish(),
            Self::Found(f) => {
                if f.far {
                    f.action.renew();
                }
                let Some(u) = f.copy else { return };
                let (queue, stage) = (&u.services.queue, u.stage.clone());
                queue.add(Step::Store, Some(stage), |room| {
                    if room {
                        u.publish()
                    }
                });
            }
        }
    }
}
pub struct Copied<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    selector: Blob,
    key: Blob,
    group: Blob,
    since: Time,
    streams: Streams,
    stage: Arc<Stage>,
}
impl<A: Action> Copied<A> {
    /// Best effort: the next job here need not ask the shared store.
    fn publish(self) {
        let (services, stores) = (self.services, &self.services.stores);
        if let (Some(tier), Ok(parcel)) = (stores.tiers().first(), self.parcel()) {
            let _ = stores.block_on(async {
                let near = tier.open().await?;
                parcel.publish(services, &near).await
            });
        }
    }
    fn parcel(&self) -> Result<Parcel<'_>> {
        let keys = (&self.selector, &self.key, &self.group);
        Parcel::new(&*self.action, keys, self.since, &self.stage, &self.streams)
    }
}
pub struct Ran<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    selector: Blob,
    before: A::Before,
    /// Everything it read, as it was when the run ended.
    read: Listing,
    after: A::After,
    start: Time,
    run: Run,
    replace: bool,
    stage: Stage,
    times: Value,
}
/// A result that needs only packing and sending. Nothing that happens to the build's files
/// can change it any more.
struct Ready {
    selector: Blob,
    key: Blob,
    group: Blob,
    bound: Bound,
    /// When the run began.
    since: Time,
    streams: Streams,
    stage: Arc<Stage>,
}
impl<A: Action> Ran<A> {
    /// Decide at once whether it can be stored and under which key. The next edit, or a test
    /// that runs now, may change what that depends on.
    fn publish(self) {
        let (services, action, replace) = (self.services, Arc::clone(&self.action), self.replace);
        let (cost, mut times) = (self.run.cost.clone(), self.times.clone());
        let began = Instant::now();
        let ready = match self.key() {
            Ok(ready) => ready,
            Err(e) => return not_stored(services, &*action, times, &e),
        };
        times["key_ms"] = json!(ms(began));
        times["key"] = json!(ready.key.hash);
        times["bound"] = json!(ready.bound);
        let stage = ready.stage.clone();
        services.queue.add(Step::Store, Some(stage), move |room| {
            let began = Instant::now();
            let stored = match room {
                true => ready.store(services, &*action),
                false => Err(Full.into()),
            };
            times["upload_ms"] = json!(ms(began));
            if let Err(e) = stored {
                return not_stored(services, &*action, times, &e);
            }
            tell(services, &*action, "published", times);
            // Not after a run that read something it did not report: whoever went on from it
            // would not notice a change there either.
            if let Some(cost) = cost {
                let keep = move |_| action.keep(&cost, replace);
                services.queue.add(Step::State, None, keep);
            }
        });
    }
    fn key(self) -> Result<Ready> {
        let (action, stage) = (&*self.action, &self.stage);
        let (digests, out, places) = (&self.services.digests, action.out(), action.places());
        let (selector, before, start) = (&self.selector, self.before, self.start);
        // First what the next edit can change, and what a test can delete.
        let decided = (|| {
            let reads = action.reads(&self.run, stage, &self.after)?;
            // Read the inputs before looking for changes, so that none is missed.
            let key = action.key(selector, &reads, Some(&self.after))?;
            action.unchanged(before, start, &reads, &self.after)?;
            files::unreplaced(&self.read)?;
            ensure!(self::selector(action)? == *selector, "an input changed");
            anyhow::Ok((reads, key))
        })();
        // The contents are read once: for the digest, and to find the folders in them.
        let bound = Mutex::new(action.belongs());
        let read = |file: &File| places.read(file, &mut bound.lock().unwrap());
        // At once, if a compile that starts soon needs the digests, also of a result that
        // cannot be stored.
        if action.read_by_compiles() {
            stage.teach(digests, out, read)?;
            if let Ok((reads, _)) = &decided {
                action.teach(reads, stage)?;
            }
        }
        let (reads, key) = decided?;
        let streams = when_idle(|| {
            if !action.read_by_compiles() {
                stage.teach(digests, out, read)?;
            }
            action.used(&reads, &mut bound.lock().unwrap())?;
            for n in action.text() {
                stage.rewrite(n, |text| places.name(text))?;
            }
            for n in stored(action, stage)?.iter().filter(|n| !stage.is_read(n)) {
                stage.read(n, read)?;
            }
            let (stdout, stderr) = (&self.run.stdout, &self.run.stderr);
            // Only the lines about outputs. In another one, a path can come from a source or a
            // library, and then it stays what it is.
            let name = |text: &[u8]| -> Vec<u8> {
                let lines = text.split_inclusive(|b| *b == b'\n');
                let named = lines.map(|l| match is_artifact(l) {
                    true => places.name(l),
                    false => l.to_vec(),
                });
                named.flatten().collect()
            };
            let streams = (name(stdout), name(stderr));
            let same = places.real(&streams.0) == *stdout && places.real(&streams.1) == *stderr;
            ensure!(same, "a message looks like a symbol");
            let mut bound = bound.lock().unwrap();
            for text in [&streams.0, &streams.1] {
                places.search(text, &mut bound);
            }
            let list = List {
                reads: places.named(&reads)?,
                bound: bound.clone(),
            };
            fs::write(stage.join(A::LIST), serde_json::to_vec(&list)?)?;
            anyhow::Ok(streams)
        })?;
        let bound = bound.into_inner().unwrap();
        Ok(Ready {
            key: places.bind(&key, &bound)?,
            group: places.bind(&action.group()?, &bound)?,
            selector: self.selector,
            bound,
            since: start,
            streams,
            stage: Arc::new(self.stage),
        })
    }
}
impl Ready {
    fn store<A: Action>(&self, services: &Services, action: &A) -> Result<()> {
        let keys = (&self.selector, &self.key, &self.group);
        let parcel = Parcel::new(action, keys, self.since, &self.stage, &self.streams)?;
        // Asks again which there are: the lookup may have found one that does not answer.
        let send = async |db: &Store| parcel.publish(services, db).await;
        let stores = &services.stores;
        stores.everywhere(send, |tier, e| failed(services, action, tier, e))
    }
}
/// Folders that cannot share a result do not share a list of inputs either: each would
/// replace the other's.
fn selector<A: Action>(action: &A) -> Result<Blob> {
    action.places().bind(&action.selector()?, &action.belongs())
}
fn lookup<A: Action>(
    services: &'static Services,
    owned: &Arc<A>,
    selector: &Blob,
    began: Instant,
) -> Option<(Streams, Upload<A>)> {
    let action = &**owned;
    let tiers = services.stores.tiers();
    for (i, tier) in tiers.iter().enumerate() {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            let stage = Stage::beside(action.out())?;
            let dir = stage.dir();
            let list = [A::LIST.into()];
            if within(LOOKUP, db.restore(selector, &list, |_| false, dir))
                .await?
                .is_err()
            {
                return Ok(None);
            }
            let list: List = serde_json::from_slice(&fs::read(dir.join(A::LIST))?)?;
            let places = action.places();
            let reads = places.located(list.reads)?;
            // A listed file may simply be gone now.
            let Ok(key) = action.key(selector, &reads, None) else {
                return Ok(None);
            };
            let key = places.bind(&key, &list.bound)?;
            let hit = db.restore(&key, action.names(), |n| action.may_add(n), dir);
            let Ok((streams, mut files)) = db.unless_silent(hit).await? else {
                return Ok(None);
            };
            let copy = (i > 0).then(|| -> Result<_> {
                let mut held = Stage::new(&services.space)?;
                fs::copy(dir.join(A::LIST), held.join(A::LIST))?;
                for (n, b) in &files {
                    held.hold(n, &dir.join(n))?;
                    held.know(n, b);
                }
                Ok(Copied {
                    services,
                    action: Arc::clone(owned),
                    selector: selector.clone(),
                    key: key.clone(),
                    group: places.bind(&action.group()?, &list.bound)?,
                    since: files::now()?,
                    streams: streams.clone(),
                    stage: Arc::new(held),
                })
            });
            let copy = copy.and_then(Result::ok);
            let _ = db.used(&key);
            for n in action.text() {
                // A new file: the one that was fetched may be held for another store.
                let (from, to) = (dir.join(n), dir.join("text"));
                let text = places.real(&fs::read(&from)?);
                fs::copy(&from, &to)?;
                fs::write(&to, &text)?;
                fs::rename(to, from)?;
                for (_, b) in files.iter_mut().filter(|(f, _)| f == n) {
                    *b = Blob::bytes(&text);
                }
            }
            let put = |(n, _): &(String, _)| fs::metadata(dir.join(n));
            let put = files.iter().map(put).collect::<io::Result<Vec<_>>>()?;
            action.install(dir, &reads, &files)?;
            if action.read_by_compiles() {
                // Nobody else writes to these files while Cargo waits for them.
                for ((n, b), m) in files.iter().zip(&put) {
                    let _ = services.digests.learn(&action.out().join(n), m, b);
                }
            }
            let streams = (places.real(&streams.0), places.real(&streams.1));
            Ok(Some((key, streams, copy)))
        });
        match found {
            Ok(Some((key, streams, copy))) => {
                let more = json!({"tier":tier.name,"key":key.hash,"ms":ms(began)});
                tell(services, action, "hit", more);
                let (action, far) = (Arc::clone(owned), tier.is_server());
                return Some((streams, Upload::Found(Found { action, far, copy })));
            }
            Ok(None) => tell(services, action, "miss", json!({"tier":tier.name})),
            Err(e) => failed(services, action, tier, &e),
        }
    }
    None
}
/// What is stored for one run: its files, and the list that leads to them.
struct Parcel<'a> {
    keys: (&'a Blob, &'a Blob, &'a Blob),
    since: Time,
    files: Vec<Item>,
    list: Vec<Item>,
    streams: &'a Streams,
    dir: &'a Path,
}
impl<'a> Parcel<'a> {
    /// An error if a file has changed.
    fn new<A: Action>(
        action: &A,
        keys: (&'a Blob, &'a Blob, &'a Blob),
        since: Time,
        stage: &'a Stage,
        streams: &'a Streams,
    ) -> Result<Self> {
        Ok(Self {
            keys,
            since,
            files: stage.items(&stored(action, stage)?)?,
            list: stage.items(&[A::LIST.into()])?,
            streams,
            dir: stage.dir(),
        })
    }
    /// The result first, then the list. Incremental compiles of the same source can differ in
    /// some bytes: a result that is there and whole stays, so that what was built on it keeps
    /// its keys.
    async fn publish(&self, services: &Services, db: &Store) -> Result<()> {
        let (selector, key, group) = self.keys;
        db.file(group, key, selector, 0)?;
        let there = db.whole(std::slice::from_ref(key), self.dir).await;
        if !there.is_ok_and(|w| w == [true]) {
            db.publish(key, &self.files, self.streams, self.dir).await?;
        }
        // Two builds can have stored results of the same command at the same time. The list of
        // the later run leads to the present files.
        let (digests, newest) = (&services.digests, ("list/1", selector));
        let _turn = digests.turn(&format!("list-{}", &selector.hash[..2]));
        // One from the future is from a clock that was wrong.
        let (now, last) = (files::now()?, digests.recall::<Time>(&newest));
        if last.is_some_and(|t| t > self.since && t <= now) {
            return Ok(());
        }
        db.publish(selector, &self.list, &Streams::default(), self.dir)
            .await?;
        digests.remember(&newest, &self.since);
        Ok(())
    }
}
/// The names of all files that belong to the result.
fn stored<A: Action>(action: &A, stage: &Stage) -> Result<Vec<String>> {
    let added = stage.names()?.into_iter().filter(|n| action.may_add(n));
    Ok(action.names().iter().cloned().chain(added).collect())
}
fn ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}
fn tell<A: Action>(services: &Services, action: &A, what: &str, more: Value) {
    let mut event = action.event(what);
    for (k, v) in more.as_object().into_iter().flatten() {
        event[k] = v.clone();
    }
    services.events.note(action.request(), event);
}
/// Nobody can find the result of this run later.
fn not_stored<A: Action>(services: &Services, action: &A, mut event: Value, e: &anyhow::Error) {
    if is_full(e) {
        let text = format!("some results were not stored: {e:#}");
        services.events.say_sometime(text);
    }
    event["reason"] = json!(format!("{e:#}"));
    tell(services, action, "local", event);
}
fn failed<A: Action>(services: &Services, action: &A, tier: &Arc<Tier>, e: &anyhow::Error) {
    services.stores.failed(tier, e);
    let (tier, reason) = (tier.name, format!("{e:#}"));
    if !is_full(e) {
        let text = format!("{tier} store problem, compiling instead: {reason}");
        services.events.say(text);
    }
    let mut event = action.event("");
    event["phase"] = json!("library_store_error");
    event["tier"] = json!(tier);
    event["reason"] = json!(reason);
    services.events.note(action.request(), event);
}
