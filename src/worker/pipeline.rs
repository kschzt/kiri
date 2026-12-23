//! The one way a result is reused: key, lookup and restore, or run and publish.
//! See docs/architecture.md.
use super::{
    executor::{announces, crashed, when_idle, Cost, Request, Run},
    files::{self, Time},
    remote::Job,
    services::Services,
    stage::Stage,
    store::{within, Store, Streams, Tier, LOOKUP, TRANSFER},
};
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Instant,
};

/// A command whose result can be stored, and what is particular to its kind.
pub trait Action: Sync {
    /// Names of what a run read. Stored under the selector; contents never are.
    type Reads: Serialize + DeserializeOwned + Send;
    /// The file name under which they are stored.
    const LIST: &'static str;
    /// What has to be known before the run, to notice changes during it.
    type Before: Send;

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

    /// Everything known before a run. It leads to what the last run read.
    fn selector(&self) -> Result<Blob>;
    /// Results in the same group replace each other when the store gets too large.
    fn group(&self) -> Result<Blob> {
        self.selector()
    }
    /// The full key: the present contents of what the last run read.
    fn key(&self, selector: &Blob, reads: &Self::Reads) -> Result<Blob>;

    /// What a run on another machine needs; an error if it cannot run there.
    fn job(&self) -> Result<Job<'_>>;
    /// An error means that this run cannot be stored.
    fn before(&self) -> Result<Self::Before>;
    /// Hand over the stored files of the run that began at `start`. Cargo waits for this,
    /// so nothing large is copied.
    fn collect(&self, start: Time, stage: &mut Stage) -> Result<()>;
    /// An error means that the list may be incomplete.
    fn reads(&self, run: &Run, stage: &Stage) -> Result<Self::Reads>;
    /// Asked after the key was made: an error means that something it covers may have
    /// changed since `start`, just before the run.
    fn unchanged(&self, before: Self::Before, start: Time, reads: &Self::Reads) -> Result<()>;

    /// Just before a run: fill a folder with what makes it quicker. It must not change the
    /// result.
    fn prepare(&self) -> Option<PathBuf> {
        None
    }
    /// Only after a run on this machine whose result was stored: keep what makes a later run quicker. `replace`:
    /// what is stored now made the command crash.
    fn keep(&self, _: &Cost, _replace: bool) {}

    /// Put the restored files in place, which are listed with their digests. `stage` is on the
    /// same file system.
    fn install(&self, stage: &Path, reads: &Self::Reads, files: &[(String, Blob)]) -> Result<()>;
}

