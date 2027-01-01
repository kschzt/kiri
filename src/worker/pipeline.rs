//! The one way a result is reused: key, lookup and restore, or run and publish.
//! See docs/architecture.md.
use super::{
    digest::{self, each},
    early::{Asks, MadeOf},
    executor::{announces, crashed, is_artifact, when_idle, Cost, Request, Run},
    files::{self, Listing, Time},
    places::{Bound, Places},
    queue::Step,
    remote::{self, Job},
    services::Services,
    space::{is_full, Full},
    stage::{Item, Stage},
    state::Left,
    store::{entry, Member, Restored, Store, Stored, Streams, Tier},
    why::{Memory, Seen},
};
use crate::{remote::pace::Slower, Blob};
use anyhow::{ensure, Result};
use futures_util::future::{join, select, Either};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    pin::pin,
    process::ExitStatus,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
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
    /// The command alone, whatever its inputs contain now.
    fn command(&self) -> Result<Blob> {
        self.group()
    }
    /// What the hint keeps the time of a run under. A command without one never runs to save
    /// time: it waits for its result.
    fn timed(&self) -> Option<Blob> {
        self.command().ok()
    }
    /// The full key: the present contents of what the last run read. And what is in it.
    /// `after` is there for a run that has just ended.
    fn key(
        &self,
        selector: &Blob,
        reads: &Self::Reads,
        after: Option<&Self::After>,
    ) -> Result<(Blob, Seen)>;

    /// What a run on another machine needs; an error if it cannot run there. None if this
    /// kind never does.
    fn job(&self) -> Option<Result<Job<'_>>> {
        None
    }
    /// It failed on a worker and has just succeeded here.
    fn only_failed_there(&self) {}
    /// Something of each input that was made by a run in this session. A store without it has no
    /// result that was made with that input, since what makes an input is stored first.
    fn new_inputs(&self) -> Result<BTreeSet<Blob>> {
        Ok(BTreeSet::new())
    }
    /// The result of the run is not stored. So a store can have what was made with its outputs
    /// and not know them.
    fn unknown(&self) {}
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

    /// Whether `keep` may follow a run whose result is not stored, although `reads` is known.
    /// Not if it read something it did not report: whoever went on from it would not notice a
    /// change there either.
    fn keeps_alone(&self, _: Time, _: &Self::Reads, _: &Self::After) -> bool {
        false
    }

    /// Whether nobody touches the outputs before the next build: no compile reads them, and Cargo
    /// does not link them to another place. Then they can be read later, and any change shows.
    fn left_alone(&self) -> bool {
        false
    }
    /// Remember what the commands that use the stored files need.
    fn teach(&self, _: &Self::Reads, _: &Stage) -> Result<()> {
        Ok(())
    }

    /// Just before a run: fill a folder with what makes it quicker. It must not change the
    /// result.
    fn prepare(&self) -> Option<PathBuf> {
        None
    }
    /// Only after a run on this machine, when its result was stored or if it `keeps_alone`:
    /// keep what makes a later run quicker. `replace`: what is stored now made the command
    /// crash.
    fn keep(&self, _: &Cost, _replace: bool) {}
    /// The same after a run on another machine, which `left` something there.
    fn keep_there(&self, _: &Left) {}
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
/// How many lists of one selector are kept. Branches of a project differ in which files a crate
/// has. A miss makes a key from each list.
pub const LISTS: usize = 32;
/// What leads to all of them once there are several, the newest first. Under the selector itself
/// is only that of the last run.
fn lists(selector: &Blob) -> Result<Blob> {
    digest::key(&("kiri/lists/1", selector))
}
/// Where a list leads now.
struct Way<A: Action> {
    list: Vec<u8>,
    reads: A::Reads,
    bound: Bound,
    key: Blob,
    memory: Memory,
}
impl<A: Action> Way<A> {
    /// An error if a listed file is gone, for example.
    fn new(action: &A, selector: &Blob, list: Vec<u8>) -> Result<Self> {
        let List { reads, bound } = serde_json::from_slice(&list)?;
        let places = action.places();
        let reads = places.located(reads)?;
        let (key, seen) = action.key(selector, &reads, None)?;
        Ok(Self {
            list,
            reads,
            key: places.bind(&key, &bound)?,
            bound,
            memory: Memory { key, seen },
        })
    }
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
    let looked = ms(began);
    let began = Instant::now();
    // What cannot be stored runs here, where everything is as it is.
    let run = ready.is_ok().then(elsewhere).flatten();
    let (run, replace) = match run {
        Some(run) => (run, false),
        None => {
            let (run, replace) = here(services, &*action, &mut execute)?;
            remote::ran_here(services, &*action, &run);
            let early = services.early.get().filter(|_| run.status.success());
            if let (Some(e), Some(command), Some(c)) = (early, action.timed(), &run.cost) {
                e.took(&command, c.elapsed.as_millis() as u64);
            }
            (run, replace)
        }
    };
    let (status, ended) = (run.status, Instant::now());
    let unsaid = (!run.printed).then(|| (run.stdout.clone(), run.stderr.clone()));
    let waited = run.cost.as_ref().map_or(0, |c| c.waited.as_millis() as u64);
    let mut times = json!({"run_ms":ms(began).saturating_sub(waited),"own_ms":looked});
    if waited > 0 {
        times["turn_ms"] = json!(waited);
    }
    let upload = status.success().then(|| {
        let (selector, before, start) = ready?;
        let mut stage = Stage::new(&services.space)?;
        let (read, after) = action.collect(start, &run, &mut stage)?;
        stage.pieces.clone_from(&run.pieces);
        anyhow::Ok(Upload::Ran(Ran {
            services,
            action: Arc::clone(&action),
            selector,
            before,
            read,
            after,
            start,
            run,
            ended,
            replace,
            stage,
            times: times.clone(),
        }))
    });
    let upload = upload.and_then(|u| {
        let failed = |e| {
            let events = &services.events;
            events.ran_unstored(action.request(), ended, &e);
            not_stored(services, &*action, times, &e);
        };
        u.map_err(failed).ok()
    });
    if upload.is_none() {
        action.unknown();
    }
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
    execute: &mut impl FnMut(&Request) -> io::Result<Run>,
) -> io::Result<(Run, bool)> {
    let filled = action.prepare();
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
    services: &'static Services,
    action: Arc<A>,
    /// Whether a server had it.
    far: bool,
    memory: Memory,
    /// If the nearest store does not have it.
    copy: Option<Copied<A>>,
}
impl<A: Action> Upload<A> {
    /// All that takes time after a command. If this never happens, the next job misses.
    pub fn publish(self) {
        match self {
            Self::Ran(u) => u.publish(),
            Self::Found(f) => {
                f.memory.keep(f.services, &*f.action);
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
        Parcel::new(
            &*self.action,
            keys,
            self.since,
            None,
            &self.stage,
            &self.streams,
        )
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
    ended: Instant,
    replace: bool,
    stage: Stage,
    times: Value,
}
/// Its inputs are as they were. What it made is held, and is still to be read.
struct Decided<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    selector: Blob,
    reads: A::Reads,
    memory: Memory,
    bound: Bound,
    since: Time,
    run: Run,
    stage: Arc<Stage>,
}
/// A result that needs only packing and sending. Nothing that happens to the build's files
/// can change it any more.
struct Ready {
    selector: Blob,
    key: Blob,
    group: Blob,
    bound: Bound,
    /// When the run began, and how long it took on this machine.
    since: Time,
    took: Option<Duration>,
    streams: Streams,
    stage: Arc<Stage>,
}
impl<A: Action> Ran<A> {
    /// Decide at once whether it can be stored and under which key. The next edit, or a test
    /// that runs now, may change what that depends on.
    fn publish(mut self) {
        let (cost, left) = (self.run.cost.clone(), self.run.left.take());
        let (services, action, replace) = (self.services, Arc::clone(&self.action), self.replace);
        let mut times = self.times.clone();
        let (began, mut alone) = (Instant::now(), false);
        let kept = Arc::clone(&action);
        let keep = move || {
            if let Some(cost) = cost {
                let keep = move |_| kept.keep(&cost, replace);
                services.queue.add(Step::State, None, keep);
            } else if let Some(left) = left {
                let keep = move |_| kept.keep_there(&left);
                services.queue.add(Step::State, None, keep);
            }
        };
        let (events, ended) = (&services.events, self.ended);
        let mut decided = match digest::alone(|| self.decide(&mut alone)) {
            Ok(decided) => decided,
            Err(e) => {
                events.ran_unstored(action.request(), ended, &e);
                not_stored(services, &*action, times, &e);
                if alone {
                    keep();
                }
                return;
            }
        };
        let why = decided.memory.keep(services, &*action);
        let of = std::mem::take(&mut decided.memory.seen.of);
        events.ran(action.request(), ended, &why);
        why.note(&mut times);
        let later = action.left_alone();
        let stage = decided.stage.clone();
        let store = move |ready: Result<Ready>, took: u64| {
            times["key_ms"] = json!(took);
            let ready = match ready {
                Ok(ready) => ready,
                Err(e) => {
                    match later {
                        // For lack of space there is a line already.
                        true if is_full(&e) => (),
                        true => events.lose(&e),
                        false => events.ran_unstored(action.request(), ended, &e),
                    }
                    not_stored(services, &*action, times, &e);
                    if alone {
                        keep();
                    }
                    return;
                }
            };
            times["key"] = json!(ready.key.hash);
            times["bound"] = json!(ready.bound);
            made_of(services, &*action, &ready.key, of);
            let stage = ready.stage.clone();
            services.queue.add(Step::Store, Some(stage), move |room| {
                let began = Instant::now();
                let stored = match room {
                    true => ready.store(services, &*action),
                    false => Err(Full.into()),
                };
                times["upload_ms"] = json!(ms(began));
                if let Err(e) = stored {
                    // For lack of space there is a line already.
                    if !is_full(&e) {
                        events.lose(&e);
                    }
                    return not_stored(services, &*action, times, &e);
                }
                tell(services, &*action, "published", times);
                keep();
            });
        };
        if !later {
            let ready = decided.ready();
            return store(ready, ms(began));
        }
        let took = ms(began);
        services.queue.add(Step::Read, Some(stage), move |room| {
            let began = Instant::now();
            let ready = match room {
                true => decided.ready(),
                false => Err(Full.into()),
            };
            store(ready, took + ms(began));
        });
    }
    /// `alone`: whether `keep` may follow although this fails.
    fn decide(self, alone: &mut bool) -> Result<Decided<A>> {
        let (action, stage) = (&*self.action, &self.stage);
        let (digests, out, places) = (&self.services.digests, action.out(), action.places());
        let (selector, before, start) = (&self.selector, self.before, self.start);
        // First what the next edit can change, and what a test can delete.
        let decided = (|| {
            let reads = action.reads(&self.run, stage, &self.after)?;
            // Read the inputs before looking for changes, so that none is missed.
            let key = action.key(selector, &reads, Some(&self.after));
            *alone = action.keeps_alone(start, &reads, &self.after);
            let key = key?;
            action.unchanged(before, start, &reads, &self.after)?;
            files::unreplaced(&self.read)?;
            ensure!(self::selector(action)? == *selector, "an input changed");
            anyhow::Ok((reads, key))
        })();
        if decided.is_err() {
            // Now, not after the outputs were read: the next command may ask already.
            action.unknown();
        }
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
        let (reads, (key, seen)) = decided?;
        let bound = bound.into_inner().unwrap();
        Ok(Decided {
            services: self.services,
            selector: self.selector,
            reads,
            memory: Memory { key, seen },
            bound,
            since: start,
            run: self.run,
            stage: Arc::new(self.stage),
            action: self.action,
        })
    }
}
impl<A: Action> Decided<A> {
    /// Read what it made.
    fn ready(self) -> Result<Ready> {
        let (action, stage, reads) = (&*self.action, &*self.stage, &self.reads);
        let (digests, out, places) = (&self.services.digests, action.out(), action.places());
        let bound = Mutex::new(self.bound);
        let read = |file: &File| places.read(file, &mut bound.lock().unwrap());
        let streams = when_idle(|| {
            // Nobody asks for the digest of a program that is left alone.
            if action.left_alone() {
                stage.settle();
            } else if !action.read_by_compiles() {
                stage.teach(digests, out, read)?;
            }
            action.used(reads, &mut bound.lock().unwrap())?;
            for n in action.text() {
                stage.rewrite(n, |text| places.name(text))?;
            }
            for n in stored(action, stage)?.iter().filter(|n| !stage.is_read(n)) {
                stage.read(n, read)?;
            }
            if action.left_alone() {
                stage.untouched()?;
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
                reads: places.named(reads)?,
                bound: bound.clone(),
            };
            fs::write(stage.join(A::LIST), serde_json::to_vec(&list)?)?;
            anyhow::Ok(streams)
        })?;
        let bound = bound.into_inner().unwrap();
        Ok(Ready {
            key: places.bind(&self.memory.key, &bound)?,
            group: places.bind(&action.group()?, &bound)?,
            selector: self.selector,
            bound,
            since: self.since,
            took: self.run.cost.map(|c| c.elapsed),
            streams,
            stage: self.stage,
        })
    }
}
impl Ready {
    fn store<A: Action>(&self, services: &Services, action: &A) -> Result<()> {
        let keys = (&self.selector, &self.key, &self.group);
        let parcel = Parcel::new(
            action,
            keys,
            self.since,
            self.took,
            &self.stage,
            &self.streams,
        )?;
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
    // After an edit the crates above it are compiled one after another. Each would find out
    // slowly, from all its inputs, that nobody can have its result.
    let new = LazyLock::new(|| action.new_inputs().unwrap_or_default());
    // With workers a compile does not cost what it took here.
    let may_skip = !remote::is_on(action.request());
    let early = services.early.get();
    let command = action.timed();
    let early = early.map(|e| e.asks(command.as_ref(), may_skip));
    let without = || early.and_then(|e| e.without());
    for (i, tier) in tiers.iter().enumerate() {
        let mut why = json!({"tier":tier.name});
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            // On this machine that is one look for each. A server gets it with the next question.
            if !tier.is_server() && !db.has(&new).await? {
                why["new_input"] = json!(true);
                return Ok(None);
            }
            let stage = Stage::beside(action.out())?;
            let dir = stage.dir();
            let list = [A::LIST.into()];
            let listed = db.answer(db.restore(selector, &list, |_| false, dir, early), &without);
            // After the first question is on its way. A store that has them all costs no more.
            let known = async { Ok(new.is_empty() || db.has(&new).await?) };
            let known = db.answer(known, &without);
            let (listed, known) = match select(pin!(listed), pin!(known)).await {
                Either::Left((listed, known)) => match listed? {
                    Ok(_) => (true, known.await?),
                    Err(_) => (false, true),
                },
                Either::Right((known, listed)) => match known? {
                    true => (listed.await?.is_ok(), true),
                    false => (true, false),
                },
            };
            if !known {
                why["new_input"] = json!(true);
            }
            if !known || !listed {
                return Ok(None);
            }
            let places = action.places();
            let first = fs::read(dir.join(A::LIST))?;
            let latest = Blob::bytes(&first);
            let mut ways = Vec::from_iter(Way::new(action, selector, first).ok());
            let mut hit = restore(&db, action, &ways, dir, early).await?;
            let other = hit.is_none();
            if other {
                // Asked only now, so that what is found at once costs nothing more.
                let lists = lists(selector)?;
                let others = async {
                    // The first one can be that of the last build, and not the latest.
                    let latest_now = async {
                        match db.was_known(selector, early)? {
                            true => db.members(selector, dir).await,
                            false => Ok(vec![]),
                        }
                    };
                    let (others, now) = join(db.members(&lists, dir), latest_now).await;
                    let mut others = [now?, others?].concat();
                    others.retain(|l| l.contents != latest);
                    Ok(db.contents(&others, dir).await)
                };
                let others = db.answer(others, &without).await?;
                // Most of them name a file that is not in this branch.
                let way = |l: &Vec<u8>| Way::new(action, selector, l.clone()).ok();
                let made = each(0..others.len(), |n| Ok(way(&others[n])))?;
                ways = made.into_values().flatten().collect();
                hit = restore(&db, action, &ways, dir, early).await?;
                if hit.is_some() {
                    let _ = db.used(&lists);
                }
            }
            let Some((n, (streams, mut files))) = hit else {
                return Ok(None);
            };
            let Way {
                list,
                reads,
                bound,
                key,
                mut memory,
            } = ways.swap_remove(n);
            made_of(services, action, &key, std::mem::take(&mut memory.seen.of));
            let copy = (i > 0).then(|| -> Result<_> {
                let mut held = Stage::new(&services.space)?;
                fs::write(held.join(A::LIST), &list)?;
                for (n, b) in &files {
                    held.hold(n, &dir.join(n))?;
                    held.know(n, b);
                }
                Ok(Copied {
                    services,
                    action: Arc::clone(owned),
                    selector: selector.clone(),
                    key: key.clone(),
                    group: places.bind(&action.group()?, &bound)?,
                    since: files::now()?,
                    streams: streams.clone(),
                    stage: Arc::new(held),
                })
            });
            let copy = copy.and_then(Result::ok);
            let _ = db.used(&key);
            for n in action.text() {
                // A new file: the one that was fetched may be held for another store. And ext4
                // waits for the disk if a file is emptied or replaced by another one.
                let file = dir.join(n);
                let text = places.real(&fs::read(&file)?);
                let mode = fs::metadata(&file)?.permissions();
                fs::remove_file(&file)?;
                fs::write(&file, &text)?;
                fs::set_permissions(&file, mode)?;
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
            Ok(Some((key, streams, copy, other, memory)))
        });
        match found {
            Ok(Some((key, streams, copy, other, memory))) => {
                let mut more = json!({"tier":tier.name,"key":key.hash,"ms":ms(began)});
                if other {
                    more["other_list"] = json!(true);
                }
                tell(services, action, "hit", more);
                let (action, far) = (Arc::clone(owned), tier.is_server());
                let found = Found {
                    services,
                    action,
                    far,
                    memory,
                    copy,
                };
                return Some((streams, Upload::Found(found)));
            }
            Ok(None) => tell(services, action, "miss", why),
            Err(e) => match e.downcast_ref() {
                Some(slower) => {
                    why["reason"] = json!(format!("{e:#}"));
                    why["run_ms"] = json!(without().map(|w| w.as_millis() as u64));
                    if let Slower::Contents(left, rest) = slower {
                        why["left_bytes"] = json!(left);
                        why["rest_ms"] = json!(rest.as_millis() as u64);
                    }
                    tell(services, action, "skipped", why);
                    early.iter().for_each(|e| e.skip());
                }
                None => failed(services, action, tier, &e),
            },
        }
    }
    if let Some(e) = early {
        // On a slow line the hint begins nothing more.
        e.miss();
    }
    None
}
/// For the next build's hint.
fn made_of<A: Action>(services: &Services, action: &A, key: &Blob, mut of: MadeOf) {
    let (Some(early), Ok(entry)) = (services.early.get(), entry(key)) else {
        return;
    };
    let request = action.request();
    let immutable = request.immutable();
    let ours = |p: &Path| !immutable.iter().any(|d| files::is_in(p, d));
    let out = request.var("OUT_DIR").map(PathBuf::from);
    // What a script makes is not there when the hint is asked.
    let made = |p: &Path| out.as_ref().is_some_and(|out| files::is_in(p, out));
    of.files.retain(|p, _| ours(p) && !made(p));
    // Cargo reads it for each command, and no compile says so.
    let package = request.var("CARGO_MANIFEST_DIR").map(Path::new);
    let manifest = package.map(|d| d.join("Cargo.toml"));
    if let Some(p) = manifest.filter(|p| ours(p)) {
        let contents = services.digests.of(&p).ok();
        of.files.extend(contents.map(|b| (p, b)));
    }
    of.script = out.map(|out| {
        let its_own = out == action.out();
        (out, its_own)
    });
    early.made_of(entry, of);
}
/// Put the first result there is into `dir`, and tell which of `ways` led to it.
async fn restore<A: Action>(
    db: &Store,
    action: &A,
    ways: &[Way<A>],
    dir: &Path,
    early: Option<Asks<'_>>,
) -> Result<Option<(usize, Restored)>> {
    let keys: Vec<_> = ways.iter().map(|w| w.key.clone()).collect();
    let also = |n: &str| action.may_add(n);
    db.unless_silent(db.restore_first(&keys, action.names(), also, dir, early))
        .await
}
/// What is stored for one run: its files, and the list that leads to them.
struct Parcel<'a> {
    keys: (&'a Blob, &'a Blob, &'a Blob),
    since: Time,
    took: Option<Duration>,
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
        took: Option<Duration>,
        stage: &'a Stage,
        streams: &'a Streams,
    ) -> Result<Self> {
        Ok(Self {
            keys,
            since,
            took,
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
        let early = services.early.get();
        let stored = |new: Stored| {
            if let Some(early) = early {
                early.stored(new)
            }
        };
        db.file(group, key, selector, 0)?;
        let (digests, newest) = (&services.digests, ("list/1", selector));
        let seen = digests.recall::<Time>(&newest);
        // At the same time, so that what is stored for the first time takes no longer. A server
        // can have it although it was made here: that was quicker than to wait.
        let whole = db.whole(std::slice::from_ref(key), self.dir);
        let (there, more) = join(whole, self.more_lists(db)).await;
        // The next hint needs it in either case.
        stored(match there.ok().and_then(|mut w| w.pop()).flatten() {
            Some(there) => there,
            None => {
                let result = db.publish(key, &self.files, self.streams, self.took, self.dir);
                result.await?
            }
        });
        let _turn = digests.turn(&format!("list-{}", &selector.hash[..2]));
        let last = digests.recall::<Time>(&newest);
        // Asked again now that no other process here changes it.
        if last != seen || more?.is_some() {
            if let Some(more) = self.more_lists(db).await? {
                let (lists, none) = (lists(selector)?, Streams::default());
                db.file(&self::lists(group)?, &lists, selector, 0)?;
                let _ = db
                    .publish_with(&lists, &self.list, more, &none, self.dir)
                    .await?;
            }
        }
        // Two builds can have stored results of the same command at the same time. The list of
        // the later run leads to the present files.
        // One from the future is from a clock that was wrong.
        let now = files::now()?;
        if last.is_some_and(|t| t > self.since && t <= now) {
            return Ok(());
        }
        let none = Streams::default();
        stored(
            db.publish(selector, &self.list, &none, None, self.dir)
                .await?,
        );
        digests.remember(&newest, &self.since);
        Ok(())
    }
    /// The list under the selector may be about to be replaced by another one. Then both belong
    /// into the second entry: this tells what to store there with this list. None if they are
    /// there, or if there is only this one. Of two machines that store there at once one may lose
    /// its list, and stores it again after its next run.
    async fn more_lists(&self, db: &Store) -> Result<Option<Vec<Member>>> {
        let (selector, ..) = self.keys;
        let lists = lists(selector)?;
        let (last, kept) = join(db.members(selector, self.dir), db.members(&lists, self.dir)).await;
        let has = |all: &[Member], m: &Member| all.iter().any(|a| a.contents == m.contents);
        // One that is damaged is written again.
        let damaged = kept.is_err();
        let kept = kept.unwrap_or_default();
        let (mut all, mut new) = (vec![], damaged);
        let own = self.list.iter().map(Member::of);
        for m in own.chain(last.unwrap_or_default()) {
            if !has(&all, &m) {
                new |= !has(&kept, &m);
                all.push(m);
            }
        }
        let single = all.len() == 1 && kept.is_empty() && !damaged;
        if !new || single {
            return Ok(None);
        }
        let others = kept.into_iter().filter(|m| !has(&all, m));
        let others: Vec<_> = all[1..].iter().cloned().chain(others).collect();
        Ok(Some(others.into_iter().take(LISTS - 1).collect()))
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
    action.unknown();
    if is_full(e) {
        let text = format!("some results were not stored: {e:#}");
        services.events.say_sometime(text);
    }
    event["reason"] = json!(format!("{e:#}"));
    tell(services, action, "local", event);
}
fn failed<A: Action>(services: &Services, action: &A, tier: &Arc<Tier>, e: &anyhow::Error) {
    services.problem(tier, e);
    let mut event = action.event("");
    event["phase"] = json!("library_store_error");
    event["tier"] = json!(tier.name);
    event["reason"] = json!(format!("{e:#}"));
    services.events.note(action.request(), event);
}
