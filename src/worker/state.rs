//! rustc's incremental state as one more output of a compile. rustc works in the folder
//! Cargo gave it. A folder that is empty is filled from the store before a compile, and
//! after a compile the state is stored for others, unless the stored one is new or nearly as
//! good.
//!
//! State never decides what a compile makes: rustc compares it with the present sources.
//! So one state is kept for each command, whatever sources it was made from.
use super::{
    executor::{when_idle, Cost, Request},
    kinds::archive,
    pieces,
    queue::Step,
    services::Services,
    stage::Stage,
    store::{within, Missing, Store, Streams, Tier, LOOKUP},
};
use crate::{remote::Unreachable, worker::digest::key, Blob};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    future::Future,
    os::unix::fs::{symlink, MetadataExt},
    path::{Path, PathBuf},
    pin::pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

const LIST: &str = "state.json";
const GONE: &str = "part of it is gone";
const NOWHERE: &str = "no store has it";
/// How much state a machine loads in a second. Only the order of magnitude matters.
const LOAD: u64 = 300 << 20;
/// How long a store takes to answer all that a load asks. A guess: with a store on the same
/// machine small states took 10 to 230 ms to load, and one far away was not measured.
const ASK: Duration = Duration::from_millis(250);
/// State stays in the store for so many seconds. After an edit in a base crate everything above
/// it has new state, and machines that build the same again and again would replace it each
/// time. What they write must not depend on how many they are. Much longer costs compiles:
/// after a large change each one repeats it until there is newer state. In ten commits of bevy
/// that all began with the first state, Clippy took 18 % longer.
const AGE: u64 = 600;
/// Older state is stored again when this part of the objects is new.
const PART: u64 = 4;
/// How often a load looks at how fast it is.
const LOOK: Duration = Duration::from_millis(10);

