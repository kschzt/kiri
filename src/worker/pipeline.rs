//! The one way a result is reused: key, lookup and restore, or run and publish.
//! See docs/architecture.md.
use super::{
    digest::{self, each},
    executor::{announces, crashed, is_artifact, when_idle, Cost, Request, Run},
    files::{self, identity, Listing, Time},
    kinds::whole::Description,
    noted::{Made, Selector},
    places::{Bound, Places},
    queue::Step,
    remote::{self, Job},
    services::Services,
    space::{is_full, Full},
    stage::{Item, Stage},
    store::{Member, Restored, Store, Streams, Tier, LOOKUP},
    why::Memory,
};
use crate::{
    remote::{within, Beside, LOOK},
    Blob,
};
use anyhow::{ensure, Result};
use futures_util::future::{join, select, Either};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    pin::pin,
    process::ExitStatus,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};
use tokio::{sync::oneshot::Receiver, task::spawn_blocking, time::sleep};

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
    /// Whether the whole build waits for this. Then the lists of earlier runs are asked for
    /// together with the newest one: a hit does not need them, and a miss is known sooner. And a
    /// slow store is left alone.
    const SOON: bool = false;
    /// Whether what the key takes from the list is so here. This runs while the result is
    /// fetched, and nothing is installed before.
    fn fits(&self, _: &Self::Reads) -> Result<bool> {
        Ok(true)
    }

    /// Whether anybody still waits for a result that is being fetched.
    fn wanted(&self) -> bool {
        true
    }

    /// If its result is a part of what the user's command builds: where its files are.
    fn part(&self) -> Description {
        Description::default()
    }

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
    fn selector(&self) -> Result<Selector>;
    /// Results in the same group replace each other when the store gets too large.
    fn group(&self) -> Result<Blob> {
        Ok(self.selector()?.key)
    }
    /// The command alone, whatever its inputs contain now.
    fn command(&self) -> Result<Blob> {
        self.group()
    }
    /// The full key: the present contents of what the last run read. And what is in it.
    /// `after` is there for a run that has just ended.
    fn key(
        &self,
        selector: &Selector,
        reads: &Self::Reads,
        after: Option<&Self::After>,
    ) -> Result<Made>;

    /// What a run on another machine needs; an error if it cannot run there. None if this
    /// kind never does.
    fn job(&self) -> Option<Result<Job<'_>>> {
        None
    }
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
    made: Made,
}
impl<A: Action> Way<A> {
    /// An error if a listed file is gone, for example.
    fn new(action: &A, selector: &Selector, list: Vec<u8>) -> Result<Self> {
        let (reads, bound) = listed_in(action, &list)?;
        let places = action.places();
        let made = action.key(selector, &reads, None)?;
        Ok(Self {
            list,
            reads,
            key: places.bind(&made.memory.key, &bound)?,
            bound,
            made,
        })
    }
}
/// What a list names here.
fn listed_in<A: Action>(action: &A, list: &[u8]) -> Result<(A::Reads, Bound)> {
    let List { reads, bound } = serde_json::from_slice(list)?;
    Ok((action.places().located(reads)?, bound))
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
        None => {
            let (run, replace) = here(services, &*action, filled, &mut execute)?;
            remote::ran_here(services, &*action, &run);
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
        let names = stored(&*action, &stage)?;
        let finished = |n: &str| stage.finished(n).map(identity);
        let part = services.whole.add(&*action, &names, finished, &run.stdout);
        anyhow::Ok(Upload::Ran(Box::new(Ran {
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
            part,
            times: times.clone(),
        })))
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
        apart(services, &*action, status);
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
    Ran(Box<Ran<A>>),
    Found(Found<A>),
}
pub struct Found<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    /// Whether a server had it.
    far: bool,
    memory: Memory,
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
            }
        }
    }
}
/// A result that the nearest store does not have. What is held of it stays as it was fetched,
/// whatever happens to the build's files.
struct Copied {
    services: &'static Services,
    selector: Blob,
    key: Blob,
    group: Blob,
    since: Time,
    files: Vec<Item>,
    list: Vec<Item>,
    streams: Streams,
    stage: Arc<Stage>,
}
impl Copied {
    fn wait(self) {
        let (queue, stage) = (&self.services.queue, self.stage.clone());
        queue.add(Step::Store, Some(stage), |room| {
            if room {
                self.publish()
            }
        });
    }
    /// Best effort: the next job here need not ask the shared store.
    fn publish(self) {
        let (services, stores) = (self.services, &self.services.stores);
        let Some(tier) = stores.tiers().into_iter().next() else {
            return;
        };
        let parcel = Parcel {
            keys: (&self.selector, &self.key, &self.group),
            since: self.since,
            files: self.files,
            list: self.list,
            streams: &self.streams,
            dir: self.stage.dir(),
            beside: None,
        };
        let _ = stores.block_on(async {
            let near = tier.open().await?;
            parcel.publish(services, &near).await
        });
    }
}
pub struct Ran<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    selector: Selector,
    before: A::Before,
    /// Everything it read, as it was when the run ended.
    read: Listing,
    after: A::After,
    start: Time,
    run: Run,
    ended: Instant,
    replace: bool,
    stage: Stage,
    /// Its number in the whole request.
    part: Option<usize>,
    times: Value,
}
/// Its inputs are as they were. What it made is held, and is still to be read.
struct Decided<A: Action> {
    services: &'static Services,
    action: Arc<A>,
    selector: Blob,
    reads: A::Reads,
    made: Made,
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
        let (began, mut alone) = (Instant::now(), false);
        let kept = Arc::clone(&action);
        let keep = move || {
            // A run on another machine left nothing here.
            if let Some(cost) = cost {
                let keep = move |_| kept.keep(&cost, replace);
                services.queue.add(Step::State, None, keep);
            }
        };
        let (events, ended, part) = (&services.events, self.ended, self.part);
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
        services
            .whole
            .depends(&*action, decided.made.outside.take());
        let why = decided.made.memory.keep(services, &*action);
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
            // Before it is sent, so that the whole can be put together meanwhile.
            let made = part.and_then(|_| described(&*action, &ready.stage).ok());
            let whole = made.map(|files| services.whole.made(services, part, files));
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
                    // For lack of space there is a line already.
                    if !is_full(&e) {
                        events.lose(&e);
                    }
                    return not_stored(services, &*action, times, &e);
                }
                if let Some(whole) = whole {
                    let _ = whole.send(());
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
            let now = self::selector(action)?.key;
            ensure!(now == selector.key, "an input changed");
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
        let (reads, made) = decided?;
        let bound = bound.into_inner().unwrap();
        Ok(Decided {
            services: self.services,
            selector: self.selector.key,
            reads,
            made,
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
            key: places.bind(&self.made.memory.key, &bound)?,
            group: places.bind(&action.group()?, &bound)?,
            selector: self.selector,
            bound,
            since: self.since,
            streams,
            stage: self.stage,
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
pub fn selector<A: Action>(action: &A) -> Result<Selector> {
    let selector = action.selector()?;
    selector.bind(action.places(), &action.belongs())
}
pub fn lookup<A: Action>(
    services: &'static Services,
    owned: &Arc<A>,
    selector: &Selector,
    began: Instant,
) -> Option<(Streams, Upload<A>)> {
    let action = &**owned;
    let tiers = services.stores.tiers();
    // After an edit the crates above it are compiled one after another. Each would find out
    // slowly, from all its inputs, that nobody can have its result.
    let new = LazyLock::new(|| action.new_inputs().unwrap_or_default());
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
            let listed = within(LOOKUP, db.restore(&selector.key, &list, |_| false, dir));
            // After the first question is on its way. A store that has them all costs no more.
            let known = within(LOOKUP, async { Ok(new.is_empty() || db.has(&new).await?) });
            let first = async {
                anyhow::Ok(match select(pin!(listed), pin!(known)).await {
                    Either::Left((listed, known)) => match listed? {
                        Ok(_) => (true, known.await?),
                        Err(_) => (false, true),
                    },
                    Either::Right((known, listed)) => match known? {
                        true => (listed.await?.is_ok(), true),
                        false => (true, false),
                    },
                })
            };
            let lists = lists(&selector.key)?;
            // Without the list `latest`, if that is here already.
            let others = async |latest: Option<&Blob>| {
                let others = async {
                    let mut others = db.members(&lists, dir).await?;
                    others.retain(|l| Some(&l.contents) != latest);
                    Ok(db.contents(&others, dir).await)
                };
                within(LOOKUP, others).await
            };
            // Most of them name a file that is not in this branch.
            let ways_of = |all: Vec<Vec<u8>>| -> Result<Vec<_>> {
                let way = |l: &Vec<u8>| Way::new(action, selector, l.clone()).ok();
                let made = each(0..all.len(), |n| Ok(way(&all[n])))?;
                Ok(made.into_values().flatten().collect())
            };
            let at_once = A::SOON && tier.is_server();
            let early = async {
                match at_once {
                    true => others(None).await.unwrap_or_default(),
                    false => vec![],
                }
            };
            let (first, mut early) = join(first, early).await;
            let (listed, known) = first?;
            if !known {
                why["new_input"] = json!(true);
            }
            if !known || !listed {
                return Ok(None);
            }
            let places = action.places();
            let first = fs::read(dir.join(A::LIST))?;
            let latest = Blob::bytes(&first);
            early.retain(|l| *l != first);
            let mut ways = ways_of([vec![first], early].concat())?;
            let mut hit = restore(&db, owned, &ways, dir).await?;
            if hit.is_none() && !at_once {
                // Asked only now, so that what is found at once costs nothing more.
                ways = ways_of(others(Some(&latest)).await?)?;
                hit = restore(&db, owned, &ways, dir).await?;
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
                made,
            } = ways.swap_remove(n);
            let other = Blob::bytes(&list) != latest;
            let copy = (i > 0).then(|| -> Result<_> {
                let mut held = Stage::new(&services.space)?;
                fs::write(held.join(A::LIST), &list)?;
                for (n, b) in &files {
                    held.hold(n, &dir.join(n))?;
                    held.know(n, b);
                }
                Ok(Copied {
                    services,
                    files: held.items(&stored(action, &held)?)?,
                    list: held.items(&[A::LIST.into()])?,
                    selector: selector.key.clone(),
                    key: key.clone(),
                    group: places.bind(&action.group()?, &bound)?,
                    since: files::now()?,
                    streams: streams.clone(),
                    stage: Arc::new(held),
                })
            });
            if let Some(Ok(copy)) = copy {
                copy.wait();
            }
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
            if services.whole.wanted() {
                let all = files.iter().zip(&put);
                let all: BTreeMap<_, _> = all.map(|((n, b), m)| (n.clone(), (m, b))).collect();
                let names: Vec<_> = all.keys().cloned().collect();
                let there = |n: &str| Some(identity(all[n].0));
                let part = services.whole.add(action, &names, there, &streams.0);
                let mode = |m: &fs::Metadata| m.permissions().mode() & 0o7777;
                let stored = all.into_iter().map(|(n, (m, b))| (n, (mode(m), b.clone())));
                services.whole.depends(action, made.outside);
                let whole = services.whole.made(services, part, stored.collect());
                let _ = whole.send(());
            }
            Ok(Some((key, streams, other, made.memory)))
        });
        match found {
            Ok(Some((key, streams, other, memory))) => {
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
                };
                return Some((streams, Upload::Found(found)));
            }
            _ if !action.wanted() => return None,
            Ok(None) => tell(services, action, "miss", why),
            Err(e) => failed(services, action, tier, &e),
        }
    }
    None
}
/// Put the first result there is into `dir`, and tell which of `ways` led to it.
async fn restore<A: Action>(
    db: &Store,
    action: &Arc<A>,
    ways: &[Way<A>],
    dir: &Path,
) -> Result<Option<(usize, Restored)>> {
    let keys: Vec<_> = ways.iter().map(|w| w.key.clone()).collect();
    let also = |n: &str| action.may_add(n);
    let fits = async |n: usize| {
        let (action, list) = (Arc::clone(action), ways[n].list.clone());
        let fits = move || action.fits(&listed_in(&*action, &list)?.0);
        spawn_blocking(fits).await?
    };
    let left = async {
        while action.wanted() {
            sleep(LOOK).await;
        }
    };
    let found = db.restore_first(&keys, action.names(), also, fits, dir);
    let found = db.unless_silent(async {
        match A::SOON {
            true => db.unless_slow(found).await,
            false => found.await,
        }
    });
    let found = match select(pin!(found), pin!(left)).await {
        Either::Left((found, _)) => found,
        Either::Right(_) => Ok(None),
    };
    found
}
/// What is stored for one run: its files, and the list that leads to them.
struct Parcel<'a> {
    keys: (&'a Blob, &'a Blob, &'a Blob),
    since: Time,
    files: Vec<Item>,
    list: Vec<Item>,
    streams: &'a Streams,
    dir: &'a Path,
    beside: Option<Beside>,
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
            beside: None,
        })
    }
    /// The result and the list. Incremental compiles of the same source can differ in
    /// some bytes: a result that is there and whole stays, so that what was built on it keeps
    /// its keys.
    async fn publish(&self, services: &Services, db: &Store) -> Result<()> {
        let (selector, key, group) = self.keys;
        db.file(group, key, selector, 0)?;
        let (digests, newest) = (&services.digests, ("list/2", db.is_server(), selector));
        let seen = digests.recall::<Time>(&newest);
        // At the same time, so that what is stored for the first time takes no longer.
        let whole = db.whole(std::slice::from_ref(key), self.dir);
        let (there, more) = join(whole, self.more_lists(db)).await;
        let result = async {
            if there.is_ok_and(|w| w == [true]) {
                return Ok(());
            }
            let (files, beside) = (&self.files, self.beside.as_ref());
            db.publish_with(key, files, vec![], self.streams, self.dir, beside)
                .await
        };
        // A list that leads to nothing yet is a miss, as an old one is.
        let (stored, listed) = join(result, self.list(services, db, seen, more)).await;
        stored.and(listed)
    }
    /// Let the selector lead to this result.
    async fn list(
        &self,
        services: &Services,
        db: &Store,
        seen: Option<Time>,
        more: Result<Option<Vec<Member>>>,
    ) -> Result<()> {
        let (selector, _, group) = self.keys;
        let (digests, newest) = (&services.digests, ("list/2", db.is_server(), selector));
        let _turn = digests.turn(&format!("list-{}-{}", db.is_server(), &selector.hash[..2]));
        let last = digests.recall::<Time>(&newest);
        // Asked again now that no other process here changes it.
        if last != seen || more?.is_some() {
            if let Some(more) = self.more_lists(db).await? {
                let (lists, none) = (lists(selector)?, Streams::default());
                db.file(&self::lists(group)?, &lists, selector, 0)?;
                db.publish_with(&lists, &self.list, more, &none, self.dir, None)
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
        db.publish(selector, &self.list, &Streams::default(), self.dir)
            .await?;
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
/// Store the result of `action` that is made of `parts`, which are being stored, and of the files
/// of `action` in `stage`.
pub fn publish<A: Action>(
    services: &Services,
    action: &A,
    (selector, key): (&Blob, &Blob),
    reads: &A::Reads,
    (parts, stored): (Vec<Item>, Vec<Receiver<()>>),
    stage: &Stage,
) -> Result<()> {
    let places = action.places();
    let bound = action.belongs();
    let list = List {
        reads: places.named(reads)?,
        bound: bound.clone(),
    };
    fs::write(stage.join(A::LIST), serde_json::to_vec(&list)?)?;
    let mut files = stage.items(action.names())?;
    files.extend(parts);
    let key = places.bind(key, &bound)?;
    let parcel = Parcel {
        keys: (selector, &key, &places.bind(&action.group()?, &bound)?),
        since: files::now()?,
        files,
        list: stage.items(&[A::LIST.into()])?,
        streams: &Streams::default(),
        dir: stage.dir(),
        beside: Some(Beside::new(stage.dir(), stored)),
    };
    let send = async |db: &Store| parcel.publish(services, db).await;
    services.stores.everywhere(send, |_, _| ())
}
/// The mode and the contents of each file of a result.
fn described<A: Action>(action: &A, stage: &Stage) -> Result<BTreeMap<String, (u32, Blob)>> {
    let one = |n: String| {
        let (contents, mode) = stage.describe(&n)?;
        Ok((n, (mode, contents)))
    };
    stored(action, stage)?.into_iter().map(one).collect()
}
/// The result of this command is not stored, so neither is that of the whole request.
fn apart<A: Action>(services: &Services, action: &A, status: ExitStatus) {
    if action.request().part {
        services.whole.give_up(&match status.success() {
            true => anyhow::anyhow!("the result of a command is not stored"),
            false => anyhow::anyhow!("the build failed"),
        });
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
    apart(services, action, ExitStatus::default());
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