/// What became of an action.
pub struct Done<'a, A: Action> {
    pub status: ExitStatus,
    /// What the command said, if nobody has printed it yet.
    pub unsaid: Option<Streams>,
    /// It did not run at all.
    pub restored: bool,
    /// What is left to do. Cargo need not wait for it.
    pub upload: Option<Upload<'a, A>>,
}
/// Restore the result of `action`, or run it with `execute`.
pub fn run<'a, A: Action>(
    services: &'a Services,
    action: &'a A,
    elsewhere: impl FnOnce() -> Option<Run>,
    mut execute: impl FnMut(&Request) -> io::Result<Run>,
) -> io::Result<Done<'a, A>> {
    let began = Instant::now();
    let selector = action.selector();
    if let Ok(selector) = &selector {
        if let Some((streams, copy)) = lookup(services, action, selector, began) {
            return Ok(Done {
                status: ExitStatus::default(),
                unsaid: Some(streams),
                restored: true,
                upload: copy.map(Upload::Copied),
            });
        }
    }
    let ready = selector.and_then(|s| Ok((s, action.before()?, files::now()?)));
    // Before a worker is asked: with it this machine is quicker.
    let filled = action.prepare();
    let looked = ms(began);
    let began = Instant::now();
    let (run, replace) = match elsewhere() {
        Some(run) => (run, false),
        None => here(services, action, filled, &mut execute)?,
    };
    let status = run.status;
    let unsaid = (!run.printed).then(|| (run.stdout.clone(), run.stderr.clone()));
    let mut times = json!({"run_ms":ms(began),"own_ms":looked});
    let upload = status.success().then(|| {
        let (selector, before, start) = ready?;
        let mut stage = Stage::new()?;
        action.collect(start, &mut stage)?;
        anyhow::Ok(Upload::Ran(Ran {
            services,
            action,
            selector,
            before,
            start,
            run,
            replace,
            stage,
            times: times.clone(),
        }))
    });
    let upload = upload.and_then(|u| {
        u.map_err(|e| {
            times["reason"] = json!(format!("{e:#}"));
            tell(services, action, "local", times);
        })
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
/// A result that is not stored yet, or not in the nearest store. Its files are out of the
/// build's way.
pub enum Upload<'a, A: Action> {
    Ran(Ran<'a, A>),
    Copied(Copied<'a, A>),
}
impl<A: Action> Upload<'_, A> {
    /// All that takes time after a command. If this never happens, the next job misses.
    pub fn publish(self) {
        match self {
            Self::Ran(u) => u.publish(),
            Self::Copied(u) => u.publish(),
        }
    }
}
pub struct Copied<'a, A: Action> {
    services: &'a Services,
    action: &'a A,
    selector: Blob,
    key: Blob,
    streams: Streams,
    stage: Stage,
}
impl<A: Action> Copied<'_, A> {
    /// Best effort: the next job here need not ask the shared store.
    fn publish(self) {
        let stores = &self.services.stores;
        let _turn = stores.turn(&self.key);
        if let Some(tier) = stores.tiers().first() {
            let _ = stores.block_on(async {
                let near = tier.open().await?;
                let (selector, key) = (&self.selector, &self.key);
                publish(
                    self.action,
                    &near,
                    selector,
                    key,
                    &self.stage,
                    &self.streams,
                )
                .await
            });
        }
    }
}
pub struct Ran<'a, A: Action> {
    services: &'a Services,
    action: &'a A,
    selector: Blob,
    before: A::Before,
    start: Time,
    run: Run,
    replace: bool,
    stage: Stage,
    times: Value,
}
impl<A: Action> Ran<'_, A> {
    /// Store it, unless its inputs changed.
    fn publish(self) {
        let (services, action) = (self.services, self.action);
        let (began, mut times) = (Instant::now(), self.times.clone());
        let (cost, replace) = (self.run.cost.clone(), self.replace);
        let stored = self.store();
        let good = stored.is_ok();
        let what = match stored {
            Ok(key) => {
                times["key"] = json!(key.hash);
                times["upload_ms"] = json!(ms(began));
                "published"
            }
            Err(e) => {
                times["reason"] = json!(format!("{e:#}"));
                "local"
            }
        };
        tell(services, action, what, times);
        // Not after a run that read something it did not report: whoever went on from it
        // would not notice a change there either.
        if let (true, Some(cost)) = (good, cost) {
            action.keep(&cost, replace);
        }
    }
    fn store(self) -> Result<Blob> {
        let (action, stores, stage) = (self.action, &self.services.stores, &self.stage);
        let (services, out) = (self.services, action.out());
        // At once, if a compile that starts soon needs the digests.
        if action.read_by_compiles() {
            stage.teach(&services.digests, out)?;
        }
        let (selector, before, start) = (&self.selector, self.before, self.start);
        let (reads, key) = when_idle(|| {
            if !action.read_by_compiles() {
                stage.teach(&services.digests, out)?;
            }
            let reads = action.reads(&self.run, stage)?;
            // Read the inputs before looking for changes, so that none is missed.
            let key = action.key(selector, &reads)?;
            action.unchanged(before, start, &reads)?;
            ensure!(action.selector()? == *selector, "an input changed");
            anyhow::Ok((reads, key))
        })?;
        let _turn = stores.turn(&key);
        fs::write(stage.join(A::LIST), serde_json::to_vec(&reads)?)?;
        let streams = (self.run.stdout, self.run.stderr);
        // Asks again which there are: the lookup may have found one that does not answer.
        let send =
            async |db: &Store| publish(action, db, &self.selector, &key, stage, &streams).await;
        stores.everywhere(send, |tier, e| failed(self.services, action, tier, e))?;
        Ok(key)
    }
}
fn lookup<'a, A: Action>(
    services: &'a Services,
    action: &'a A,
    selector: &Blob,
    began: Instant,
) -> Option<(Streams, Option<Copied<'a, A>>)> {
    let tiers = services.stores.tiers();
    for (i, tier) in tiers.iter().enumerate() {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            let stage = Stage::beside(action.out())?;
            let dir = stage.dir();
            let list = [A::LIST.into()];
            if within(LOOKUP, db.restore(selector, &list, |_| false, dir))
                .await?
                .is_none()
            {
                return Ok(None);
            }
            let reads = serde_json::from_slice(&fs::read(dir.join(A::LIST))?)?;
            // A listed file may simply be gone now.
            let Ok(key) = action.key(selector, &reads) else {
                return Ok(None);
            };
            let hit = db.restore(&key, action.names(), |n| action.may_add(n), dir);
            let Some((streams, files)) = within(TRANSFER, hit).await? else {
                return Ok(None);
            };
            let copy = (i > 0).then(|| -> Result<_> {
                let mut held = Stage::new()?;
                fs::copy(dir.join(A::LIST), held.join(A::LIST))?;
                for (n, b) in &files {
                    held.hold(n, &dir.join(n))?;
                    held.know(n, b);
                }
                Ok(Copied {
                    services,
                    action,
                    selector: selector.clone(),
                    key: key.clone(),
                    streams: streams.clone(),
                    stage: held,
                })
            });
            let copy = copy.and_then(Result::ok);
            let _ = db.used(&key);
            let put = |(n, _): &(String, _)| fs::metadata(dir.join(n));
            let put = files.iter().map(put).collect::<io::Result<Vec<_>>>()?;
            action.install(dir, &reads, &files)?;
            if action.read_by_compiles() {
                // Nobody else writes to these files while Cargo waits for them.
                for ((n, b), m) in files.iter().zip(&put) {
                    let _ = services.digests.learn(&action.out().join(n), m, b);
                }
            }
            Ok(Some((key, streams, copy)))
        });
        match found {
            Ok(Some((key, streams, copy))) => {
                let more = json!({"tier":tier.name,"key":key.hash,"ms":ms(began)});
                tell(services, action, "hit", more);
                return Some((streams, copy));
            }
            Ok(None) => tell(services, action, "miss", json!({"tier":tier.name})),
            Err(e) => failed(services, action, tier, &e),
        }
    }
    None
}
/// The result first, then the list that leads to it. Incremental compiles of the same
/// source can differ in some bytes: a result that is there and whole stays, so that
/// what was built on it keeps its keys.
async fn publish<A: Action>(
    action: &A,
    db: &Store,
    selector: &Blob,
    key: &Blob,
    stage: &Stage,
    streams: &Streams,
) -> Result<()> {
    db.file(&action.group()?, key, selector, 0)?;
    if !db.whole(key).await.unwrap_or(false) {
        let added = stage.names()?.into_iter().filter(|n| action.may_add(n));
        let names: Vec<_> = action.names().iter().cloned().chain(added).collect();
        db.publish(key, &names, stage, streams).await?;
    }
    let list = [A::LIST.into()];
    db.publish(selector, &list, stage, &Streams::default())
        .await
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
fn failed<A: Action>(services: &Services, action: &A, tier: &Tier, e: &anyhow::Error) {
    services.stores.failed(tier, e);
    let (tier, reason) = (tier.name, format!("{e:#}"));
    let text = format!("{tier} store problem, compiling instead: {reason}");
    services.events.say(action.request(), &text);
    let mut event = action.event("");
    event["phase"] = json!("library_store_error");
    event["tier"] = json!(tier);
    event["reason"] = json!(reason);
    services.events.note(action.request(), event);
}
