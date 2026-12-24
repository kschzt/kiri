//! The files a compile may read, and noticing when one of them changes.
use super::{digest::Digests, executor::Request, rustc::Unit};
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::DLL_EXTENSION,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
pub use writers::wait_for_writers;
/// Only Linux refuses to start a program that is open for writing.
#[cfg(not(target_os = "linux"))]
pub fn wait_for_writers(_: &Path) {}

/// Seconds and nanoseconds.
pub type Time = (i64, i64);
pub fn modified(m: &fs::Metadata) -> Time {
    (m.mtime(), m.mtime_nsec())
}
/// The last change to a file's contents or to its name, links or mode.
pub fn newest(m: &fs::Metadata) -> Time {
    modified(m).max((m.ctime(), m.ctime_nsec()))
}
/// The present time by the clock of the files it is compared with.
pub fn now() -> io::Result<Time> {
    Ok(modified(&tempfile::tempfile()?.metadata()?))
}
/// What a macro may read without reporting it: the files of the package being
/// compiled, and the files and variables its build script told Cargo to watch.
pub fn macro_inputs(
    request: &Request,
    unit: &Unit,
) -> Result<(BTreeSet<PathBuf>, BTreeSet<String>)> {
    let root = PathBuf::from(
        request
            .var("CARGO_MANIFEST_DIR")
            .context("manifest directory")?,
    );
    let mut files = BTreeSet::new();
    for p in declared(request, "rerun-if-changed") {
        walk(root.join(p), false, &mut files)?;
    }
    walk(root.clone(), true, &mut files)?;
    // These only matter to tests and to a target that is in them, such as an example.
    for dir in ASIDE.map(|d| root.join(d)) {
        if unit.test || unit.source.starts_with(&dir) {
            walk(dir, true, &mut files)?;
        }
    }
    let vars = declared(request, "rerun-if-env-changed");
    Ok((files, vars.into_iter().collect()))
}
/// What the build script of the package being compiled told Cargo with this directive.
pub fn declared(request: &Request, directive: &str) -> Vec<String> {
    let script = request.var("OUT_DIR").and_then(|d| {
        let dir = Path::new(d).parent()?;
        fs::read_to_string(dir.join("output"))
            .or_else(|_| fs::read_to_string(dir.join("run/stdout")))
            .ok()
    });
    let script = script.unwrap_or_default();
    let lines = script.lines().filter_map(|l| {
        l.strip_prefix("cargo::")
            .or_else(|| l.strip_prefix("cargo:"))
    });
    lines
        .filter_map(|l| l.strip_prefix(directive)?.strip_prefix('='))
        .map(Into::into)
        .collect()
}
/// Files a build script made. The code can name them through `OUT_DIR`.
pub fn generated(request: &Request) -> Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    if let Some(dir) = request.var("OUT_DIR") {
        walk(dir.into(), false, &mut files)?;
    }
    Ok(files)
}
const ASIDE: [&str; 3] = ["tests", "benches", "examples"];
/// Which file it is and what state it is in. Of a folder only which one it is.
#[derive(Clone, Copy)]
pub struct Identity {
    /// Device, inode, length and time of the last write. Not ctime, which also moves when
    /// Cargo links a finished file to another place.
    state: (u64, u64, u64, Time),
    /// `newest`
    touched: Time,
}
impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.state == other.state
    }
}
pub fn identity(m: &fs::Metadata) -> Identity {
    let (len, time) = match m.is_dir() {
        true => (0, (0, 0)),
        false => (m.len(), modified(m)),
    };
    Identity {
        state: (m.dev(), m.ino(), len, time),
        touched: newest(m),
    }
}
/// Whether the file `p` is still what it was `then`.
pub fn same(p: &Path, then: &Identity, now: &Identity) -> bool {
    // After a check Cargo sets the time of metadata to when the compile began, while others
    // may be reading it. That can be later than before: metadata that did not change is
    // rustc's file from an earlier compile, linked again. Writing gives a time after that.
    let (mut now, touched) = (now.state, then.touched);
    if p.extension() == Some(OsStr::new("rmeta")) && now.3 < touched {
        now.3 = then.state.3;
    }
    now == then.state
}
pub type Listing = BTreeMap<PathBuf, Option<Identity>>;
/// The files of a package as they are now, so that a deleted file, a renamed directory or a
/// retargeted link shows although no remaining file is newer.
pub fn listing(request: &Request, unit: &Unit) -> Listing {
    identities(macro_inputs(request, unit).map(|v| v.0).unwrap_or_default())
}
/// What these names lead to now. None: nothing.
pub fn identities(names: impl IntoIterator<Item = PathBuf>) -> Listing {
    let now = |p: &Path| Some(identity(&fs::metadata(p).ok()?));
    names
        .into_iter()
        .map(|p| (now(&p), p))
        .map(|(m, p)| (p, m))
        .collect()
}
/// An error if something else is under one of these names now. What is gone was not read
/// since either.
pub fn unreplaced(then: &Listing) -> Result<()> {
    for (p, now) in identities(then.keys().cloned()) {
        let Some(now) = now else { continue };
        let same = then[&p].is_some_and(|then| same(&p, &then, &now));
        ensure!(same, "replaced after it was read: {}", p.display());
    }
    Ok(())
}
/// An error of the system does not say which file it is about.
pub fn at<T>(p: &Path, found: io::Result<T>) -> Result<T> {
    found.with_context(|| p.display().to_string())
}
/// What a name in a folder stands for.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Entry {
    File,
    Folder,
    /// And where it leads, which need not exist.
    Link(PathBuf),
    /// A socket, a pipe or a device.
    Special,
}
/// What a program sees that lists `dir`. Keys, and what a worker gets, are made from this.
pub fn entries(dir: &Path) -> Result<BTreeMap<PathBuf, Entry>> {
    let entry = |e: fs::DirEntry| {
        let (path, kind) = (e.path(), e.file_type()?);
        let entry = if kind.is_symlink() {
            Entry::Link(fs::read_link(&path)?)
        } else if kind.is_dir() {
            Entry::Folder
        } else if kind.is_file() {
            Entry::File
        } else {
            Entry::Special
        };
        Ok((path, entry))
    };
    at(dir, fs::read_dir(dir))?.map(|e| entry(e?)).collect()
}
/// Where `p` leads, if it is a link.
pub fn link(p: &Path) -> Option<PathBuf> {
    fs::read_link(p).ok()
}
/// Missing files are listed too, and links and empty folders. Follows links; a directory met
/// again is listed by name.
fn walk(root: PathBuf, package: bool, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    let aside = ASIDE.map(|d| root.join(d));
    let (mut seen, mut todo) = (BTreeSet::new(), vec![root]);
    while let Some(p) = todo.pop() {
        if !p.is_dir() || !seen.insert(at(&p, p.canonicalize())?) {
            found.insert(p);
            continue;
        }
        let inside = entries(&p)?;
        if inside.is_empty() || link(&p).is_some() {
            found.insert(p);
        }
        todo.extend(inside.into_keys().filter(|p| {
            let hidden = p
                .file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b"."));
            let other = package
                && (hidden
                    || aside.contains(p)
                    || p.extension().is_some_and(|e| e == "md")
                    || p.join("Cargo.toml").exists());
            !other && !p.join("CACHEDIR.TAG").exists()
        }));
    }
    Ok(())
}
/// Files in non-dependency `-L` directories, where rustc may find a static library to bundle.
pub fn libraries(
    digests: &Digests,
    kind: &str,
    dir: &Path,
) -> Result<Option<BTreeMap<PathBuf, Blob>>> {
    let Some(files) = library_files(kind, dir)? else {
        return Ok(None);
    };
    let digest = |p: PathBuf| digests.of(&p).map(|b| (p, b));
    files
        .into_iter()
        .map(digest)
        .collect::<Result<_>>()
        .map(Some)
}
pub fn library_files(kind: &str, dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        v => at(dir, v)?,
    };
    let mut found = Vec::new();
    for e in entries {
        let p = e?.path();
        // The library named `sub/x` is DIR/libsub/x.a.
        if p.is_dir() && p.file_name().unwrap().as_bytes().starts_with(b"lib") {
            found.extend(library_files(kind, &p)?.unwrap_or_default());
        }
        let ext = p.extension().and_then(OsStr::to_str).unwrap_or("");
        let library = matches!(ext, "a" | "o" | "lib")
            || (kind != "native" && (matches!(ext, "rlib" | "rmeta") || ext == DLL_EXTENSION));
        if library && p.is_file() {
            found.push(p);
        }
    }
    Ok(Some(found))
}

