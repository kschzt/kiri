//! rustc's incremental state as one more output of a compile. rustc works in the folder
//! Cargo gave it. A folder that is empty is filled from the store before a compile, and
//! after a compile the state is stored for others, unless a stored one is nearly as good.
//!
//! State never decides what a compile makes: rustc compares it with the present sources. But
//! it saves much more if it comes from similar ones. One new type that implements a common
//! trait, and rustc checks most of the crate again. So the state of another branch can be
//! worth little, while that of a parent saves most of the time. A few are kept for each
//! command, and a compile gets the one with the fewest changed files.
use super::{
    executor::{when_idle, Cost, Request},
    kinds::archive,
    pieces,
    queue::Step,
    services::Services,
    stage::Stage,
    store::{Member, Missing, Store, Stored, Streams, Tier},
};
use crate::{
    remote::Unreachable,
    worker::digest::{each, key},
    Blob,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    future::Future,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    pin::pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

pub const LIST: &str = "state.json";
const GONE: &str = "part of it is gone";
const NOWHERE: &str = "no store has it";
const THERE: &str = "already in the target";
/// How much state a machine loads in a second. Only the order of magnitude matters.
const LOAD: u64 = 300 << 20;
/// How long a store takes to answer all that a load asks. A guess: with a store on the same
/// machine small states took 10 to 230 ms to load, and one far away was not measured.
const ASK: Duration = Duration::from_millis(250);
/// How many states a store keeps for each command. More would be nearer still where many
/// branches are built at the same time, but each takes room, and a load asks for all of them.
const KEPT: u64 = 16;
/// How often a load looks at how fast it is.
const LOOK: Duration = Duration::from_millis(10);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Place {
    /// rustc's folder for this crate, inside the one Cargo named.
    folder: String,
    /// The newest finished session in it.
    session: String,
    /// An archive of its files, in packed pieces.
    pieces: Vec<Blob>,
    /// Of the archive.
    size: u64,
    /// The longest compile since the crate was last compiled without state, so usually that
    /// one. Loading saves about this, however quick the compile was that left the state.
    ms: u64,
    /// When it was stored, in seconds since 1970.
    time: u64,
    /// The sources that the compile read, and those of its libraries.
    read: Files,
}
/// Files and what was in them.
pub type Files = BTreeMap<PathBuf, Blob>;
impl Place {
    /// How many of its files are different or gone in `now`. A new file shows in the one that
    /// names it.
    fn changed(&self, now: &Files) -> usize {
        let changed = |(p, then): &(&PathBuf, &Blob)| now.get(*p) != Some(then);
        self.read.iter().filter(changed).count()
    }
    fn packed(&self) -> u64 {
        self.pieces.iter().map(|b| b.size).sum()
    }
}
/// How many milliseconds a compile that read `all` files must have taken at least for its state
/// to be worth storing, if the nearest one has so many `changed`, and a compile takes so long
/// `without`. None: however long it took.
/// Many are half the square root: 1 of 4, 5 of 100, 15 of 900. With a fixed part of the files,
/// large crates would hardly ever store any. But one file that is used everywhere can cost as
/// much, and the next compile from the old state would pay for it again. So it is also worth it
/// if the old one left more than a third of the work. Some crates take that long after every
/// edit, whatever the state, and only a compile that was much longer than the `quickest` tells.
fn least(changed: usize, all: usize, without: u64, quickest: Option<u64>) -> Option<u64> {
    let much = (without / 3).max(quickest.map_or(0, |q| 3 * q / 2)) + 1;
    let many = 4 * changed * changed >= all;
    (changed > 0).then_some(if many { 0 } else { much })
}
/// The list and `n` pieces.
fn names(n: usize) -> Vec<String> {
    let pieces = (0..n).map(piece);
    [LIST.to_owned()].into_iter().chain(pieces).collect()
}
/// A store keeps files with such names as they are.
pub fn piece(n: usize) -> String {
    format!("{n}.zst")
}
/// Make rustc's `folder` with one finished session, whose archive is in these pieces. For
/// `complete` see `load`.
fn unpacked(
    folder: &Path,
    session: &str,
    pieces: Vec<PathBuf>,
    complete: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let lock = lock(session).context("session")?;
    let to = folder.join(session);
    fs::create_dir_all(&to)?;
    pieces::unpack(pieces, |r| archive::read(r, &to))?;
    complete(&to)?;
    File::create(folder.join(lock))?;
    Ok(())
}
/// Those of finished compiles, and those that a compile is working on.
fn sessions(folder: &Path) -> Vec<String> {
    let names = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut found: Vec<_> = names
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("s-"))
        .collect();
    // The name starts with the time, in base 36 and always of the same length.
    found.sort();
    found
}
/// The session that the holder of `lock` finished, if no compile has started since. A later
/// one can write into the files of this one, and its result may not be one to go on from.
fn latest(folder: &Path, lock: &Path) -> Result<String> {
    let last = sessions(folder).pop().context("no session")?;
    let own = self::lock(&last).is_some_and(|l| lock.file_name() == Some(l.as_ref()));
    ensure!(
        own && !last.ends_with("-working"),
        "a later compile started"
    );
    Ok(last)
}
/// `s-TIME-RANDOM-HASH` is locked through `s-TIME-RANDOM.lock`, which must exist.
fn lock(session: &str) -> Option<String> {
    Some(format!("{}.lock", session.rsplit_once('-')?.0))
}
fn plain(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains('/')
}
/// Why a compile was given no state.
pub struct Without {
    event: Value,
    /// The folders in which rustc may find some of its own.
    there: Vec<String>,
}
/// Before a compile: if a store has state for `command` and rustc has none, put some in
/// place, the one with the fewest changed files. Returns the folder that was filled, and the
/// slot that the state came from. If there is none although it was looked for, `without` gets
/// the reason. `complete` gets the session before rustc can find it, and adds what belongs to
/// it elsewhere.
pub fn load(
    services: &Services,
    request: &Request,
    command: &Blob,
    root: &Path,
    without: &OnceLock<Without>,
    same_compiler: impl Fn() -> bool,
    complete: impl Fn(&Path) -> Result<()>,
) -> Option<(PathBuf, Blob)> {
    // rustc deletes a session that did not finish.
    let finished = |s: &String| !s.ends_with("-working");
    let used = |folder: &str| sessions(&root.join(folder)).iter().any(finished);
    // Only the entry names the folder. After an edit there is no need to ask for it again.
    let known = recall(services, command);
    let quickest = known.as_ref().and_then(|k| k.quickest);
    if known.is_some_and(|k| used(&k.folder) || k.ms > 0 && quick(k.ms, 0)) {
        return None;
    }
    // rustc itself only compares its version, and two builds of one can have the same.
    if !same_compiler() {
        return None;
    }
    let began = Instant::now();
    let passed = || began.elapsed().as_millis() as u64;
    let mut missing = match services.stores.down() {
        true => json!({"reason":"a store does not answer"}),
        false => json!({"reason":NOWHERE}),
    };
    // The best of each store. If two are as good, the nearer store comes first.
    let mut best = Vec::new();
    for tier in services.stores.tiers() {
        let listed = services.stores.block_on(async {
            let db = tier.open().await?;
            db.answer(listed(services, &db, command), || None).await
        });
        match listed {
            Ok(there) => best.extend(nearest(services, there).map(|(n, slot)| (n, tier, slot))),
            Err(e) => {
                services.stores.failed(tier, &e);
                missing = json!({"tier":tier.name,"reason":format!("{e:#}")});
            }
        }
    }
    best.sort_by_key(|(changed, ..)| *changed);
    for (changed, tier, Slot { key, list, place }) in best {
        let filled = services.stores.block_on(async {
            let db = tier.open().await?;
            ensure!(
                plain(&place.folder) && plain(&place.session),
                "damaged entry"
            );
            if used(&place.folder) {
                remember(services, command, &Known::of(&place, quickest));
                return Ok(None);
            }
            let _ = fs::create_dir_all(root);
            let stage = Stage::beside(&root.join("x"))?;
            let dir = stage.dir();
            let names = names(place.pieces.len());
            let files = db.restore(&key, &names, |_| false, dir, None);
            let without = Duration::from_millis(place.ms);
            let files = worthwhile(files, dir, place.packed(), without);
            let files = db.unless_silent(files).await?;
            let (_, files) = files.ok().context(GONE)?;
            ensure!(files[0].1 == list, "replaced meanwhile");
            let made = dir.join(&place.folder);
            let files = names[1..].iter().map(|n| dir.join(n)).collect();
            unpacked(&made, &place.session, files, &complete)?;
            // Empty, if it is there. This fails if another compile was quicker.
            let folder = root.join(&place.folder);
            let _ = fs::remove_dir(&folder);
            fs::rename(made, &folder)?;
            remember(services, command, &Known::of(&place, quickest));
            let _ = db.used(&key);
            Ok(Some(folder))
        });
        match filled {
            Ok(None) => return None,
            Ok(Some(folder)) => {
                let age = seconds().saturating_sub(place.time);
                let event = json!({"phase":"state_loaded","tier":tier.name,"ms":passed(),"bytes":place.size,"packed_bytes":place.packed(),"age_s":age,"changed_files":changed,"files":place.read.len()});
                note(services, request, command, event);
                return Some((folder, key));
            }
            Err(e) => {
                services.stores.failed(tier, &e);
                missing = json!({"tier":tier.name,"reason":format!("{e:#}")});
            }
        }
    }
    // The last store that has it or did not answer.
    missing["phase"] = json!("state_not_loaded");
    missing["ms"] = json!(passed());
    missing["key"] = short(command);
    // Which folder belongs to this command shows only when rustc locks it. The name begins
    // with that of the crate.
    let name = request.operand("--crate-name").unwrap_or_default();
    let name = format!("{}-", name.to_string_lossy());
    let all = fs::read_dir(root).into_iter().flatten().flatten();
    let all = all.filter_map(|e| e.file_name().into_string().ok());
    let there = all.filter(|n| n.starts_with(&name) && used(n)).collect();
    let _ = without.set(Without {
        event: missing,
        there,
    });
    // This compile is one without state.
    remember(services, command, &Known::default());
    None
}
/// After a compile: one event that tells why it had no state from a store. That of a quick
/// compile is never stored, which is only known now, so it is not missing.
pub fn went_without(services: &Services, request: &Request, why: &Without, cost: &Cost) {
    let mut event = why.event.clone();
    if event["reason"] == NOWHERE {
        if quick(cost.elapsed.as_millis() as u64, 0) {
            return;
        }
        let folder = cost.lock.as_deref().and_then(Path::parent);
        let folder = folder.and_then(|f| name(f).ok());
        if folder.is_some_and(|f| why.there.contains(&f)) {
            event["reason"] = json!(THERE);
        }
    }
    services.events.note(request, event);
}
/// Wait for `files`, which put `size` bytes into `dir`, unless the rest would take longer than
/// half of a compile `without` them. Other loads may share the store's connection and be done
/// soon, so this goes by what arrives now, and says nothing about the next load.
/// While it gets nothing, it may be waiting for its turn, and that can be worth more time.
async fn worthwhile<T>(
    files: impl Future<Output = Result<T>>,
    dir: &Path,
    size: u64,
    without: Duration,
) -> Result<T> {
    let mut files = pin!(files);
    let other = arrived(dir);
    let began = tokio::time::Instant::now();
    let mut seen = VecDeque::from([(began, 0)]);
    loop {
        if let Ok(done) = timeout(LOOK, &mut files).await {
            return done;
        }
        let now = tokio::time::Instant::now();
        // A file that gets its name just now can be missing from the list.
        let have = arrived(dir)
            .saturating_sub(other)
            .max(seen[seen.len() - 1].1);
        if have == 0 {
            // How long the store takes to answer is not its speed.
            ensure!(now - began < without / 4, "the store takes long to answer");
            seen[0].0 = now;
            continue;
        }
        // The speed of the last quarter, so that a short pause does not count for much.
        seen.push_back((now, have));
        while now - seen[1].0 > without / 4 {
            seen.pop_front();
        }
        let (time, came) = (now - seen[0].0, have - seen[0].1);
        if time < without / 20 {
            continue;
        }
        let rest = time.as_secs_f64() * size.saturating_sub(have) as f64 / came as f64;
        is_worth(rest, without)?;
    }
}
/// Loading may take half of a compile `without` state. In seconds.
fn is_worth(load: f64, without: Duration) -> Result<()> {
    let without = without.as_secs_f64();
    ensure!(
        load.is_nan() || load <= without / 2.0,
        "loading would take {load:.1} s, and a compile without state {without:.1} s"
    );
    Ok(())
}
/// Nobody is made to wait for what is not worth fetching back: an error if the build `waits`
/// until these bytes are stored. But one that takes the place of a state over which rustc
/// `crashed` is for all who would load that. `ms`: see `Place`.
fn wanted(
    waits: bool,
    crashed: Option<&Blob>,
    speed: Option<f64>,
    packed: u64,
    ms: u64,
) -> Result<()> {
    match speed.filter(|_| waits && crashed.is_none()) {
        Some(speed) => is_worth(packed as f64 / speed, Duration::from_millis(ms)),
        None => Ok(()),
    }
}
/// The size of the files in `dir`, finished or not.
fn arrived(dir: &Path) -> u64 {
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    let files = files.filter_map(|e| e.metadata().ok());
    files.filter(|m| m.is_file()).map(|m| m.len()).sum()
}
/// Without state a compile is about as quick as loading `size` bytes, which may take half
/// of its time.
fn quick(ms: u64, size: u64) -> bool {
    Duration::from_millis(ms) < 2 * (ASK + Duration::from_millis(size * 1000 / LOAD))
}
/// Since 1970.
fn seconds() -> u64 {
    let passed = SystemTime::now().duration_since(UNIX_EPOCH);
    passed.unwrap_or_default().as_secs()
}
/// What this machine remembers of the state for a command.
#[derive(Default, Serialize, Deserialize)]
struct Known {
    /// rustc's folder, or nothing while there is no state.
    folder: String,
    /// `Place::ms`
    ms: u64,
    /// The quickest compile here, with state or without.
    #[serde(default)]
    quickest: Option<u64>,
}
impl Known {
    fn of(place: &Place, quickest: Option<u64>) -> Self {
        Self {
            folder: place.folder.clone(),
            ms: place.ms,
            quickest,
        }
    }
}
fn known(command: &Blob) -> (&'static str, &Blob) {
    ("state/known/3", command)
}
fn recall(services: &Services, command: &Blob) -> Option<Known> {
    services.digests.recall(&known(command))
}
fn remember(services: &Services, command: &Blob, now: &Known) {
    services.digests.remember(&known(command), now);
}
/// One of the places for state of a command in a store. Each is an entry of its own, so of two
/// machines that store at the same time one may win, but nothing is ever mixed.
#[derive(Clone)]
struct Slot {
    key: Blob,
    /// `place` as it is stored.
    list: Blob,
    place: Place,
}
fn slots(command: &Blob) -> Result<Vec<Blob>> {
    let slot = |n| key(&("kiri/state/slot/1", command, n));
    (0..KEPT).map(slot).collect()
}
/// What `db` has in each slot of `command`. A damaged one spoils only itself.
async fn listed(services: &Services, db: &Store, command: &Blob) -> Result<Vec<Option<Slot>>> {
    let read = async |key: Blob| {
        let texts = db.texts(std::slice::from_ref(&key), services.space.dir());
        let list = match texts.await?.pop() {
            Some(Ok(list)) => list,
            Some(Err(Missing::Part)) => bail!(GONE),
            Some(Err(Missing::All)) | None => return Ok(None),
        };
        let place = serde_json::from_slice(&list)?;
        let list = Blob::bytes(&list);
        Ok(Some(Slot { key, list, place }))
    };
    let found = join_all(slots(command)?.into_iter().map(read)).await;
    // Only of interest if there is nothing else.
    if found.iter().any(|s| matches!(s, Ok(Some(_)))) {
        return Ok(found.into_iter().map(|s| s.ok().flatten()).collect());
    }
    found.into_iter().collect()
}
/// The state with the fewest changed files, and how many. The newest of those.
fn nearest(services: &Services, there: Vec<Option<Slot>>) -> Option<(usize, Slot)> {
    let there: Vec<_> = there.into_iter().flatten().collect();
    let files = there.iter().flat_map(|s| s.place.read.keys());
    let now = each(files, |p| Ok(services.digests.of(p).ok())).ok()?;
    let now = now.into_iter().filter_map(|(p, b)| Some((p.clone(), b?)));
    let now: Files = now.collect();
    let counted = there.into_iter().map(|s| (s.place.changed(&now), s));
    counted.min_by_key(|(changed, s)| (*changed, Reverse(s.place.time)))
}
/// What is in each slot of `command` in the farthest store that answers, which other machines
/// share. Only what a load could use.
fn stored(services: &Services, command: &Blob) -> Result<Vec<Option<Place>>> {
    let places = |tier: &Arc<Tier>| {
        let there = services.stores.block_on(async {
            let db = tier.open().await?;
            db.answer(
                async {
                    let whole = async |s: Option<Slot>| {
                        let s = s?;
                        let there = db.whole(std::slice::from_ref(&s.key), services.space.dir());
                        there.await.ok()?.pop()?.map(|_| s.place)
                    };
                    let there = listed(services, &db, command).await?;
                    Ok(join_all(there.into_iter().map(whole)).await)
                },
                || None,
            )
            .await
        });
        match there {
            Ok(places) => Some(places),
            // It would not take state either.
            Err(e) if e.is::<Unreachable>() => None,
            // What is damaged is stored again.
            Err(_) => Some((0..KEPT).map(|_| None).collect()),
        }
    };
    let last = services
        .stores
        .tiers()
        .into_iter()
        .filter_map(places)
        .last();
    last.context("no store answers")
}
/// The commands whose stored results this build has used.
#[derive(Default)]
pub struct Used(Mutex<Commands>);
#[derive(Default)]
struct Commands {
    all: BTreeSet<Blob>,
    /// Not enough yet for a round of questions.
    waiting: Vec<Blob>,
    /// How many rounds have no answer yet.
    asking: usize,
    /// Of how many the server has all state.
    whole: usize,
}
impl Used {
    /// How many rounds of questions have no answer yet.
    pub fn asking(&self) -> usize {
        self.0.lock().unwrap().asking
    }
    /// How many commands, and of how many of them the server has state.
    pub fn count(&self) -> (usize, usize) {
        let c = self.0.lock().unwrap();
        (c.all.len(), c.whole)
    }
}
/// How many commands one round of questions is about.
const ROUND: usize = 64;
/// The server's result was used, so the state for the same `command` counts as used too.
/// Otherwise a server that is full would drop it while nobody edits the crate, and the next
/// edit would be compiled without. Nobody waits for this, except the end of a build in CI.
pub fn used(services: &'static Services, command: Blob) {
    let full = {
        let mut c = services.used.0.lock().unwrap();
        if c.all.insert(command.clone()) {
            c.waiting.push(command);
        }
        c.waiting.len() == ROUND
    };
    if full {
        ask_for_states(services);
    }
}
/// Ask for those that wait. When the build has ended, no more will come.
pub fn ask_for_states(services: &'static Services) {
    let mut c = services.used.0.lock().unwrap();
    let round = std::mem::take(&mut c.waiting);
    if !round.is_empty() {
        c.asking += 1;
        let renew = move |_| {
            let whole = renew(services, &round);
            let mut c = services.used.0.lock().unwrap();
            c.asking -= 1;
            c.whole += whole;
        };
        services.queue.add(Step::State, None, renew);
    }
}
/// For how many of these commands the server has a whole state.
fn renew(services: &Services, commands: &[Blob]) -> usize {
    let Some(tier) = services.stores.server() else {
        return 0;
    };
    let ask = |some: &[Blob]| {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            let slots = some.iter().map(slots).collect::<Result<Vec<_>>>()?.concat();
            db.answer(db.whole(&slots, services.space.dir()), || None)
                .await
        });
        let found = found
            .inspect_err(|e| services.stores.failed(tier, e))
            .ok()?;
        let one = |slots: &&[Option<Stored>]| slots.iter().any(Option::is_some);
        Some(found.chunks(KEPT as usize).filter(one).count())
    };
    // A damaged entry spoils only its own answer.
    let alone = || commands.chunks(1).filter_map(ask).sum();
    ask(commands).unwrap_or_else(alone)
}
/// After a compile that `cost` tells about and that `read` these files. `crashed`: the slot of a
/// state that made it crash first, which has to go.
pub fn store(
    services: &Services,
    request: &Request,
    command: &Blob,
    read: &Result<Files>,
    cost: &Cost,
    crashed: Option<&Blob>,
) {
    let began = Instant::now();
    // Of the nearest state.
    let mut changed = None;
    let mut sent = || -> Result<Result<(u64, u64), &str>> {
        // Not seen if rustc was done in a moment.
        let lock = cost.lock.as_deref().context("rustc's lock was not seen")?;
        let folder = lock.parent().context("folder")?;
        // A compile that crashed over the state ran without.
        let before = recall(services, command).filter(|_| crashed.is_none());
        let mut known = before.unwrap_or_default();
        let took = cost.elapsed.as_millis() as u64;
        known.folder = name(folder)?;
        known.ms = known.ms.max(took);
        // On a busy machine a compile can stand still for longer than it works, and no state
        // saves it that. With several threads it works for longer than it takes.
        let took = took.min(cost.cpu.as_millis() as u64);
        let quickest = known.quickest;
        known.quickest = Some(quickest.map_or(took, |q| q.min(took)));
        // Also if nothing is stored: the next compile need not ask then.
        remember(services, command, &known);
        let session = latest(folder, lock)?;
        let from = folder.join(&session);
        let size = arrived(&from);
        if crashed.is_none() && quick(known.ms, size) {
            return Ok(Err("compiling without state is about as quick"));
        }
        let keys = slots(command)?;
        let read = read.as_ref().map_err(|e| anyhow!("{e:#}"))?;
        let there = stored(services, command)?;
        let slots = there.iter().enumerate();
        let near = slots.filter_map(|(i, p)| Some((p.as_ref()?.changed(read), i)));
        let near = near.min();
        changed = near.map(|(n, _)| n);
        let better = |n, i: usize| {
            let without = there[i].as_ref().map_or(0, |p| p.ms);
            least(n, read.len(), without, quickest).is_some_and(|l| took >= l)
        };
        let slot = match (crashed, near) {
            (Some(slot), _) => slot,
            (None, Some((n, i))) if !better(n, i) => {
                let used = async |db: &Store| db.used(&keys[i]);
                let _ = services.stores.everywhere(used, |_, _| ());
                return Ok(Err("a stored state is nearly as good"));
            }
            _ => free(&there, &keys)?,
        };
        let stage = Stage::new(&services.space)?;
        stage.take(size)?;
        let (_files, names) = when_idle(|| {
            // Not in the build's folders: someone may be deleting them.
            let files = pieces::pack(services.space.dir(), |w| archive::write(&from, w))?;
            latest(folder, lock)?;
            let names = names(files.len());
            for (n, f) in names[1..].iter().zip(&files) {
                symlink(f.path(), stage.join(n))?;
                stage.read(n, |f| Blob::read(f))?;
            }
            anyhow::Ok((files, names))
        })?;
        let pieces = names[1..].iter().map(|n| Ok(stage.describe(n)?.0));
        let place = Place {
            folder: name(folder)?,
            session,
            pieces: pieces.collect::<Result<_>>()?,
            size,
            ms: known.ms,
            time: seconds(),
            read: read.clone(),
        };
        fs::write(stage.join(LIST), serde_json::to_vec(&place)?)?;
        let files = stage.items(&names)?;
        let send = async |db: &Store| {
            wanted(
                services.waits,
                crashed,
                db.speed(),
                place.packed(),
                known.ms,
            )?;
            let none = Streams::default();
            db.publish(slot, &files, &none, None, stage.dir()).await?;
            db.file(command, slot, slot, 1)
        };
        services.stores.everywhere(send, |_, _| ())?;
        remember(services, command, &Known::of(&place, known.quickest));
        Ok(Ok((size, place.packed())))
    };
    let mut event = match sent() {
        Ok(Ok((bytes, packed))) => {
            json!({"phase":"state_stored","bytes":bytes,"packed_bytes":packed})
        }
        Ok(Err(reason)) => json!({"phase":"state_not_stored","reason":reason}),
        Err(e) => json!({"phase":"state_not_stored","reason":format!("{e:#}")}),
    };
    if let Some(changed) = changed {
        event["changed_files"] = json!(changed);
    }
    event["files"] = json!(read.as_ref().ok().map(Files::len));
    event["ms"] = json!(began.elapsed().as_millis() as u64);
    event["compile_cpu_ms"] = json!(cost.cpu.as_millis() as u64);
    event["compile_ms"] = json!(cost.elapsed.as_millis() as u64);
    note(services, request, command, event);
}
/// An empty slot, or the oldest.
fn free<'k>(there: &[Option<Place>], keys: &'k [Blob]) -> Result<&'k Blob> {
    let all = there.iter().zip(keys);
    let oldest = all.min_by_key(|(p, _)| p.as_ref().map(|p| p.time));
    Ok(oldest.context("no slot")?.1)
}

