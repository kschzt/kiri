//! A directory as one file: a JSON line, then the contents in that order.
use crate::worker::files::wait_for_writers;
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MODE: u32 = 0o600;
#[derive(Serialize, Deserialize)]
enum Entry {
    Dir(PathBuf, u32),
    File(PathBuf, u32, u64, (u64, u32)),
    Link(PathBuf, PathBuf),
    /// Another name of a file listed before.
    Same(PathBuf, PathBuf),
}
/// `room` is told how many bytes it takes, and can refuse.
pub fn pack(dir: &Path, to: &Path, room: impl FnOnce(u64) -> Result<()>) -> Result<()> {
    let list = list(dir)?;
    let size = |e: &Entry| {
        if let Entry::File(_, _, n, _) = e {
            *n
        } else {
            0
        }
    };
    room(list.iter().map(size).sum())?;
    let f = File::create(to)?;
    f.set_permissions(fs::Permissions::from_mode(MODE))?;
    contents(dir, &list, f)
}
/// Only `files`, which are below `dir`, and the folders that lead to them.
pub fn pack_these(
    dir: &Path,
    files: &BTreeSet<PathBuf>,
    to: &Path,
    room: impl FnOnce(u64) -> Result<()>,
) -> Result<()> {
    let (mut list, mut folders, mut size) = (vec![], BTreeSet::new(), 0);
    for p in files {
        let below = p.strip_prefix(dir)?;
        let mut above: Vec<_> = below.ancestors().skip(1).collect();
        above.pop();
        for d in above.into_iter().rev() {
            if folders.insert(d) {
                let mode = dir.join(d).metadata()?.mode() & 0o7777;
                list.push(Entry::Dir(d.into(), mode));
            }
        }
        let m = p.metadata()?;
        size += m.len();
        let mode = m.mode() & 0o7777;
        list.push(Entry::File(below.into(), mode, m.len(), (0, 0)));
    }
    room(size)?;
    contents(dir, &list, File::create(to)?)
}
pub fn unpack(from: &Path, dir: &Path) -> Result<()> {
    read(BufReader::new(File::open(from)?), dir)
}
/// The same, and every file gets this time.
pub fn unpack_at(from: &Path, dir: &Path, time: SystemTime) -> Result<()> {
    read_at(BufReader::new(File::open(from)?), dir, Some(time))
}
pub fn write(dir: &Path, to: impl Write) -> Result<()> {
    contents(dir, &list(dir)?, to)
}
fn list(dir: &Path) -> Result<Vec<Entry>> {
    fn walk(
        root: &Path,
        at: &Path,
        seen: &mut BTreeMap<(u64, u64), PathBuf>,
        list: &mut Vec<Entry>,
    ) -> Result<()> {
        let mut names: Vec<_> = fs::read_dir(root.join(at))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for n in names {
            let (rel, p) = (at.join(&n), root.join(at).join(&n));
            let m = p.symlink_metadata()?;
            let mode = m.mode() & 0o7777;
            if m.is_dir() {
                list.push(Entry::Dir(rel.clone(), mode));
                walk(root, &rel, seen, list)?;
            } else if m.is_symlink() {
                list.push(Entry::Link(rel, fs::read_link(p)?));
            } else if m.is_file() {
                if let Some(first) = seen.get(&(m.dev(), m.ino())) {
                    list.push(Entry::Same(rel, first.clone()));
                    continue;
                }
                seen.insert((m.dev(), m.ino()), rel.clone());
                let t = m.modified()?.duration_since(UNIX_EPOCH)?;
                list.push(Entry::File(
                    rel,
                    mode,
                    m.len(),
                    (t.as_secs(), t.subsec_nanos()),
                ));
            } else {
                bail!("OUT_DIR holds a special file: {}", p.display());
            }
        }
        Ok(())
    }
    let mut list = Vec::new();
    walk(dir, Path::new(""), &mut BTreeMap::new(), &mut list)?;
    Ok(list)
}
fn contents(dir: &Path, list: &[Entry], to: impl Write) -> Result<()> {
    let mut w = BufWriter::with_capacity(256 << 10, to);
    serde_json::to_writer(&mut w, list)?;
    w.write_all(b"\n")?;
    for e in list {
        if let Entry::File(p, _, size, _) = e {
            let n = io::copy(&mut File::open(dir.join(p))?, &mut w)?;
            ensure!(n == *size, "OUT_DIR is still being written");
        }
    }
    w.flush()?;
    Ok(())
}
pub fn read(r: impl BufRead, dir: &Path) -> Result<()> {
    read_at(r, dir, None)
}
fn read_at(mut r: impl BufRead, dir: &Path, time: Option<SystemTime>) -> Result<()> {
    let mut line = Vec::new();
    r.read_until(b'\n', &mut line)?;
    let list: Vec<Entry> = serde_json::from_slice(&line)?;
    let at = |p: &Path| -> Result<PathBuf> {
        ensure!(
            p.components().all(|c| matches!(c, Component::Normal(_))),
            "damaged entry"
        );
        Ok(dir.join(p))
    };
    let mode = fs::Permissions::from_mode;
    for e in &list {
        match e {
            Entry::Dir(p, _) => fs::create_dir(at(p)?)?,
            Entry::Link(p, to) => symlink(to, at(p)?)?,
            Entry::Same(p, first) => fs::hard_link(at(first)?, at(p)?)?,
            Entry::File(p, m, size, (s, ns)) => {
                let mut f = File::create_new(at(p)?)?;
                let mut left = *size;
                while left > 0 {
                    let data = r.fill_buf()?;
                    let n = data.len().min(left.try_into().unwrap_or(usize::MAX));
                    ensure!(n > 0, "damaged entry");
                    f.write_all(&data[..n])?;
                    r.consume(n);
                    left -= n as u64;
                }
                f.set_permissions(mode(*m))?;
                let own = UNIX_EPOCH + Duration::new(*s, *ns);
                f.set_modified(time.unwrap_or(own))?;
                drop(f);
                wait_for_writers(&at(p)?);
            }
        }
    }
    // Last, because a directory may be read-only.
    for e in list.iter().rev() {
        if let Entry::Dir(p, m) = e {
            fs::set_permissions(at(p)?, mode(*m))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn some_files_are_packed_alone_and_get_one_time() -> Result<()> {
        let t = tempfile::tempdir()?;
        let (a, b, file) = (t.path().join("a"), t.path().join("b"), t.path().join("f"));
        fs::create_dir_all(a.join("d/e"))?;
        for n in ["d/e/x", "d/y", "other"] {
            fs::write(a.join(n), n)?;
        }
        pack_these(&a, &[a.join("d/e/x")].into(), &file, |_| Ok(()))?;
        fs::create_dir(&b)?;
        let time = UNIX_EPOCH + Duration::new(1_000_000, 5);
        unpack_at(&file, &b, time)?;
        assert_eq!(fs::read(b.join("d/e/x"))?, b"d/e/x");
        assert_eq!(fs::metadata(b.join("d/e/x"))?.modified()?, time);
        assert!(!b.join("d/y").exists() && !b.join("other").exists());
        Ok(())
    }
    #[test]
    fn archive_keeps_modes_links_and_times() -> Result<()> {
        let t = tempfile::tempdir()?;
        let (a, b, file) = (t.path().join("a"), t.path().join("b"), t.path().join("f"));
        fs::create_dir_all(a.join("d/empty"))?;
        fs::write(a.join("d/x"), "one\ntwo")?;
        fs::set_permissions(a.join("d/x"), fs::Permissions::from_mode(0o751))?;
        File::open(a.join("d/x"))?.set_modified(UNIX_EPOCH + Duration::new(1_000_000, 5))?;
        fs::write(a.join("none"), "")?;
        fs::hard_link(a.join("d/x"), a.join("same"))?;
        symlink("d/missing", a.join("link"))?;
        fs::set_permissions(a.join("d"), fs::Permissions::from_mode(0o555))?;
        pack(&a, &file, |_| Ok(()))?;
        fs::create_dir(&b)?;
        unpack(&file, &b)?;
        let m = fs::metadata(b.join("d/x"))?;
        assert_eq!(
            (m.mode() & 0o7777, m.mtime(), m.nlink()),
            (0o751, 1_000_000, 2)
        );
        assert_eq!(fs::read(b.join("same"))?, b"one\ntwo");
        assert_eq!(fs::read_link(b.join("link"))?, Path::new("d/missing"));
        assert_eq!(fs::metadata(b.join("d"))?.mode() & 0o7777, 0o555);
        assert!(b.join("d/empty").is_dir() && b.join("none").is_file());
        for d in [a, b] {
            fs::set_permissions(d.join("d"), fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }
}