#[cfg(target_os = "linux")]
mod writers {
    use super::*;
    use std::{
        os::fd::AsRawFd,
        thread,
        time::{Duration, Instant},
    };
    /// Call this on a file that this process wrote, before anyone may run it: a program
    /// that is open for writing does not start. A tool that another thread is starting has
    /// a copy of our open files, and keeps it for a moment even after `spawn` returns.
    pub fn wait_for_writers(p: &Path) {
        let Ok(f) = fs::File::open(p) else { return };
        if !f.metadata().is_ok_and(|m| m.mode() & 0o111 != 0) {
            return;
        }
        let lease =
            |kind: libc::c_int| unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, kind) };
        // The kernel refuses a lease as long as there is a writer. Not every file system
        // has leases, and a writer that stays is not one of ours.
        let start = Instant::now();
        while lease(libc::F_RDLCK) != 0
            && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
            && start.elapsed() < Duration::from_secs(10)
        {
            thread::sleep(Duration::from_micros(100));
        }
        lease(libc::F_UNLCK);
    }

    #[test]
    fn a_program_is_ready_when_nobody_writes_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("program");
        let open = fs::File::create(&p).unwrap();
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let (start, writes) = (Instant::now(), Duration::from_millis(50));
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(writes);
                drop(open);
            });
            wait_for_writers(&p);
        });
        assert!(start.elapsed() >= writes && start.elapsed() < Duration::from_secs(5));
        let mut written = fs::File::options().write(true).open(&p).unwrap();
        io::Write::write_all(&mut written, b"x").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, thread::sleep, time::Duration};

    #[test]
    fn only_cargo_may_move_the_time_of_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tick = || sleep(Duration::from_millis(20));
        for (name, moves) in [("a.rmeta", true), ("a.rlib", false)] {
            let (old, out) = (dir.path().join("old"), dir.path().join(name));
            let now = || identity(&fs::metadata(&out).unwrap());
            let set = |m: &fs::Metadata| {
                File::options()
                    .write(true)
                    .open(&out)?
                    .set_modified(m.modified()?)
            };
            fs::write(&old, "one")?;
            let before = fs::metadata(&old)?;
            tick();
            let began = tempfile::tempfile()?.metadata()?;
            tick();
            // As rustc does with metadata that it need not make again.
            fs::hard_link(&old, &out)?;
            let then = now();
            assert!(same(&out, &then, &now()));
            set(&began)?;
            assert_eq!(same(&out, &then, &now()), moves, "{name}: later");
            let then = now();
            set(&before)?;
            assert_eq!(same(&out, &then, &now()), moves, "{name}: back");
            let then = now();
            tick();
            fs::write(&out, "two")?;
            assert!(!same(&out, &then, &now()), "{name}: written");
            fs::remove_file(&out)?;
            fs::remove_file(&old)?;
        }
        Ok(())
    }
}
