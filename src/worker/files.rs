//! The files a compile may read, and noticing when one of them changes.
use super::{
    digest::{each, settled, stamp, Stamp},
    executor::Request,
    rustc::Unit,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env::consts::DLL_EXTENSION,
    ffi::{CString, OsStr},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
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
/// What the build script of a package printed.
pub fn printed(request: &Request) -> Option<String> {
    let dir = Path::new(request.var("OUT_DIR")?).parent()?;
    fs::read_to_string(dir.join("output"))
        .or_else(|_| fs::read_to_string(dir.join("run/stdout")))
        .ok()
}
/// What a macro may read without reporting it: the files of the package being
/// compiled, and the files and variables its build script told Cargo to watch in `script`.
pub fn macro_inputs(request: &Request, unit: &Unit, script: &str) -> Result<Around> {
    let root = PathBuf::from(
        request
            .var("CARGO_MANIFEST_DIR")
            .context("manifest directory")?,
    );
    let named = declared(script, "rerun-if-changed");
    let mut roots: Vec<_> = named.map(|p| (root.join(p), false)).collect();
    roots.push((root.clone(), true));
    // These only matter to tests and to a target that is in them, such as an example.
    for dir in ASIDE.map(|d| root.join(d)) {
        if unit.test || unit.source.starts_with(&dir) {
            roots.push((dir, true));
        }
    }
    let vars = declared(script, "rerun-if-env-changed").map(Into::into);
    Ok(Around {
        files: below(roots.clone())?,
        roots,
        vars: vars.collect(),
    })
}
/// Whether this user may write to it, and put something else in its place.
pub fn writable(p: &Path) -> (bool, bool) {
    let may = |p: &Path| {
        let p = CString::new(p.as_os_str().as_bytes());
        // Safety: the text ends with a zero.
        p.is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::W_OK) } == 0)
    };
    (may(p), p.parent().is_some_and(may))
}
/// What is around the sources of a compile.
#[derive(Clone)]
pub struct Around {
    pub files: Arc<BTreeSet<PathBuf>>,
    /// The files and folders in which those are.
    pub roots: Roots,
    /// The names of variables.
    pub vars: BTreeSet<String>,
}
/// And whether it is a package.
pub type Roots = Vec<(PathBuf, bool)>;
/// All of `roots`, for `walk`. Every compile of a package asks for them three times. So they are
/// walked again only after a change: whatever comes into a folder, or goes, moves its time.
pub fn below(roots: Roots) -> Result<Arc<BTreeSet<PathBuf>>> {
    static KNOWN: LazyLock<Mutex<HashMap<Roots, Arc<Walked>>>> = LazyLock::new(Mutex::default);
    let known = KNOWN.lock().unwrap().get(&roots).cloned();
    if let Some(known) = known.filter(|w| w.is_same()) {
        return Ok(known.files.clone());
    }
    let (mut files, mut walked) = (BTreeSet::new(), Walked::default());
    for (root, package) in &roots {
        walk(root.clone(), *package, &mut files, &mut walked)?;
    }
    walked.files = Arc::new(files);
    let files = walked.files.clone();
    if !walked.fresh {
        KNOWN.lock().unwrap().insert(roots, Arc::new(walked));
    }
    Ok(files)
}
/// What `walk` found, and what that depends on.
#[derive(Default)]
struct Walked {
    files: Arc<BTreeSet<PathBuf>>,
    /// The folders, and the roots and links that led to none.
    folders: Vec<(PathBuf, Option<Stamp>)>,
    /// Because of these a folder was left out.
    marks: Vec<PathBuf>,
    /// One of them has just changed, and would look the same after another change.
    fresh: bool,
}
impl Walked {
    /// Which folder `p` is, if it is one.
    fn note(&mut self, p: &Path) -> Option<(u64, u64)> {
        let m = fs::metadata(p).ok().filter(|m| m.is_dir());
        self.fresh |= m.as_ref().is_some_and(|m| !settled(m));
        self.folders.push((p.into(), m.as_ref().map(stamp)));
        m.map(|m| (m.dev(), m.ino()))
    }
    fn is_same(&self) -> bool {
        let now = |p| fs::metadata(p).ok().filter(|m| m.is_dir());
        let mut folders = self.folders.iter();
        folders.all(|(p, then)| now(p).as_ref().map(stamp) == *then)
            && self.marks.iter().all(|p| p.exists())
    }
}
/// `mod x;` is an error when both x.rs and x/mod.rs exist.
pub fn other_module(p: &Path) -> Option<PathBuf> {
    if p.file_name() == Some(OsStr::new("mod.rs")) {
        p.parent().map(|d| d.with_extension("rs"))
    } else {
        Some(p.with_extension("").join("mod.rs"))
    }
}
/// What a build script that printed `script` told Cargo with this directive.
pub fn declared<'a>(script: &'a str, directive: &'a str) -> impl Iterator<Item = &'a str> {
    let lines = script.lines().filter_map(|l| {
        l.strip_prefix("cargo::")
            .or_else(|| l.strip_prefix("cargo:"))
    });
    lines.filter_map(move |l| l.strip_prefix(directive)?.strip_prefix('='))
}
/// Files a build script made. The code can name them through `OUT_DIR`.
pub fn generated(request: &Request) -> Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    if let Some(dir) = request.var("OUT_DIR") {
        walk(dir.into(), false, &mut files, &mut Walked::default())?;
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
    pub touched: Time,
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
pub fn listing(request: &Request, unit: &Unit, script: &str) -> Listing {
    let files = macro_inputs(request, unit, script).map(|v| v.files);
    identities(files.unwrap_or_default().iter().cloned())
}
/// What these names lead to now. None: nothing.
pub fn identities(names: impl IntoIterator<Item = PathBuf>) -> Listing {
    let now = |p: &PathBuf| Some(identity(&fs::metadata(p).ok()?));
    let now = |some: &[PathBuf]| -> Vec<_> { some.iter().map(|p| (p.clone(), now(p))).collect() };
    let names: Vec<_> = names.into_iter().collect();
    // A compiler waits for the files of a large package.
    let found = each(names.chunks(MANY), |some| Ok(now(some))).expect("no errors");
    found.into_values().flatten().collect()
}
/// It takes longer to start a thread than to look at so many files.
const MANY: usize = 256;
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
/// What a program sees that lists `dir`.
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
/// Missing files are listed too. Follows links; a directory met again is listed by name.
fn walk(
    root: PathBuf,
    package: bool,
    found: &mut BTreeSet<PathBuf>,
    walked: &mut Walked,
) -> Result<()> {
    let aside = ASIDE.map(|d| root.join(d));
    let (mut seen, mut todo) = (BTreeSet::new(), vec![(walked.note(&root), root)]);
    // In order, the last one first, so that nothing has to be sorted again.
    let mut all = vec![];
    while let Some((dir, p)) = todo.pop() {
        if !dir.is_some_and(|d| seen.insert(d)) {
            all.push(p);
            continue;
        }
        // A package can have thousands of files, and the folder tells which ones are folders.
        let mut inside = at(&p, fs::read_dir(&p))?
            .map(|e| e.and_then(|e| Ok((e.path(), !e.file_type()?.is_file()))))
            .collect::<io::Result<Vec<_>>>()?;
        // Paths compare part by part, and all of these begin with the same ones.
        inside.sort_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));
        for (p, folder) in inside {
            let name = p.file_name().map_or(&b""[..], OsStr::as_bytes);
            let other = name.starts_with(b".") || name.ends_with(b".md") || aside.contains(&p);
            if package && other {
                continue;
            }
            let marks = ["CACHEDIR.TAG", "Cargo.toml"].iter();
            let mut marks = marks.take(1 + package as usize).map(|n| p.join(n));
            match marks.find(|m| folder && m.exists()) {
                Some(mark) => walked.marks.push(mark),
                None => {
                    let dir = if folder { walked.note(&p) } else { None };
                    todo.push((dir, p))
                }
            }
        }
    }
    found.append(&mut all.into_iter().collect());
    Ok(())
}
/// Files in non-dependency `-L` directories, where rustc may find a static library to bundle.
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
    fn a_package_is_walked_again_after_any_change_to_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("package");
        let deep = root.join("src/deep");
        let (kept, one, two) = (
            root.join("kept"),
            dir.path().join("1"),
            dir.path().join("2"),
        );
        for d in [&deep, &kept, &one, &two] {
            fs::create_dir_all(d)?;
        }
        for f in [
            deep.join("a"),
            kept.join("Cargo.toml"),
            one.join("b"),
            two.join("c"),
        ] {
            fs::write(f, "")?;
        }
        std::os::unix::fs::symlink(&one, dir.path().join("link"))?;
        std::os::unix::fs::symlink(dir.path().join("link"), root.join("link"))?;
        let tick = || sleep(Duration::from_millis(50));
        let list = || -> Result<_> {
            tick();
            let roots = vec![(root.clone(), true), (root.join("later"), false)];
            let found = below(roots.clone())?;
            assert!(Arc::ptr_eq(&found, &below(roots)?), "walked twice");
            Ok(found)
        };
        let mut before = list()?;
        let link = dir.path().join("link");
        let changes: [(&str, &dyn Fn() -> io::Result<()>); 6] = [
            ("a new file", &|| fs::write(deep.join("new"), "")),
            ("a file is gone", &|| fs::remove_file(deep.join("a"))),
            ("another name", &|| {
                fs::rename(&deep, root.join("src/other"))
            }),
            ("no longer a package", &|| {
                fs::remove_file(kept.join("Cargo.toml"))
            }),
            ("a link elsewhere", &|| {
                fs::remove_file(&link)?;
                std::os::unix::fs::symlink(&two, &link)
            }),
            ("a folder that was not there", &|| {
                fs::create_dir(root.join("later"))
            }),
        ];
        fs::write(kept.join("d"), "")?;
        for (what, change) in changes {
            change()?;
            let now = list()?;
            assert_ne!(now, before, "{what}");
            before = now;
        }
        Ok(())
    }
    /// The time of the folder can be the same after the next change.
    #[test]
    fn a_folder_that_has_just_changed_is_walked_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let list = || below(vec![(dir.path().into(), true)]);
        for n in 0..50 {
            fs::write(dir.path().join(n.to_string()), "")?;
            assert_eq!(list()?.len(), n + 1);
        }
        Ok(())
    }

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
