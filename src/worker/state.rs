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
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    fs::{self, File},
    future::Future,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    pin::pin,
    time::{Duration, Instant},
};
use tokio::time::timeout;

const LIST: &str = "state.json";
/// How much state one core packs, or a machine loads, in a second. Only the order of
/// magnitude matters.
const RATE: u64 = 300 << 20;
/// Storing may take this part of the processor time that the compile took. After a small
/// edit on good state a compile is quick, and the stored state is still nearly as good.
const PART: u32 = 4;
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
            let entry = entry(command, &place)?;
            let names = names(place.pieces.len());
            let files = db.restore(&entry, &names, |_| false, dir);
            let without = Duration::from_millis(place.ms);
            let moved = || db.moved();
            let files = worthwhile(files, dir, place.packed(), without, moved).await?;
            if files.is_none() {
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
/// Wait for `files`, which put `size` bytes into `dir`, unless the rest would take longer than
/// half of a compile `without` them. Other loads may share the store's connection and be done
/// soon, so this goes by what arrives now, and says nothing about the next load.
/// `moved` counts what the connection does. If it does nothing, the store hangs. If only this
/// load gets nothing, it may be waiting for its turn, and that can be worth more time.
async fn worthwhile<T>(
    files: impl Future<Output = Result<T>>,
    dir: &Path,
    size: u64,
    without: Duration,
    moved: impl Fn() -> Option<u64>,
) -> Result<T> {
    let mut files = pin!(files);
    let other = arrived(dir);
    let began = tokio::time::Instant::now();
    let mut seen = VecDeque::from([(began, 0)]);
    let mut last = (began, moved());
    loop {
        if let Ok(done) = timeout(LOOK, &mut files).await {
            return done;
        }
        let now = tokio::time::Instant::now();
        if last.1.is_none() || last.1 != moved() {
            last = (now, moved());
        }
        ensure!(now - last.0 < LOOKUP, "the store sends nothing");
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
        let stage = Stage::new()?;
        let (_files, names) = when_idle(|| {
            // Not in the build's folders: someone may be deleting them. A local store takes
            // them over while they have their names.
            let files = pieces::pack(&services.stores.space(), |w| archive::write(&from, w))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, future::pending};
    use tokio::time::sleep;

    const LONG: Duration = Duration::from_secs(400);

    /// How long a load that never gets anything goes on.
    async fn nothing(moved: impl Fn() -> Option<u64>) -> Duration {
        let (dir, began) = (tempfile::tempdir().unwrap(), tokio::time::Instant::now());
        let load = worthwhile(pending::<Result<()>>(), dir.path(), 9, LONG, moved);
        load.await.unwrap_err();
        began.elapsed()
    }
    #[tokio::test(start_paused = true)]
    async fn a_store_that_hangs_is_given_up_soon_and_a_queue_later() {
        let silent = nothing(|| Some(7)).await;
        assert!(silent >= LOOKUP && silent < LOOKUP * 2, "{silent:?}");
        let turns = Cell::new(0);
        let queued = nothing(|| Some(turns.replace(turns.get() + 1))).await;
        assert!(queued >= LONG / 4 && queued < LONG / 3, "{queued:?}");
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
        worthwhile(files, dir.path(), size, LONG, || None).await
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