#[derive(Serialize, Deserialize)]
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
    /// A check has none.
    objects: Objects,
}
impl Place {
    /// Why it stays in the store, at `now`, when a compile has left `objects`.
    fn stays(&self, now: u64, objects: &Objects) -> Option<&'static str> {
        // The clock of the machine that stored it can be ahead.
        if now.abs_diff(self.time) < AGE {
            return Some("the stored state is new");
        }
        let all: u64 = objects.values().map(|o| o.0).sum();
        let new = objects
            .iter()
            .filter(|(n, o)| self.objects.get(*n) != Some(o));
        let near = new.map(|(_, o)| o.0).sum::<u64>() < all / PART;
        near.then_some("the stored state is nearly as good")
    }
    fn packed(&self) -> u64 {
        self.pieces.iter().map(|b| b.size).sum()
    }
}
/// What the pieces are called in a store, which keeps such files as they are.
fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{i}.zst")).collect()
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
/// Before a compile: if a store has state for `command` and rustc has none, put it in
/// place. Returns the folder that was filled. If there is none although it was looked for,
/// `without` gets the reason.
pub fn load(
    services: &Services,
    request: &Request,
    command: &Blob,
    root: &Path,
    without: &OnceLock<Value>,
) -> Option<PathBuf> {
    // rustc deletes a session that did not finish.
    let finished = |s: &String| !s.ends_with("-working");
    let used = |folder: &str| sessions(&root.join(folder)).iter().any(finished);
    // Only the entry names the folder. After an edit there is no need to ask for it again.
    let known = recall(services, command);
    if known.is_some_and(|k| used(&k.folder) || k.ms > 0 && quick(k.ms, 0)) {
        return None;
    }
    let began = Instant::now();
    let passed = || began.elapsed().as_millis() as u64;
    let mut missing = match services.stores.down() {
        true => json!({"reason":"a store does not answer"}),
        false => json!({"reason":NOWHERE}),
    };
    for tier in services.stores.tiers() {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            let texts = db.texts(std::slice::from_ref(command), services.space.dir());
            let place: Place = match within(LOOKUP, texts).await?.pop() {
                Some(Ok(list)) => serde_json::from_slice(&list)?,
                Some(Err(Missing::Part)) => bail!(GONE),
                Some(Err(Missing::All)) | None => return Ok(None),
            };
            let lock = lock(&place.session).context("session")?;
            ensure!(
                plain(&place.folder) && plain(&place.session),
                "damaged entry"
            );
            if used(&place.folder) {
                remember(services, command, &Known::of(&place));
                return Ok(Some(None));
            }
            let _ = fs::create_dir_all(root);
            let stage = Stage::beside(&root.join("x"))?;
            let dir = stage.dir();
            let entry = entry(command, &place)?;
            let names = names(place.pieces.len());
            let files = db.restore(&entry, &names, |_| false, dir);
            let without = Duration::from_millis(place.ms);
            let files = worthwhile(files, dir, place.packed(), without);
            let files = db.unless_silent(files).await?;
            ensure!(files.is_ok(), GONE);
            let made = dir.join(&place.folder);
            fs::create_dir_all(made.join(&place.session))?;
            let to = made.join(&place.session);
            let files = names.iter().map(|n| dir.join(n)).collect();
            pieces::unpack(files, |r| archive::read(r, &to))?;
            File::create(made.join(lock))?;
            // Empty, if it is there. This fails if another compile was quicker.
            let folder = root.join(&place.folder);
            let _ = fs::remove_dir(&folder);
            fs::rename(made, &folder)?;
            remember(services, command, &Known::of(&place));
            let _ = db.used(command);
            Ok(Some(Some((folder, place))))
        });
        match found {
            Ok(Some(None)) => return None,
            Ok(None) => (),
            Ok(Some(Some((folder, place)))) => {
                let age = seconds().saturating_sub(place.time);
                let event = json!({"phase":"state_loaded","tier":tier.name,"ms":passed(),"bytes":place.size,"packed_bytes":place.packed(),"age_s":age});
                note(services, request, command, event);
                return Some(folder);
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
    let _ = without.set(missing);
    // This compile is one without state.
    remember(services, command, &Known::default());
    None
}
/// After a compile that took `elapsed`: one event that tells why it had no state. That of a
/// quick compile is never stored, which is only known now, so it is not missing.
pub fn went_without(services: &Services, request: &Request, why: &Value, elapsed: Duration) {
    if why["reason"] != NOWHERE || !quick(elapsed.as_millis() as u64, 0) {
        services.events.note(request, why.clone());
    }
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
        ensure!(
            rest.is_nan() || rest <= without.as_secs_f64() / 2.0,
            "the rest would take {rest:.1} s, and a compile without state {:.1} s",
            without.as_secs_f64()
        );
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
/// The size and time of each object file. One that rustc uses again keeps both, and so does
/// one that was loaded, or came with a copy of the target. In whole seconds, since tar may
/// drop the rest.
type Objects = BTreeMap<String, (u64, i64)>;
/// The size of a session, and its objects.
fn listed(session: &Path) -> Result<(u64, Objects)> {
    let (mut size, mut objects) = (0, Objects::new());
    for e in fs::read_dir(session)? {
        let e = e?;
        let m = e.metadata()?;
        size += m.len();
        let name = e.file_name().into_string();
        if let Some(name) = name.ok().filter(|n| n.ends_with(".o")) {
            objects.insert(name, (m.len(), m.mtime()));
        }
    }
    Ok((size, objects))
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
}
impl Known {
    fn of(place: &Place) -> Self {
        Self {
            folder: place.folder.clone(),
            ms: place.ms,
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
/// For each of `commands`, its state if `db` has all that a load needs, list and pieces. After
/// this all of it counts as used.
async fn whole(services: &Services, db: &Store, commands: &[Blob]) -> Result<Vec<Option<Place>>> {
    let space = services.space.dir();
    // One that cannot be read is of no use to a load either.
    let read = |l: Result<Vec<u8>, _>| serde_json::from_slice(&l.ok()?).ok();
    let texts = db.texts(commands, space).await?;
    let mut places: Vec<Option<Place>> = texts.into_iter().map(read).collect();
    let listed = commands.iter().zip(&places);
    let entries = listed.filter_map(|(c, p)| Some(entry(c, p.as_ref()?)));
    let pieces = db
        .whole(&entries.collect::<Result<Vec<_>>>()?, space)
        .await?;
    for (place, there) in places.iter_mut().filter(|p| p.is_some()).zip(pieces) {
        place.take_if(|_| !there);
    }
    Ok(places)
}
/// The state for `command` in the farthest store that answers, which other machines share. If
/// a nearer one has it, this build has used it.
fn stored(services: &Services, command: &Blob) -> Option<Place> {
    let place = |tier: &Arc<Tier>| {
        let there = services.stores.block_on(async {
            let db = tier.open().await?;
            let _ = db.used(command);
            within(LOOKUP, whole(services, &db, std::slice::from_ref(command))).await
        });
        match there {
            Ok(mut places) => Some(places.pop().flatten()),
            // It would not take state either.
            Err(e) if e.is::<Unreachable>() => None,
            // What is damaged is stored again.
            Err(_) => Some(None),
        }
    };
    let tiers = services.stores.tiers();
    tiers.into_iter().filter_map(place).last().flatten()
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
/// For how many of these commands the server has all state.
fn renew(services: &Services, commands: &[Blob]) -> usize {
    let Some(tier) = services.stores.server() else {
        return 0;
    };
    let ask = |some: &[Blob]| {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            within(LOOKUP, whole(services, &db, some)).await
        });
        let found = found.inspect_err(|e| services.stores.failed(tier, e));
        found.ok().map(|w| w.iter().flatten().count())
    };
    // A damaged entry spoils only its own answer.
    let alone = || commands.chunks(1).filter_map(ask).sum();
    ask(commands).unwrap_or_else(alone)
}
fn entry(command: &Blob, place: &Place) -> Result<Blob> {
    key(&("kiri/state/files/1", command, place))
}
/// After a compile that `cost` tells about. `replace`: whatever is stored now has to go.
pub fn store(services: &Services, request: &Request, command: &Blob, cost: &Cost, replace: bool) {
    let began = Instant::now();
    let sent = || -> Result<Result<(u64, u64), &str>> {
        // Not seen if rustc was done in a moment.
        let lock = cost.lock.as_deref().context("rustc's lock was not seen")?;
        let folder = lock.parent().context("folder")?;
        // A compile that crashed over the state ran without.
        let before = recall(services, command).filter(|_| !replace);
        let mut known = before.unwrap_or_default();
        known.folder = name(folder)?;
        known.ms = known.ms.max(cost.elapsed.as_millis() as u64);
        // Also if nothing is stored: the next compile need not ask then.
        remember(services, command, &known);
        let session = latest(folder, lock)?;
        let from = folder.join(&session);
        let (size, objects) = listed(&from)?;
        if !replace && quick(known.ms, size) {
            return Ok(Err("compiling without state is about as quick"));
        }
        let there = stored(services, command).filter(|_| !replace);
        if let Some(why) = there.and_then(|p| p.stays(seconds(), &objects)) {
            return Ok(Err(why));
        }
        let stage = Stage::new(&services.space)?;
        stage.take(size)?;
        let (_files, names) = when_idle(|| {
            // Not in the build's folders: someone may be deleting them.
            let files = pieces::pack(services.space.dir(), |w| archive::write(&from, w))?;
            latest(folder, lock)?;
            let names = names(files.len());
            for (n, f) in names.iter().zip(&files) {
                symlink(f.path(), stage.join(n))?;
                stage.read(n, |f| Blob::read(f))?;
            }
            anyhow::Ok((files, names))
        })?;
        let pieces = names.iter().map(|n| Ok(stage.describe(n)?.0));
        let place = Place {
            folder: name(folder)?,
            session,
            pieces: pieces.collect::<Result<_>>()?,
            size,
            ms: known.ms,
            time: seconds(),
            objects,
        };
        fs::write(stage.join(LIST), serde_json::to_vec(&place)?)?;
        let entry = entry(command, &place)?;
        let none = Streams::default();
        let (files, list) = (stage.items(&names)?, stage.items(&[LIST.into()])?);
        let send = async |db: &Store| {
            db.publish(&entry, &files, &none, stage.dir()).await?;
            // Last: it leads to the files. Those it led to before belong to nothing now.
            db.publish(command, &list, &none, stage.dir()).await?;
            db.file(command, command, &entry, 1)
        };
        services.stores.everywhere(send, |_, _| ())?;
        remember(services, command, &Known::of(&place));
        Ok(Ok((size, place.packed())))
    };
    let mut event = match sent() {
        Ok(Ok((bytes, packed))) => {
            json!({"phase":"state_stored","bytes":bytes,"packed_bytes":packed})
        }
        Ok(Err(reason)) => json!({"phase":"state_not_stored","reason":reason}),
        Err(e) => json!({"phase":"state_not_stored","reason":format!("{e:#}")}),
    };
    event["ms"] = json!(began.elapsed().as_millis() as u64);
    event["compile_cpu_ms"] = json!(cost.cpu.as_millis() as u64);
    event["compile_ms"] = json!(cost.elapsed.as_millis() as u64);
    note(services, request, command, event);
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

    #[test]
    fn old_state_is_stored_again_when_a_quarter_is_new() {
        let objects = |n: i64, new: i64| -> Objects {
            let time = |i| if i < new { 2 } else { 1 };
            (0..n).map(|i| (format!("{i}.o"), (10, time(i)))).collect()
        };
        let place = |objects| Place {
            folder: "folder".into(),
            session: "s".into(),
            pieces: Vec::new(),
            size: 0,
            ms: 4000,
            time: 9 * AGE,
            objects,
        };
        let (build, check) = (place(objects(8, 0)), place(objects(0, 0)));
        let stays = |p: &Place, now, o: &Objects| p.stays(now, o).is_some();
        for now in [9 * AGE, 10 * AGE - 1, 9 * AGE - 60] {
            assert!(stays(&build, now, &objects(8, 8)) && stays(&check, now, &objects(0, 0)));
        }
        let old = |p, o| stays(p, 10 * AGE, &o);
        assert!(old(&build, objects(8, 0)) && old(&build, objects(8, 1)));
        assert!(!old(&build, objects(8, 2)) && !old(&build, objects(11, 0)));
        assert!(!old(&check, objects(0, 0)));
        // A clock that was wrong by far does not keep it for ever.
        assert!(!stays(&check, AGE, &objects(0, 0)));
    }
    #[test]
    fn damaged_state_is_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let services = Services {
            digests: Digests::new(Some(dir.clone())),
            stores: Stores::at(&format!("file://{}/store", dir.display())),
            events: Events::from_env(),
            queue: Default::default(),
            used: Default::default(),
            space: Space::new(&dir).unwrap(),
        };
        let [good, bad] = ["good", "bad"].map(|n| Blob::bytes(n.as_bytes()));
        let place = Place {
            folder: "folder".into(),
            session: "s".into(),
            pieces: Vec::new(),
            size: 0,
            ms: 0,
            time: 0,
            objects: Objects::new(),
        };
        let text = serde_json::to_vec(&place).unwrap();
        let pieces = super::entry(&good, &place).unwrap();
        let tiers = services.stores.tiers();
        let found = services.stores.block_on(async {
            let db = tiers[0].open().await?;
            for (key, text) in [(&good, &text[..]), (&bad, b"{"), (&pieces, b"")] {
                let item = Item {
                    name: LIST.into(),
                    mode: 0o644,
                    contents: Blob::bytes(text),
                    path: dir.join(&key.hash),
                };
                fs::write(&item.path, text)?;
                db.publish(key, &[item], &Streams::default(), &dir).await?;
            }
            whole(&services, &db, &[bad.clone(), good.clone()]).await
        });
        let found = found.unwrap();
        assert!(found[0].is_none() && found[1].is_some());
        let kept = |c| stored(&services, c).is_some();
        assert!(kept(&good) && !kept(&bad));
        // Now the entry itself.
        for e in fs::read_dir(dir.join("store/entries")).unwrap() {
            fs::write(e.unwrap().path(), "{").unwrap();
        }
        assert!(!kept(&good));
    }
    #[test]
    fn state_of_a_quick_compile_is_not_worth_a_load() {
        assert!(quick(300, 0) && !quick(1000, 10 << 20));
        assert!(quick(3000, 400 << 20) && !quick(4000, 400 << 20));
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
