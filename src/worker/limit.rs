//! The size of the store that Kiri keeps for a user by itself.
//!
//! Results of the same command that differ only in the contents of what it read form a
//! group. When the store is too large, the latest result of every group stays before
//! the second latest of any, and so on. So edits replace each other, and never the
//! dependencies, which Cargo does not ask for as long as their target is there.
use super::store::{self, Record};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const LIMIT: u64 = 10_000_000_000;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Kiri's folder in the user's cache folder.
pub fn folder() -> Option<PathBuf> {
    let set = |k| {
        env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let caches = if cfg!(target_os = "macos") {
        set("HOME")?.join("Library/Caches")
    } else {
        set("XDG_CACHE_HOME").or_else(|| Some(set("HOME")?.join(".cache")))?
    };
    Some(caches.join("kiri"))
}
/// `results/NAME` in a store directory, where NAME is the entry of the result. The
/// time of the file is the last use.
#[derive(Serialize, Deserialize)]
pub struct Filed {
    pub group: String,
    /// The entry that leads to it: the list of what the command read.
    pub list: String,
}
/// Bring Kiri's own folder back to its size. For a session that has done its work.
pub fn keep() {
    if let Some(dir) = folder() {
        // Trim to less, so that not every build has to do it.
        let _ = trim(&dir.join("store"), LIMIT, LIMIT / 10 * 9);
        // Digests of files are made again when they are missed.
        for (p, m) in files(&dir.join("digests")) {
            if age(&m) > 30 * DAY {
                let _ = fs::remove_file(p);
            }
        }
    }
}
/// If the store in `dir` is larger than `limit`, leave at most `target` bytes. Someone
/// else may use it meanwhile: what they miss then is a miss, and is stored again.
pub fn trim(dir: &Path, limit: u64, target: u64) -> Result<()> {
    let of = |kind: &str| dir.join(kind);
    let size = |found: &[(PathBuf, fs::Metadata)]| found.iter().map(|(_, m)| m.len()).sum::<u64>();
    if size(&files(&of("objects"))) <= limit {
        return Ok(());
    }
    let lock = fs::File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let mut groups: BTreeMap<String, Vec<(SystemTime, String, Filed)>> = BTreeMap::new();
    for (p, m) in files(&of("results")) {
        let filed = fs::read(&p).ok();
        let filed = filed.and_then(|b| serde_json::from_slice::<Filed>(&b).ok());
        if let (Some(filed), Ok(used)) = (filed, m.modified()) {
            let name = p.file_name().unwrap_or_default().to_string_lossy().into();
            let group = groups.entry(filed.group.clone()).or_default();
            group.push((used, name, filed));
        }
    }
    let mut order = Vec::new();
    for mut group in groups.into_values() {
        group.sort_by_key(|(used, ..)| Reverse(*used));
        let ranked = group.into_iter().enumerate();
        order.extend(
            ranked.map(|(newer, (used, name, filed))| (newer, Reverse(used), name, filed.list)),
        );
    }
    order.sort();
    let (mut kept, mut entries, mut left) = (BTreeSet::new(), BTreeSet::new(), target);
    for (_, _, name, list) in order {
        let mut objects = BTreeMap::new();
        if ![&name, &list]
            .iter()
            .all(|e| needs(dir, e, &mut objects).is_some())
        {
            continue;
        }
        let more: u64 = objects
            .iter()
            .filter(|(o, _)| !kept.contains(*o))
            .map(|(_, size)| size)
            .sum();
        if more <= left {
            left -= more;
            kept.extend(objects.into_keys());
            entries.extend([name, list]);
        }
    }
    for (kind, keep) in [
        ("results", &entries),
        ("entries", &entries),
        ("objects", &kept),
    ] {
        for (p, m) in files(&of(kind)) {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            // Someone may be writing a file that has no name yet.
            let unfinished = name.starts_with('.') && age(&m) < DAY;
            if !keep.contains(&*name) && !unfinished {
                let _ = fs::remove_file(&p);
            }
        }
    }
    Ok(())
}
/// Add the objects that `entry` needs, with their sizes.
fn needs(dir: &Path, entry: &str, objects: &mut BTreeMap<String, u64>) -> Option<()> {
    let manifest: crate::Blob =
        serde_json::from_slice(&fs::read(dir.join("entries").join(entry)).ok()?).ok()?;
    let at = dir.join("objects").join(store::name(&manifest));
    let record: Record = serde_json::from_slice(&fs::read(at).ok()?).ok()?;
    objects.extend(
        record
            .objects()
            .chain([&manifest])
            .map(|b| (store::name(b), b.size)),
    );
    Some(())
}
fn files(dir: &Path) -> Vec<(PathBuf, fs::Metadata)> {
    let found = fs::read_dir(dir).into_iter().flatten().flatten();
    found
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .collect()
}
fn age(m: &fs::Metadata) -> Duration {
    m.modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .unwrap_or_default()
}