/// What a compile on a worker begins with, and when it leaves state of its own. The worker takes
/// it from the store and puts it there, so none of it comes here.
#[derive(Clone)]
pub struct Plan {
    /// The nearest one, and how many of its files are different.
    from: Option<(usize, Box<Slot>)>,
    /// The slot of the one that made it crash.
    crashed: Option<Blob>,
    /// See `least`.
    least: Option<u64>,
    /// See `Place::ms`.
    ms: u64,
}
/// What such a compile left.
pub struct Left {
    took: u64,
    /// `Place` as the worker wrote it, and the pieces.
    state: Option<(Vec<u8>, Vec<Blob>)>,
    /// See `Plan::crashed`.
    crashed: Option<Blob>,
}
impl Plan {
    /// None if state would save nothing, or there is no server.
    pub fn new(services: &Services, command: &Blob) -> Option<Self> {
        let known: Known = services
            .digests
            .recall(&known_there(command))
            .unwrap_or_default();
        if known.ms > 0 && quick(known.ms, 0) {
            return None;
        }
        let tier = services.stores.server()?;
        let nearest = services.stores.block_on(async {
            let db = tier.open().await?;
            db.answer(
                async {
                    let there = listed(services, &db, command).await;
                    let near = there.ok().and_then(|there| nearest(services, there));
                    let Some((changed, slot)) = near else {
                        return Ok(None);
                    };
                    let whole = db.has(&slot.place.pieces.iter().cloned().collect()).await?;
                    Ok(whole.then_some((changed, Box::new(slot))))
                },
                || None,
            )
            .await
        });
        let from = nearest
            .inspect_err(|e| services.stores.failed(tier, e))
            .ok()?;
        Some(Self {
            least: match &from {
                Some((n, s)) => least(*n, s.place.read.len(), s.place.ms, known.quickest),
                None => Some(0),
            },
            ms: from.as_ref().map_or(0, |(_, s)| s.place.ms).max(known.ms),
            from,
            crashed: None,
        })
    }
    /// It crashed: begin without, and keep what that leaves in place of the one that it began
    /// with. False: it had none.
    pub fn afresh(&mut self) -> bool {
        let Some((_, slot)) = self.from.take() else {
            return false;
        };
        (self.least, self.crashed) = (Some(0), Some(slot.key));
        true
    }
    pub fn pieces(&self) -> &[Blob] {
        self.from.as_ref().map_or(&[], |(_, s)| &s.place.pieces)
    }
    /// What `fill` gets on the worker, after rustc's folder and before the pieces.
    pub fn place(&self) -> Option<[&str; 2]> {
        let p = &self.from.as_ref()?.1.place;
        (plain(&p.folder) && plain(&p.session)).then_some([&p.folder, &p.session])
    }
    /// What `pack` gets there, after rustc's folder. None: it need not try.
    pub fn limits(&self) -> Option<[u64; 2]> {
        Some([self.least?, self.ms])
    }
    pub fn event(&self) -> Value {
        let from = self.from.as_ref();
        json!(from.map(|(changed, slot)| {
            let p = &slot.place;
            json!({"changed_files":changed,"files":p.read.len(),"bytes":p.size,"packed_bytes":p.packed(),"age_s":seconds().saturating_sub(p.time)})
        }))
    }
}
impl Left {
    /// `file`: the contents of LIST, if the worker wrote it. `pieces`: those that `there` are.
    pub fn new(
        took: Duration,
        list: Option<Vec<u8>>,
        there: impl Fn(&str) -> Option<Blob>,
        plan: Option<&Plan>,
    ) -> Self {
        let pieces = || (0..).map_while(|n| there(&piece(n))).collect();
        Self {
            took: took.as_millis() as u64,
            state: list.map(|list| (list, pieces())),
            crashed: plan.and_then(|p| p.crashed.clone()),
        }
    }
}
/// On the worker, before the compile: what `load` does here.
pub fn fill(
    root: &Path,
    folder: &str,
    session: &str,
    pieces: impl Iterator<Item = (PathBuf, Blob)>,
    complete: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    // If it fails or is killed, rustc finds nothing and begins without. Beside `root`, where `pack`
    // does not look.
    let part = root.with_extension("part");
    let pieces = Vec::from_iter(pieces);
    // Nobody else does this there, and rustc believes what it finds.
    each(&pieces, |(p, digest)| {
        ensure!(Blob::read(File::open(p)?)? == *digest, "damaged entry");
        Ok(())
    })?;
    let pieces = pieces.into_iter().map(|(p, _)| p).collect();
    unpacked(&part, session, pieces, complete)?;
    fs::create_dir_all(root)?;
    Ok(fs::rename(part, root.join(folder))?)
}
/// On the worker, after a compile that `took` so many milliseconds: put its state into `to`, if
/// it is worth it.
pub fn pack(root: &Path, to: &Path, took: u64, [least, ms]: [u64; 2]) -> Result<()> {
    let ms = ms.max(took);
    for e in fs::read_dir(root)? {
        // The compile is over, and nothing else has worked here.
        let folder = e?.path();
        let last = sessions(&folder).pop();
        let Some(session) = last.filter(|s| !s.ends_with("-working")) else {
            continue;
        };
        let from = folder.join(&session);
        let size = arrived(&from);
        if took < least || quick(ms, size) {
            continue;
        }
        let place = Place {
            folder: name(&folder)?,
            session,
            pieces: vec![],
            size,
            ms,
            time: 0,
            read: Files::new(),
        };
        let packed = pieces::pack(to, |w| archive::write(&from, w))?;
        for (n, p) in packed.into_iter().enumerate() {
            p.persist(to.join(piece(n)))?;
        }
        fs::write(to.join(LIST), serde_json::to_vec(&place)?)?;
    }
    Ok(())
}
/// After a compile on a worker that read these files.
pub fn store_there(
    services: &Services,
    request: &Request,
    command: &Blob,
    read: &Result<Files>,
    left: &Left,
) {
    let name = known_there(command);
    let mut known: Known = services.digests.recall(&name).unwrap_or_default();
    known.ms = known.ms.max(left.took);
    known.quickest = Some(known.quickest.map_or(left.took, |q| q.min(left.took)));
    services.digests.remember(&name, &known);
    let Some((list, pieces)) = &left.state else {
        return;
    };
    let began = Instant::now();
    let sent = || -> Result<(u64, u64)> {
        let read = read.as_ref().map_err(|e| anyhow!("{e:#}"))?;
        let mut place: Place = serde_json::from_slice(list)?;
        place.pieces.clone_from(pieces);
        place.time = seconds();
        place.read.clone_from(read);
        let (keys, there) = (slots(command)?, stored(services, command)?);
        let slot = match &left.crashed {
            Some(slot) => slot,
            None => free(&there, &keys)?,
        };
        let stage = Stage::new(&services.space)?;
        fs::write(stage.join(LIST), serde_json::to_vec(&place)?)?;
        let list = stage.items(&names(0))?;
        let more = (0..).zip(pieces).map(|(n, b)| Member::stored(piece(n), b));
        let more: Vec<_> = more.collect();
        let tier = services.stores.server().context("no server answers")?;
        let sent = services.stores.block_on(async {
            let db = tier.open().await?;
            let none = Streams::default();
            db.unless_silent(db.publish_with(slot, &list, more, &none, stage.dir()))
                .await
        });
        sent.inspect_err(|e| services.stores.failed(tier, e))?;
        Ok((place.size, place.packed()))
    };
    let mut event = match sent() {
        Ok((bytes, packed)) => {
            json!({"phase":"state_stored","bytes":bytes,"packed_bytes":packed})
        }
        Err(e) => json!({"phase":"state_not_stored","reason":format!("{e:#}")}),
    };
    event["remote"] = json!(true);
    event["files"] = json!(read.as_ref().ok().map(Files::len));
    event["ms"] = json!(began.elapsed().as_millis() as u64);
    event["compile_ms"] = json!(left.took);
    note(services, request, command, event);
}
/// Workers are not as fast as this machine.
fn known_there(command: &Blob) -> (&'static str, &Blob) {
    ("state/known-there/1", command)
}
fn note(services: &Services, request: &Request, command: &Blob, mut event: Value) {
    event["key"] = short(command);
    services.events.note(request, event);
}
/// Tells whether two builds mean the same state.
fn short(command: &Blob) -> Value {
    json!(&command.hash[..12])
}
fn name(p: &Path) -> Result<String> {
    let n = p.file_name().and_then(|n| n.to_str());
    Ok(n.context("folder name")?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{
        digest::Digests, events::Events, space::Space, stage::Item, store::Stores,
    };
    use std::future::pending;
    use tokio::time::sleep;

    const LONG: Duration = Duration::from_secs(400);

    fn place(read: Files, time: u64) -> Place {
        Place {
            folder: "folder".into(),
            session: "s".into(),
            pieces: Vec::new(),
            size: 0,
            ms: 4000,
            time,
            read,
        }
    }
    fn services(dir: &Path) -> Services {
        Services {
            digests: Digests::new(Some(dir.into())),
            stores: Stores::at(&format!("file://{}/store", dir.display())),
            events: Events::from_env(),
            queue: Default::default(),
            used: Default::default(),
            made: Default::default(),
            needed: Default::default(),
            sources: Default::default(),
            early: Default::default(),
            space: Space::new(dir).unwrap(),
            waits: false,
        }
    }
    #[test]
    fn state_is_stored_when_the_nearest_is_far_or_left_much_to_do() {
        let many = |all| (0..).find(|n| least(*n, all, 9, None) == Some(0)).unwrap();
        assert_eq!([1, 4, 5, 16, 100, 900].map(many), [1, 1, 2, 2, 5, 15]);
        assert_eq!(least(1, 900, 100, None), Some(34));
        assert_eq!(least(1, 900, 100, Some(40)), Some(61));
        // The next compile would start from the same sources with either.
        assert_eq!(least(0, 900, 100, None), None);
    }
    #[test]
    fn the_state_with_the_fewest_changed_files_is_nearest() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let services = services(&dir);
        let slot = |time, texts: [&str; 3]| {
            let files = texts.iter().zip(["a", "b", "gone"]);
            let read = files.map(|(t, n)| (dir.join(n), Blob::bytes(t.as_bytes())));
            let [key, list] = [Blob::bytes(b""), Blob::bytes(b"")];
            let place = place(read.collect(), time);
            Some(Slot { key, list, place })
        };
        fs::write(dir.join("a"), "1").unwrap();
        fs::write(dir.join("b"), "2").unwrap();
        let there = || vec![slot(4, ["0", "0", ""]), None, slot(1, ["1", "2", ""])];
        let of = |there| nearest(&services, there).map(|(n, s)| (n, s.place.time));
        assert_eq!(of(there()), Some((1, 1)));
        // The newer of two that are as good.
        let more = [slot(3, ["1", "2", "x"]), slot(2, ["1", "2", ""])];
        assert_eq!(of(there().into_iter().chain(more).collect()), Some((1, 3)));
        assert_eq!(of(vec![None]), None);
    }
    #[test]
    fn damaged_state_is_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let services = services(&dir);
        let command = Blob::bytes(b"command");
        let keys = slots(&command).unwrap();
        let text = serde_json::to_vec(&place(Files::new(), 0)).unwrap();
        let sent = services.stores.block_on(async {
            let db = services.stores.tiers()[0].open().await?;
            for (key, text) in [(&keys[1], &text[..]), (&keys[2], b"{"), (&keys[15], &text)] {
                let item = Item {
                    name: LIST.into(),
                    mode: 0o644,
                    contents: Blob::bytes(text),
                    path: dir.join(&key.hash),
                    pieces: vec![],
                };
                fs::write(&item.path, text).unwrap();
                let none = Streams::default();
                db.publish(key, &[item], &none, None, &dir).await?;
            }
            Ok(())
        });
        sent.unwrap();
        let kept = || -> Vec<_> {
            let there = stored(&services, &command).unwrap();
            (0..there.len()).filter(|i| there[*i].is_some()).collect()
        };
        assert_eq!(kept(), [1, 15]);
        // Now the entries themselves.
        for e in fs::read_dir(dir.join("store/entries")).unwrap() {
            fs::write(e.unwrap().path(), "{").unwrap();
        }
        assert!(kept().is_empty());
    }
    #[test]
    fn a_worker_packs_the_state_that_another_goes_on_from() {
        let dir = tempfile::tempdir().unwrap();
        let [from, out, to] = ["from", "out", "to"].map(|n| dir.path().join(n));
        let session = "s-abc-def-hash";
        fs::create_dir_all(from.join("a-1").join(session)).unwrap();
        fs::create_dir_all(from.join("b-2/s-abc-def-working")).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(from.join("a-1").join(session).join("dep-graph.bin"), "x").unwrap();
        let packed = |took, limits| {
            pack(&from, &out, took, limits).unwrap();
            out.join(LIST).exists()
        };
        assert!(!packed(5000, [6000, 0]) && !packed(10, [0, 0]) && packed(5000, [4000, 0]));
        let place: Place = serde_json::from_slice(&fs::read(out.join(LIST)).unwrap()).unwrap();
        assert_eq!((&*place.folder, &*place.session), ("a-1", session));
        assert_eq!((place.ms, place.size), (5000, 1));
        let packed = Blob::read(File::open(out.join(piece(0))).unwrap()).unwrap();
        let pieces = || [(out.join(piece(0)), packed.clone())].into_iter();
        fill(&to, &place.folder, &place.session, pieces(), |_| Ok(())).unwrap();
        assert!(to.join("a-1/s-abc-def.lock").exists());
        let there = fs::read(to.join("a-1").join(session).join("dep-graph.bin"));
        assert_eq!(there.unwrap(), b"x");
        // With damaged state rustc begins without.
        fs::write(out.join(piece(0)), "damaged").unwrap();
        let _ = fs::remove_dir_all(&to);
        assert!(fill(&to, &place.folder, &place.session, pieces(), |_| Ok(())).is_err());
        assert!(!to.join("a-1").exists());
    }
    #[test]
    fn state_of_a_quick_compile_is_not_worth_a_load() {
        assert!(quick(300, 0) && !quick(1000, 10 << 20));
        assert!(quick(3000, 400 << 20) && !quick(4000, 400 << 20));
    }

    #[test]
    fn a_load_may_take_half_of_a_compile() {
        let compile = Duration::from_secs(4);
        assert!(is_worth(2.0, compile).is_ok() && is_worth(2.1, compile).is_err());
        // Nothing is left, and nothing comes.
        assert!(is_worth(f64::NAN, compile).is_ok() && is_worth(f64::INFINITY, compile).is_err());
    }

    #[test]
    fn only_who_waits_leaves_out_state_and_never_what_replaces_a_broken_one() {
        let (slow, packed, ms) = (Some(1e6), 3_000_000, 4000);
        assert!(wanted(true, None, slow, packed, ms).is_err());
        assert!(wanted(true, Some(&Blob::bytes(b"slot")), slow, packed, ms).is_ok());
        assert!(wanted(true, None, Some(2e6), packed, ms).is_ok());
        assert!(wanted(true, None, None, packed, ms).is_ok());
        assert!(wanted(false, None, slow, packed, ms).is_ok());
    }
    #[tokio::test(start_paused = true)]
    async fn a_load_that_gets_nothing_waits_for_its_turn_but_not_for_long() {
        let (dir, began) = (tempfile::tempdir().unwrap(), tokio::time::Instant::now());
        let load = worthwhile(pending::<Result<()>>(), dir.path(), 9, LONG);
        load.await.unwrap_err();
        let waited = began.elapsed();
        assert!(waited >= LONG / 4 && waited < LONG / 3, "{waited:?}");
    }
    /// Get `size` bytes, so many in each tenth of a second.
    async fn arrives(size: u64, speed: impl Fn(u64) -> u64) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = File::create(dir.path().join("0"))?;
        let mut have = 0;
        let files = async {
            for i in 0.. {
                sleep(Duration::from_millis(100)).await;
                have += speed(i);
                file.set_len(have.min(size))?;
                if have >= size {
                    break;
                }
            }
            Ok(())
        };
        worthwhile(files, dir.path(), size, LONG).await
    }
    #[tokio::test(start_paused = true)]
    async fn a_load_goes_on_if_the_rest_is_worth_it() {
        // 190 s with this share of the line, and 250 s.
        assert!(arrives(1900, |_| 1).await.is_ok());
        assert!(arrives(2500, |_| 1).await.is_err());
        // Others are done soon, or there is a pause.
        assert!(arrives(9000, |i| if i < 100 { 5 } else { 50 })
            .await
            .is_ok());
        assert!(arrives(5000, |i| 5 * u64::from(!(300..450).contains(&i)))
            .await
            .is_ok());
        // The line fails in the middle.
        assert!(arrives(5000, |i| if i < 300 { 5 } else { 0 })
            .await
            .is_err());
    }
}
