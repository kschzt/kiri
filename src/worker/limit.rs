//! The size of the store that Kiri keeps for a user by itself.
//!
//! Results of the same command that differ only in the contents of what it read form a
//! group. When the store is too large, what the latest build of every group used stays
//! before what the build before it used, and so on. So edits replace each other, and
//! never the dependencies, which Cargo does not ask for while their target is there.
//! rustc's incremental state is large and only saves time, so it goes one build earlier.
use super::store;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Of the store.
pub const LIMIT: u64 = 10_000_000_000;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Kiri's folder in the user's cache folder.
pub fn folder() -> Option<PathBuf> {
    let set = |k| {
        env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let usual = if cfg!(target_os = "macos") {
        "Library/Caches"
    } else {
        ".cache"
    };
    let caches = set("XDG_CACHE_HOME").or_else(|| Some(set("HOME")?.join(usual)))?;
    Some(caches.join("kiri"))
}
/// The store in it.
pub fn store() -> Option<PathBuf> {
    Some(folder()?.join("store"))
}
/// `results/NAME` in a store directory, where NAME is the entry of the result. The
/// time of the file is when the last build that used it began.
#[derive(Serialize, Deserialize)]
pub struct Filed {
    pub group: String,
    /// The other entry that belongs to it: the list of what the command read.
    pub list: String,
    /// By how many builds it counts as older than it is.
    #[serde(default)]
    pub after: usize,
}
/// Bring Kiri's own folder back to its size. For a session that has done its work.
pub fn keep() {
    if let (Some(dir), Some(store)) = (folder(), store()) {
        // Trim to less, so that not every build has to do it.
        let _ = trim(&store, LIMIT, LIMIT / 10 * 9);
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
    // Once, before anything is chosen: the next build may be storing results already.
    let all = ["results", "entries", "objects"].map(|k| files(&dir.join(k)));
    if all[2].iter().map(|(_, m)| m.len()).sum::<u64>() <= limit {
        return Ok(());
    }
    let lock = fs::File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    for (p, m) in dead(dir, &all, target) {
        // Not if it was used or written again since.
        let time = fs::metadata(p).and_then(|m| m.modified()).ok();
        if time == m.modified().ok() {
            let _ = fs::remove_file(p);
        }
    }
    Ok(())
}
/// Which of the listed files have to go.
fn dead<'a>(dir: &Path, all: &'a [Files; 3], target: u64) -> Vec<&'a (PathBuf, fs::Metadata)> {
    let [results, _, objects] = all;
    let objects: BTreeMap<_, _> = objects.iter().map(|(p, m)| (p, m.len())).collect();
    let mut groups: BTreeMap<String, Vec<Used>> = BTreeMap::new();
    for (p, m) in results {
        let filed = fs::read(p).ok();
        let filed = filed.and_then(|b| serde_json::from_slice::<Filed>(&b).ok());
        if let (Some(filed), Ok(used), Some(name)) = (filed, m.modified(), p.file_name()) {
            let group = groups.entry(filed.group).or_default();
            group.push((used, name.into(), filed.list.into(), filed.after));
        }
    }
    let (mut keep, mut left) = (BTreeSet::new(), target);
    for (_, name, list, _) in order(groups.into_values()) {
        let both = [&name, &list].map(|e| store::needs(dir, e));
        let [Ok(result), Ok(reads)] = both else {
            continue;
        };
        let new: BTreeSet<_> = result
            .into_iter()
            .chain(reads)
            .filter(|p| !keep.contains(p))
            .collect();
        // Without one of its objects it is of no use.
        let Some(more) = new.iter().map(|p| objects.get(p)).sum::<Option<u64>>() else {
            continue;
        };
        if more <= left {
            left -= more;
            keep.extend(new);
            keep.insert(dir.join("results").join(&name));
            keep.extend([name, list].map(|e| dir.join("entries").join(e)));
        }
    }
    let all = all.iter().flatten();
    all.filter(|(p, m)| {
        // Someone may be writing a file that has no name yet.
        let named = !p
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
        !keep.contains(p) && (named || age(m) > DAY)
    })
    .collect()
}
/// A build, a result that it used last, and the rest of `Filed`.
type Used = (SystemTime, OsString, OsString, usize);
/// What to keep first.
fn order(groups: impl Iterator<Item = Vec<Used>>) -> Vec<Used> {
    let mut all = Vec::new();
    for mut group in groups {
        group.sort_by_key(|(build, ..)| Reverse(*build));
        // One build can use many of a group, such as the doctests of a file.
        for (newer, used) in group.chunk_by(|a, b| a.0 == b.0).enumerate() {
            all.extend(used.iter().map(|u| (newer + u.3, Reverse(u.0), u.clone())));
        }
    }
    all.sort();
    all.into_iter().map(|(.., used)| used).collect()
}
type Files = Vec<(PathBuf, fs::Metadata)>;
fn files(dir: &Path) -> Files {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_latest_build_used_stays_together() {
        let used = |build, name: &str| {
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(build);
            (at, name.into(), "".into(), 0)
        };
        let file = vec![used(3, "b2"), used(2, "a1"), used(3, "a2"), used(2, "b1")];
        let mut state = used(3, "state");
        state.3 = 1;
        let groups = [file, vec![used(1, "dependency")], vec![state]];
        let names: Vec<_> = order(groups.into_iter()).into_iter().map(|u| u.1).collect();
        assert_eq!(names, ["a2", "b2", "dependency", "state", "a1", "b1"]);
    }
}
