//! The files a compile may read, and noticing when one of them changes.
use super::{digest::Digests, executor::Request, rustc::Unit};
use crate::Blob;
use anyhow::{Context, Result};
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
    let script = request.var("OUT_DIR").and_then(|d| {
        let dir = Path::new(d).parent()?;
        fs::read_to_string(dir.join("output"))
            .or_else(|_| fs::read_to_string(dir.join("run/stdout")))
            .ok()
    });
    let script = script.unwrap_or_default();
    let declared = |key: &str| {
        script
            .lines()
            .filter_map(|l| {
                l.strip_prefix("cargo::")
                    .or_else(|| l.strip_prefix("cargo:"))
            })
            .filter_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .collect::<Vec<_>>()
    };
    let mut files = BTreeSet::new();
    for p in declared("rerun-if-changed") {
        walk(root.join(p), false, &mut files)?;
    }
    walk(root.clone(), true, &mut files)?;
    // These only matter to tests and to a target that is in them, such as an example.
    for dir in ASIDE.map(|d| root.join(d)) {
        if unit.test || unit.source.starts_with(&dir) {
            walk(dir, true, &mut files)?;
        }
    }
    let vars = declared("rerun-if-env-changed").into_iter().map(Into::into);
    Ok((files, vars.collect()))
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
pub type Listing = BTreeMap<PathBuf, Option<(u64, u64)>>;
/// The same files, each with the inode it is now, so that a deleted file, a renamed
/// directory or a retargeted link shows although no remaining file is newer.
pub fn listing(request: &Request, unit: &Unit) -> Listing {
    let files = macro_inputs(request, unit).map(|v| v.0).unwrap_or_default();
    files
        .into_iter()
        .map(|p| {
            let m = fs::metadata(&p).ok().map(|m| (m.dev(), m.ino()));
            (p, m)
        })
        .collect()
}
/// Missing files are listed too. Follows links; a directory met again is listed by name.
fn walk(root: PathBuf, package: bool, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    let aside = ASIDE.map(|d| root.join(d));
    let (mut seen, mut todo) = (BTreeSet::new(), vec![root]);
    while let Some(p) = todo.pop() {
        if !p.is_dir() || !seen.insert(p.canonicalize()?) {
            found.insert(p);
            continue;
        }
        let mut inside = fs::read_dir(&p)?
            .map(|e| Ok(e?.path()))
            .collect::<io::Result<Vec<_>>>()?;
        inside.sort();
        todo.extend(inside.into_iter().filter(|p| {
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
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        v => v?,
    };
    let mut found = BTreeMap::new();
    for e in entries {
        let p = e?.path();
        // The library named `sub/x` is DIR/libsub/x.a.
        if p.is_dir() && p.file_name().unwrap().as_bytes().starts_with(b"lib") {
            found.extend(libraries(digests, kind, &p)?.unwrap_or_default());
        }
        let ext = p.extension().and_then(OsStr::to_str).unwrap_or("");
        if !(matches!(ext, "a" | "o" | "lib")
            || (kind != "native" && (matches!(ext, "rlib" | "rmeta") || ext == DLL_EXTENSION)))
            || !p.is_file()
        {
            continue;
        }
        let b = digests.of(&p)?;
        found.insert(p, b);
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
