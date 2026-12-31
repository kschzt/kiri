//! The hint: what the last build of this request used, fetched before its commands ask for it.
//!
//! It answers nothing. Each command makes its own key as always, and a hint only saves the way to
//! the store for what that key leads to. Without one, or with one that is old or wrong, a command
//! asks the store itself.
use super::{
    digest::each,
    services::Services,
    space::Taken,
    stage::Item,
    store::{Store, Stored, Tier, LOOKUP},
};
use crate::{
    remote::{within, Unreachable, MAX_BATCH, MOST, SMALL},
    Blob,
};
use anyhow::{ensure, Result};
use futures_util::future::{pending, select, try_join, Either, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::{sync::watch, task::JoinSet, time::timeout};

/// How many transfers a server gets at once, while the line has room for them.
const AT_ONCE: usize = 24;
/// It has none if a transfer takes longer. And a command that waits so long for something small
/// asks for it itself.
const SOON: Duration = Duration::from_secs(1);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hint {
    /// The digest of the record that each entry led to.
    entries: Vec<(Blob, Blob)>,
    /// Everything that was fetched or stored, in this order, and how often.
    contents: Vec<(Blob, usize)>,
}
impl Hint {
    /// Two builds of the same source ask in another order.
    fn same(&self, other: &Self) -> bool {
        let all = |h: &Self| BTreeSet::from_iter(h.contents.iter().map(|c| c.0.clone()));
        self.entries == other.entries && all(self) == all(other)
    }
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
    Blob::of(&("kiri/hint/1", machine, args, folder, set))
}

/// Fetch what the last build of `request` used, beside this one.
pub fn begin(services: &'static Services, request: &Blob) {
    let new = Early::new(request.clone(), services);
    // Cargo can ask twice.
    if new.is_ok_and(|new| services.early.set(new).is_ok()) {
        thread::spawn(move || services.early.get().map(|e| e.fetch(services)));
    }
}
/// What this build uses, and what is here of that already.
pub struct Early {
    key: Blob,
    dir: PathBuf,
    used: Mutex<Used>,
    found: OnceLock<Found>,
    /// Whether some command had no result. Nobody knows then what else has changed.
    missed: watch::Sender<bool>,
}
#[derive(Default)]
struct Used {
    entries: BTreeMap<Blob, Blob>,
    order: Vec<Blob>,
    times: BTreeMap<Blob, usize>,
}
struct Found {
    server: bool,
    hint: Hint,
    records: BTreeMap<Blob, Blob>,
    units: Vec<Unit>,
    /// The unit that has it.
    of: BTreeMap<Blob, usize>,
    /// How often somebody will still ask for it.
    left: Mutex<BTreeMap<Blob, usize>>,
    /// How many bytes came.
    came: AtomicU64,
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
            missed: watch::Sender::new(false),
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
        let (db, text) = stores.block_on(async {
            let db = tier.open().await?;
            let text = db.texts(std::slice::from_ref(&self.key), &self.dir);
            let text = within(LOOKUP, text).await?.pop();
            Ok((db, text))
        })?;
        let Some(Ok(text)) = text else {
            return Ok(false);
        };
        let hint: Hint = serde_json::from_slice(&zstd::decode_all(&*text)?)?;
        let size = hint.contents.iter().try_fold(0, |n, (b, _)| {
            b.validate()?;
            anyhow::Ok(n + b.size)
        })?;
        let room = services.space.take(size)?;
        let found = Found::new(tier.is_server(), hint, room);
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
    /// The next transfer begins when the line has room for it, so that a command which asks for
    /// something itself finds a line that is not full. On a slow one what nobody needs would
    /// take longer than the way to the store that this saves, so no more begin when that is
    /// likely. Those that have begun go on: somebody may wait for them.
    async fn fetch_units(&'static self, db: &Arc<Store>, found: &'static Found) -> Result<()> {
        let (mut going, mut most, mut slow) = (JoinSet::new(), 2, false);
        let mut missed = self.missed.subscribe();
        let mut next = 0..found.units.len();
        loop {
            while going.len() < most {
                let Some(n) = next.next() else { break };
                let db = Arc::clone(db);
                going.spawn(async move {
                    let began = Instant::now();
                    let there = self.get(&db, found, n).await;
                    let parts = found.units[n].size.div_ceil(MAX_BATCH).max(1);
                    (there, began.elapsed() < SOON * parts as u32)
                });
            }
            let useless = match slow {
                true => Either::Left(missed.wait_for(|m| *m).map(drop)),
                false => Either::Right(pending()),
            };
            let done = match select(pin!(going.join_next()), pin!(useless)).await {
                Either::Left((done, _)) => done.transpose()?,
                Either::Right(_) => {
                    (next, slow) = (0..0, false);
                    continue;
                }
            };
            match done {
                None | Some((ControlFlow::Break(()), _)) => return Ok(()),
                Some((_, true)) => most = AT_ONCE.min(most + 1),
                Some((_, false)) => (most, slow) = (1.max(most / 2), true),
            }
        }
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
        let there = db.fetch_early(&wanted).await;
        let here = matches!(there, Ok(true));
        if here {
            found
                .came
                .fetch_add(wanted.keys().map(|b| b.size).sum(), Relaxed);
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
    /// Put those of `objects` in place that are here or just come, and return the others.
    pub async fn take<'a>(
        &self,
        db: &Store,
        objects: &'a BTreeMap<Blob, PathBuf>,
    ) -> Cow<'a, BTreeMap<Blob, PathBuf>> {
        let Some(found) = self.found(db) else {
            return Cow::Borrowed(objects);
        };
        let mut others = BTreeMap::new();
        for (b, to) in objects {
            if !self.put(found, b, to).await {
                others.insert(b.clone(), to.clone());
            }
        }
        Cow::Owned(others)
    }
    async fn put(&self, found: &Found, b: &Blob, to: &Path) -> bool {
        let Some(unit) = found.of.get(b).map(|n| &found.units[*n]) else {
            return false;
        };
        let last = {
            let mut left = found.left.lock().unwrap();
            let left = left.get_mut(b).expect("as in `of`");
            *left = left.saturating_sub(1);
            *left == 0
        };
        let mut step = unit.step.subscribe();
        if *step.borrow() == Step::Comes {
            let come = step.wait_for(|s| *s != Step::Comes);
            // Something large is on its way, and would only begin again.
            if unit.size > MAX_BATCH {
                let _ = come.await;
            } else {
                let _ = timeout(SOON, come).await;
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
    pub fn miss(&self) {
        self.missed.send_replace(true);
    }
    /// The next build will ask for this too.
    pub fn led(&self, entry: &Blob, record: &Blob) {
        let mut used = self.used.lock().unwrap();
        used.entries.insert(entry.clone(), record.clone());
    }
    pub fn used<'a>(&self, contents: impl IntoIterator<Item = &'a Blob>) {
        let mut used = self.used.lock().unwrap();
        for b in contents {
            let times = used.times.entry(b.clone()).or_default();
            *times += 1;
            if *times == 1 {
                used.order.push(b.clone());
            }
        }
    }
    pub fn stored(&self, new: &Stored) {
        self.led(&new.entry, &new.record);
        self.used(&new.contents);
    }
    /// For the event of the session: how many bytes were fetched before anybody asked, and how
    /// many of them nobody asked for.
    pub fn count(&self) -> (u64, u64) {
        let Some(found) = self.found.get() else {
            return (0, 0);
        };
        let left = found.left.lock().unwrap();
        let here = |b| *found.units[found.of[b]].step.borrow() == Step::Here;
        let unasked = found.hint.contents.iter();
        let unasked = unasked.filter(|(b, times)| left[b] == *times && here(b));
        let unasked = unasked.map(|(b, _)| b.size).sum();
        (found.came.load(Relaxed), unasked)
    }
    /// The build has succeeded, and everything is stored: store the hint for the next one.
    pub fn store(&self, services: &Services) -> Result<()> {
        let used = std::mem::take(&mut *self.used.lock().unwrap());
        let contents = used.order.into_iter().map(|b| {
            let times = used.times[&b];
            (b, times)
        });
        let hint = Hint {
            entries: used.entries.into_iter().collect(),
            contents: contents.collect(),
        };
        let same = self.found.get().filter(|f| f.hint.same(&hint));
        // What came from a server is in the local store by now, so that needs the hint too.
        let has = |db: &Store| same.is_some_and(|f| db.is_server() || !f.server);
        let text = zstd::encode_all(&*serde_json::to_vec(&hint)?, 3)?;
        let path = self.dir.join("hint");
        fs::write(&path, &text)?;
        let item = Item {
            name: "hint".into(),
            mode: 0o644,
            contents: Blob::bytes(&text),
            path,
        };
        let send = async |db: &Store| {
            if !has(db) {
                db.publish(
                    &self.key,
                    std::slice::from_ref(&item),
                    &Default::default(),
                    &self.dir,
                )
                .await?;
                db.file(&self.key, &self.key, &self.key, 0)?;
            }
            db.used(&self.key)
        };
        if hint.entries.is_empty() {
            return Ok(());
        }
        services.stores.everywhere(send, |_, _| ())
    }
}
impl Found {
    fn new(server: bool, hint: Hint, room: Taken) -> Self {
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
        for (b, _) in &hint.contents {
            if b.size > small {
                units.push(unit(vec![b.clone()]));
                continue;
            }
            if size + b.size > most || some.len() == many {
                units.push(unit(std::mem::take(&mut some)));
                size = 0;
            }
            size += b.size;
            some.push(b.clone());
        }
        units.push(unit(some));
        let of = units.iter().enumerate();
        let of = of.flat_map(|(n, u)| u.contents.iter().map(move |b| (b.clone(), n)));
        Self {
            server,
            of: of.collect(),
            records: hint.entries.iter().cloned().collect(),
            left: Mutex::new(hint.contents.iter().cloned().collect()),
            came: AtomicU64::new(0),
            units,
            hint,
            _room: room,
        }
    }
}
