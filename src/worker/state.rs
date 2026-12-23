//! rustc's incremental state as one more output of a compile. rustc works in the folder
//! Cargo gave it. A folder that is empty is filled from the store before a compile, and
//! after a compile that took long the state is stored for others.
//!
//! State never decides what a compile makes: rustc compares it with the present sources.
//! So one state is kept for each command, the newest, whatever sources it was made from.
use super::{
    executor::{when_idle, Cost, Request},
    kinds::archive,
    pieces,
    services::Services,
    stage::Stage,
    store::{within, Store, Streams, LOOKUP},
};
use crate::{worker::digest::key, Blob};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::time::timeout;

const LIST: &str = "state.json";
/// How much state one core packs, or a machine loads, in a second. Only the order of
/// magnitude matters.
const RATE: u64 = 300 << 20;
/// Storing may take this part of the processor time that the compile took, and loading
/// this part of the time that it would take without state. After a small edit on good state a
/// compile is quick, and the stored state is still nearly as good.
const PART: u32 = 4;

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
}
impl Place {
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
/// place. Returns the folder that was filled.
pub fn load(
    services: &Services,
    request: &Request,
    command: &Blob,
    root: &Path,
) -> Option<PathBuf> {
    // rustc deletes a session that did not finish.
    let finished = |s: &String| !s.ends_with("-working");
    let used = |folder: &str| sessions(&root.join(folder)).iter().any(finished);
    // Only the entry names the folder. After an edit there is no need to ask for it again.
    let known = services.digests.recall::<Known>(&known(command));
    if known.is_some_and(|k| used(&k.0)) {
        return None;
    }
    let began = Instant::now();
    for tier in services.stores.tiers() {
        let found = services.stores.block_on(async {
            let db = tier.open().await?;
            let _ = fs::create_dir_all(root);
            let stage = Stage::beside(&root.join("x"))?;
            let dir = stage.dir();
            let list = within(LOOKUP, db.restore(command, &[LIST.into()], |_| false, dir)).await?;
            if list.is_none() {
                return Ok(None);
            }
            let place: Place = serde_json::from_slice(&fs::read(dir.join(LIST))?)?;
            let lock = lock(&place.session).context("session")?;
            ensure!(
                plain(&place.folder) && plain(&place.session),
                "damaged entry"
            );
            if used(&place.folder) {
                remember(services, command, &place.folder, place.ms);
                return Ok(Some(None));
            }
            let most = Duration::from_millis(place.ms) / PART;
            let speed = place.packed() / most.as_millis().max(1) as u64;
            let marks = &services.stores.marks;
            let mark = |speed, time| format!("state-{}-{speed}-{time}", tier.name);
            // How fast the store has to be for this, as a power of two. In this Cargo run
            // it may have been too slow for less already. In much less than a second that
            // can be the time it takes to answer, so it says nothing about longer limits.
            let speed = speed.max(1).ilog2();
            let time = most.as_millis().clamp(1, 1024).ilog2();
            let tried = (0..=speed).any(|s| (time..=10).any(|t| marks.is_set(&mark(s, t))));
            ensure!(!tried, "the store is too slow for it");
            let entry = entry(command, &place)?;
            let names = names(place.pieces.len());
            let files = db.restore(&entry, &names, |_| false, dir);
            let Ok(files) = timeout(most, files).await else {
                marks.set(&mark(speed, time));
                bail!("loading takes longer than a quarter of the compile");
            };
            if files?.is_none() {
                return Ok(None);
            }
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
            remember(services, command, &place.folder, place.ms);
            let _ = db.used(command);
            Ok(Some(Some((folder, place.size, place.packed()))))
        });
        let mut event = json!({"tier":tier.name,"ms":began.elapsed().as_millis() as u64});
        let filled = match found {
            Ok(Some(None)) => return None,
            Ok(None) => continue,
            Ok(Some(Some((folder, bytes, packed)))) => {
                event["phase"] = json!("state_loaded");
                event["bytes"] = json!(bytes);
                event["packed_bytes"] = json!(packed);
                Some(folder)
            }
            Err(e) => {
                services.stores.failed(tier, &e);
                event["phase"] = json!("state_not_loaded");
                event["reason"] = json!(format!("{e:#}"));
                None
            }
        };
        services.events.note(request, event);
        if filled.is_some() {
            return filled;
        }
    }
    // This compile is one without state.
    remember(services, command, "", 0);
    None
}
/// What this machine remembers of rustc's folder for a command: its name and `Place::ms`,
/// or 0 while there is no state.
type Known = (String, u64);
fn known(command: &Blob) -> (&'static str, &Blob) {
    ("state/known/1", command)
}
fn remember(services: &Services, command: &Blob, folder: &str, ms: u64) {
    services.digests.remember(&known(command), &(folder, ms));
}
fn entry(command: &Blob, place: &Place) -> Result<Blob> {
    key(&("kiri/state/files/1", command, place))
}
/// After a compile that `cost` tells about. `replace`: whatever is stored now has to go.
pub fn store(services: &Services, request: &Request, command: &Blob, cost: &Cost, replace: bool) {
    let began = Instant::now();
    let sent = || -> Result<Option<(u64, u64)>> {
        // Not seen if rustc was done in a moment.
        let lock = cost.lock.as_deref().context("rustc's lock was not seen")?;
        let folder = lock.parent().context("folder")?;
        // A compile that crashed over the state ran without.
        let before = services.digests.recall::<Known>(&known(command));
        let before = before.map_or(0, |k| if replace { 0 } else { k.1 });
        let ms = before.max(cost.elapsed.as_millis() as u64);
        // Also after a quick compile: the next one need not ask then.
        remember(services, command, &name(folder)?, ms);
        let session = latest(folder, lock)?;
        let from = folder.join(&session);
        let mut size = 0;
        for e in fs::read_dir(&from)? {
            size += e?.metadata()?.len();
        }
        if !replace && cost.cpu / PART < Duration::from_millis(size * 1000 / RATE) {
            return Ok(None);
        }
        let mut stage = Stage::new()?;
        let names = when_idle(|| {
            // Not in the build's folders: someone may be deleting them.
            let files = pieces::pack(&services.stores.space(), |w| archive::write(&from, w))?;
            latest(folder, lock)?;
            let names = names(files.len());
            for (n, f) in names.iter().zip(&files) {
                stage.hold(n, f.path())?;
                stage.describe(n)?;
            }
            anyhow::Ok(names)
        })?;
        let pieces = names.iter().map(|n| Ok(stage.describe(n)?.0));
        let place = Place {
            folder: name(folder)?,
            session,
            pieces: pieces.collect::<Result<_>>()?,
            size,
            ms,
        };
        fs::write(stage.join(LIST), serde_json::to_vec(&place)?)?;
        let entry = entry(command, &place)?;
        let _turn = services.stores.turn(&entry);
        let none = Streams::default();
        let send = async |db: &Store| {
            db.publish(&entry, &names, &stage, &none).await?;
            // Last: it leads to the files. Those it led to before belong to nothing now.
            db.publish(command, &[LIST.into()], &stage, &none).await?;
            db.file(command, command, &entry, 1)
        };
        services.stores.everywhere(send, |_, _| ())?;
        Ok(Some((size, place.packed())))
    };
    let mut event = match sent() {
        Ok(Some((bytes, packed))) => {
            json!({"phase":"state_stored","bytes":bytes,"packed_bytes":packed})
        }
        Ok(None) => json!({"phase":"state_not_stored","reason":"a quick compile"}),
        Err(e) => json!({"phase":"state_not_stored","reason":format!("{e:#}")}),
    };
    event["ms"] = json!(began.elapsed().as_millis() as u64);
    event["compile_cpu_ms"] = json!(cost.cpu.as_millis() as u64);
    event["compile_ms"] = json!(cost.elapsed.as_millis() as u64);
    services.events.note(request, event);
}
fn name(p: &Path) -> Result<String> {
    let n = p.file_name().and_then(|n| n.to_str());
    Ok(n.context("folder name")?.to_owned())
}
