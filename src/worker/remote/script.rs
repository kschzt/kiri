//! A build script on a worker, with the C compiles and other tools it starts.
//!
//! A script that does not find a tool or a header often goes on and builds something else, so a
//! run counts only if the worker had all that the script looked for.
use super::{
    listing, looked_for, needed, ordinary, quote, Errand, Order, Told, DISK, GROUPS, JOBSERVER,
    MACHINE, NEEDED,
};
use crate::{
    execution::client::Client,
    worker::{
        asked,
        executor::{Request, Run},
        files::modified,
        sent::{shared, Sent},
        services::Services,
        stage::Stage,
        toolchain::{self, c_tools, executable, is_for},
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{CString, OsStr, OsString},
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

/// A run that lacks something mostly ends early, and a script can start tools one after the
/// other of which none is known.
const ROUNDS: u32 = 10;
/// The worker shows those of this machine. Every `ls` looks for SELinux in the first, and `sort`
/// takes a part of the memory.
pub const SHOWN: [&str; 3] = ["/proc/filesystems", "/proc/meminfo", "/proc/version"];
/// The list for `super::own`, on the worker.
const FILES: &str = "/.kiri/files";
type Install<'a> = Box<dyn Fn(&Path) -> Result<()> + Send + Sync + 'a>;
/// What the run of a build script on another machine needs.
pub struct Script<'a> {
    pub request: &'a Request,
    pub sys: &'a Path,
    /// The compiler's identity.
    pub tools: &'a str,
    /// OUT_DIR.
    pub out: &'a Path,
    /// The package, and what other scripts made for this one.
    pub trees: Vec<PathBuf>,
    /// The name of the file with all that is in OUT_DIR.
    pub archive: &'static str,
    /// Where to list the variables that the script asks for.
    pub asked: Option<PathBuf>,
    /// Puts the archive in this folder into OUT_DIR.
    pub install: Install<'a>,
}
impl Script<'_> {
    pub async fn run(&self, client: &Client, services: &Services) -> Result<(Run, Value)> {
        let (request, sys) = (self.request, self.sys);
        for k in ["LD_PRELOAD", "LD_AUDIT"] {
            ensure!(request.var(k).is_none(), "{k} is set");
        }
        ensure!(
            !Path::new("/etc/ld.so.preload").exists(),
            "this machine has /etc/ld.so.preload"
        );
        let compilers = c_tools(request);
        let tools = Blob::of(&("tools of a build script", self.tools, sys, &compilers))?;
        // Few scripts need a C compiler and its headers, and those are many files.
        let key = Blob::of(&(&tools, request.var("CARGO_PKG_NAME").map(OsStr::as_bytes)))?;
        let rustc = executable(request, request.var("RUSTC").context("no RUSTC")?)?;
        // Most scripts start rustc.
        let start = vec![sys.join("bin/rustc"), rustc.clone()];
        let mut errand = Errand::new(client, services, request, sys, key, start, BTreeSet::new)?;
        errand.rounds = ROUNDS;
        // Other scripts have packages of their own.
        let own = self.trees.iter().cloned().chain([self.out.to_owned()]);
        errand.belongs(own.collect());
        let program = PathBuf::from(&request.program);
        let mut files: BTreeSet<_> = toolchain::files(sys)?.into_iter().collect();
        files.extend(shared(&services.digests, request, [&program]).unwrap_or_default());
        for t in &self.trees {
            errand.sent.tree(t)?;
        }
        for p in files.into_iter().chain([program]) {
            errand.sent.give(&p);
        }
        // Cargo names folders in the last, and the loader looks for them.
        let folders = ["TMPDIR", "LD_LIBRARY_PATH"].map(|k| request.var(k).unwrap_or_default());
        let folders = folders.into_iter().flat_map(env::split_paths);
        for dir in folders.chain(["/tmp".into()]).filter(|d| d.is_absolute()) {
            errand.sent.look(dir)?;
        }
        let named = Blob::of(&("variables", &tools))?;
        errand.variables(&named)?;
        let compilers = compilers.into_keys().chain([rustc]);
        let mut compilers: BTreeSet<_> = compilers.filter_map(|p| p.canonicalize().ok()).collect();
        compilers.insert(sys.join("bin/rustc").canonicalize()?);
        // With `KIRI=off` it only starts rustc.
        compilers.insert(env::current_exe()?.canonicalize()?);
        errand.compilers = Some(compilers);
        errand.writes.push(self.out.join(""));

        let given = [
            (FILES, modes(&errand.sent, &self.trees)?),
            (MACHINE, machine()?),
            (GROUPS, groups()?),
            (DISK, disk(self.out)?),
        ];
        for (at, text) in given {
            let from = errand.tmp.path().join(at.rsplit('/').next().unwrap_or(at));
            fs::write(&from, text)?;
            errand.extra.insert(at.into(), from);
        }
        for p in SHOWN {
            let from = errand.tmp.path().join(p.replace('/', "."));
            fs::write(&from, fs::read(p)?)?;
            errand.extra.insert(format!("/.kiri{p}").into(), from);
        }
        let text = |p: &OsString| p.to_str().map(quote).context("non-UTF-8 argument");
        let words = [&request.program].into_iter().chain(&request.args);
        let mut order = Order {
            words: words.map(text).collect::<Result<_>>()?,
            out: self.out,
            archive: self.archive,
            expanded: Path::new(""),
            split: vec![],
            after: "",
            hears: true,
            own: Some(FILES.into()),
        };
        let with =
            |missing: &[OsString]| around(services, request, sys, &tools, &self.trees, missing);
        let (done, told) = errand.run(&mut order, with).await?;
        if let (Some(list), Some(names)) = (&self.asked, &told.asked) {
            let names = names.iter().filter(|n| *n != asked::SET);
            fs::write(list, names.map(|n| format!("{n}\0")).collect::<String>())?;
        }
        let stage = Stage::beside(self.out)?;
        let archive = (done.output(self.archive)?, stage.join(self.archive));
        client.fetch([archive].into()).await?;
        (self.install)(stage.dir())?;
        Ok((done.finished(), errand.facts))
    }
}
/// The answer of `statfs` for this folder as programs get it.
fn disk(dir: &Path) -> Result<Vec<u8>> {
    let dir = CString::new(dir.as_os_str().as_bytes())?;
    // Safety: all zeros is one of its values, and it holds nothing but numbers.
    let mut all: libc::statfs = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::statfs(dir.as_ptr(), &mut all) } == 0,
        "no statfs"
    );
    let start = (&raw const all).cast::<u8>();
    Ok(unsafe { std::slice::from_raw_parts(start, size_of_val(&all)) }.to_vec())
}
/// The answer of `getgroups` as programs get it.
fn groups() -> Result<Vec<u8>> {
    let mut all = vec![0; unsafe { libc::getgroups(0, std::ptr::null_mut()) }.max(0) as usize];
    // Safety: there is room for as many.
    let count = unsafe { libc::getgroups(all.len() as i32, all.as_mut_ptr()) };
    ensure!(count == all.len() as i32, "no groups");
    Ok(all.into_iter().flat_map(u32::to_ne_bytes).collect())
}
/// The answer of `uname` as programs get it.
fn machine() -> Result<Vec<u8>> {
    // Safety: all zeros is one of its values, and it holds nothing but text.
    let mut all: libc::utsname = unsafe { std::mem::zeroed() };
    ensure!(unsafe { libc::uname(&mut all) } == 0, "no uname");
    let start = (&raw const all).cast::<u8>();
    Ok(unsafe { std::slice::from_raw_parts(start, size_of_val(&all)) }.to_vec())
}
/// For `super::own`: how the files in these folders are here.
fn modes(sent: &Sent, folders: &[PathBuf]) -> Result<Vec<u8>> {
    let mut list = vec![];
    let folders: Vec<_> = folders
        .iter()
        .filter_map(|d| d.canonicalize().ok())
        .collect();
    for p in sent
        .files
        .iter()
        .filter(|p| folders.iter().any(|d| p.starts_with(d)))
    {
        let m = fs::metadata(p)?;
        let (mode, (s, ns)) = (m.permissions().mode() & 0o777, modified(&m));
        list.extend(format!("{mode:o} {s} {ns} ").bytes());
        list.extend(p.as_os_str().as_bytes());
        list.push(0);
    }
    Ok(list)
}

/// For `watch`: the names in these folders, in the order in which a program gets them.
pub fn order(folders: &BTreeSet<PathBuf>) -> Vec<u8> {
    let mut list = vec![];
    for dir in folders {
        let Ok(names) = fs::read_dir(dir) else {
            continue;
        };
        list.extend(dir.as_os_str().as_bytes());
        for e in names.flatten() {
            list.push(0);
            list.extend(e.file_name().as_bytes());
        }
        list.push(b'\n');
    }
    list
}

/// What goes with files that were missing, as a tool stops at the first that it cannot go on
/// without: all of the C toolchain with one of its programs, and else the rest of the folder.
fn around(
    services: &Services,
    request: &Request,
    sys: &Path,
    key: &Blob,
    trees: &[PathBuf],
    missing: &[OsString],
) -> BTreeSet<OsString> {
    let mut more: BTreeSet<_> = missing.iter().cloned().collect();
    let tools = c_tools(request);
    // `/bin` and `/usr/bin` may be the same folder.
    let real = |p: &Path| p.canonicalize().ok();
    let programs: BTreeSet<_> = tools.keys().filter_map(|p| real(p)).collect();
    let lacks = |p: &OsString| real(Path::new(p)).is_some_and(|p| programs.contains(&p));
    if more.iter().any(lacks) {
        let key = Blob::of(&("C toolchain", key)).ok();
        let known = key.as_ref().and_then(|k| needed(services, k));
        more.extend(known.unwrap_or_else(|| {
            let all = toolchain(services, request, &tools);
            if let Some(key) = key {
                services.digests.remember(&(NEEDED, &key), &all);
                services.needed.lock().unwrap().insert(key, all.clone());
            }
            all
        }));
    }
    let path = request.var("PATH").unwrap_or_default();
    let programs: Vec<_> = env::split_paths(path).collect();
    let started = |p: &OsString| {
        Path::new(p)
            .parent()
            .is_some_and(|d| programs.iter().any(|b| b == d))
    };
    if missing.iter().any(started) {
        let named = named(&programs, trees);
        let loaded = shared(&services.digests, request, &named).unwrap_or_default();
        more.extend(named.into_iter().chain(loaded).map(Into::into));
    }
    // Each alone, as `ldd` fails for what is no program.
    for p in missing.iter().map(PathBuf::from).filter(|p| p.is_file()) {
        let loaded = shared(&services.digests, request, [&p]).unwrap_or_default();
        more.extend(loaded.into_iter().map(Into::into));
    }
    let installed = ["/usr", "/lib", "/opt"].map(Path::new);
    let folders: BTreeSet<PathBuf> = missing
        .iter()
        .map(Path::new)
        // What packages install. Settings and the user's own files go one by one.
        .filter(|p| [sys].iter().chain(&installed).any(|d| p.starts_with(d)))
        .filter_map(|p| if p.is_dir() { Some(p) } else { p.parent() })
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    for f in folders {
        let mut all = vec![];
        if small(&f, &mut all, &mut 0) {
            more.extend(all.into_iter().map(PathBuf::into_os_string));
        }
    }
    more
}
/// The programs in these folders that a script in the package names, such as `configure`. It
/// starts one after the other.
fn named(programs: &[PathBuf], trees: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut all = BTreeMap::new();
    for e in programs
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flatten()
        .flatten()
    {
        all.entry(e.file_name()).or_insert(e.path());
    }
    let mut found = BTreeSet::new();
    let mut todo = trees.to_vec();
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                todo.push(p);
                continue;
            }
            let mut start = [0; 2];
            let script = fs::File::open(&p).and_then(|mut f| f.read_exact(&mut start));
            if script.is_err() || start != *b"#!" {
                continue;
            }
            let text = fs::read(&p).unwrap_or_default();
            let part = |b: &u8| b.is_ascii_alphanumeric() || b"_-+.".contains(b);
            let words = text.split(|b| !part(b)).filter(|w| !w.is_empty());
            found.extend(words.filter_map(|w| all.get(OsStr::from_bytes(w)).cloned()));
        }
    }
    found
}
/// These tools with all that they load, and what is in the folders where a compiler looks for
/// headers without being told to.
fn toolchain(
    services: &Services,
    request: &Request,
    tools: &BTreeMap<PathBuf, Option<bool>>,
) -> BTreeSet<OsString> {
    let mut all = BTreeSet::new();
    for (p, c) in tools {
        if let Some(cc) = c {
            all.extend(compiled(request, p, *cc).unwrap_or_default());
        }
        all.insert(p.into());
        let loaded = shared(&services.digests, request, [p]).unwrap_or_default();
        all.extend(loaded.into_iter().map(Into::into));
    }
    let headers = all.iter().map(Path::new);
    // Also where this one is not.
    let headers = headers.filter(|p| HEADERS.iter().any(|h| p.ends_with(h)));
    let folders: BTreeSet<_> = headers
        .filter_map(|p| p.parent())
        .map(Path::to_owned)
        .collect();
    for f in folders {
        let mut found = vec![];
        if small(&f, &mut found, &mut 0) {
            all.extend(found.into_iter().map(PathBuf::into_os_string));
        }
    }
    all
}
const HEADERS: [&str; 3] = ["stddef.h", "stdio.h", "string"];
/// What a compiler looks for that makes a small program here. Not every compiler has what the
/// source includes.
fn compiled(request: &Request, driver: &Path, cc: bool) -> Result<BTreeSet<OsString>> {
    let (source, headers) = match cc {
        true => ("main.cc", &HEADERS[..]),
        false => ("main.c", &HEADERS[..2]),
    };
    let include = headers.iter().map(|h| format!("#include <{h}>\n"));
    let text = include.collect::<String>() + "int main(void) { return 0; }\n";
    let steps = "\"$0\" -c \"$1\" -o main.o && ar crs main.a main.o && \"$0\" main.o -o main";
    let shell = ["/bin/sh", "-c", steps].map(OsStr::new);
    let command = [&shell[..], &[driver.as_os_str(), source.as_ref()]].concat();
    looked_for(request, source, &text, &command)
}
/// The files below `dir` that this user can read, unless they are too many to send for the sake
/// of one of them.
fn small(dir: &Path, found: &mut Vec<PathBuf>, size: &mut u64) -> bool {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            // A link could lead anywhere.
            if !p.is_symlink() && !small(&p, found, size) {
                return false;
            }
        } else if fs::File::open(&p).is_ok() {
            *size += fs::metadata(&p).map_or(0, |m| m.len());
            found.push(p);
        }
        if found.len() > 10_000 || *size > 200_000_000 {
            return false;
        }
    }
    true
}

impl Errand<'_> {
    /// Give it what every script or its compilers read. Whatever else is known not to be a secret
    /// it gets once somebody asks: the service keeps the values.
    fn variables(&mut self, key: &Blob) -> Result<()> {
        let request = self.request;
        let targets = ["TARGET", "HOST"].map(|t| request.var(t).unwrap_or_default());
        let known = needed(self.services, key).unwrap_or_default();
        self.names = Some(key.clone());
        for (k, v) in &request.env {
            let (Some(k), Some(v)) = (k.to_str(), v.to_str()) else {
                continue;
            };
            // A pipe of another kind has a name, and this is not the place for it.
            let numbers = |v: &str| {
                let auth = v.split_whitespace().find_map(|w| w.strip_prefix(JOBSERVER));
                auth.is_some_and(|a| a.bytes().all(|b| b == b',' || b.is_ascii_digit()))
            };
            let first = match k {
                "CARGO_MAKEFLAGS" => numbers(v),
                _ => ordinary(k) || read_by_scripts(k) || for_compilers(k, &targets),
            };
            if first || known.contains(OsStr::new(&format!("${k}"))) && of_a_session(k) {
                self.vars.insert(k.into(), v.into());
            } else if of_a_session(k) {
                self.later.insert(k.into(), v.into());
            }
        }
        // The program that Cargo starts around rustc is Kiri itself, which only starts rustc there.
        let wrapper = request.var("RUSTC_WRAPPER").filter(|w| {
            let path = request.var("PATH");
            crate::worker::is_this(w, &request.cwd, path)
        });
        if let Some(w) = wrapper {
            let at = executable(request, w)?;
            self.sent.look(&at)?;
            let loaded = shared(&self.services.digests, request, [&at]).unwrap_or_default();
            loaded.iter().for_each(|p| self.sent.give(p));
            self.vars.insert("KIRI".into(), "off".into());
        }
        Ok(())
    }
    /// The variables that are set here and that the worker does not get. Those of Kiri are
    /// others for every build.
    pub fn unsent(&self) -> BTreeSet<Cow<'_, str>> {
        let names = self.request.env.keys().map(|k| k.to_string_lossy());
        let unsent = |k: &str| !self.vars.contains_key(k) && !k.starts_with("KIRI");
        names.filter(|k| unsent(k)).collect()
    }
    /// The variables that it asked for and did not get, which the next run has. An error if one
    /// of them stays here. Only names are told: the value may be a token, and others can read
    /// the store.
    /// If it lacked files, it can have done something else than here, and only that counts which
    /// it gets.
    pub fn wants(&mut self, told: &Told, whole: bool) -> Result<Vec<OsString>> {
        let unsent = self.unsent();
        if unsent.is_empty() {
            return Ok(vec![]);
        }
        let names = told.asked.iter().flatten().chain(&told.heard);
        let names = names.filter(|k| unsent.contains(k.as_str()));
        let mut wanted: BTreeSet<_> = names.cloned().collect();
        let mut why = "it reads a variable that stays here".to_owned();
        if let Some(who) = self.reads_all(told) {
            wanted = unsent.iter().map(|k| k.to_string()).collect();
            why = format!("nobody hears which variables {} reads", who.display());
        }
        drop(unsent);
        let mut new = vec![];
        for k in wanted {
            let value = self.later.remove(&k);
            if value.is_none() && !whole {
                continue;
            }
            let value = value.with_context(|| format!("{why}: {k}"))?;
            new.push(OsString::from(format!("${k}")));
            self.vars.insert(k, value);
        }
        if !new.is_empty() {
            if let Some(key) = &self.names {
                self.learn(key, new.iter().cloned());
            }
            let few = new.iter().take(5).map(|n| n.to_string_lossy().into_owned());
            self.lacked.push(few.collect());
        }
        Ok(new)
    }
    /// Who can have read all variables at once, or some without being heard.
    fn reads_all(&self, told: &Told) -> Option<PathBuf> {
        let first = PathBuf::from(&self.request.program);
        // Without the trap nobody can tell whether it did.
        let trapped = told.asked.iter().flatten().any(|n| n == asked::SET);
        if told.all || !trapped {
            return Some(first);
        }
        if let Some(p) = told.unheard.first() {
            return Some(p.into());
        }
        // A macro can do in rustc what it likes.
        let macros = |p: &&OsString| {
            let p = Path::new(p);
            p.extension() == Some(OsStr::new("so"))
                && !p.starts_with(self.sys)
                && p.is_file()
                && self.own.iter().any(|d| p.starts_with(d))
        };
        if let Some(p) = told.looked.iter().find(macros) {
            return Some(p.into());
        }
        // What a compiler starts is a part of it.
        let mut parts = BTreeSet::new();
        for [p, by] in &told.started {
            if self.only_hands_on(p)
                || by != &first && (self.only_hands_on(by) || parts.contains(by))
            {
                parts.insert(p);
            } else if *p != first && self.can_read_all(p, told) {
                return Some(p.into());
            }
        }
        None
    }
    /// A compiler, or a part of one.
    fn only_hands_on(&self, p: &Path) -> bool {
        let compilers = self.compilers.as_ref();
        compilers.is_some_and(|c| c.contains(p)) || p.starts_with(self.sys.join("lib"))
    }
    /// Whether it or a library of it can take all variables at once. The C library has them.
    fn can_read_all(&self, p: &Path, told: &Told) -> bool {
        // One that is not here was looked at there.
        if told.made.contains(p.as_os_str()) {
            return false;
        }
        let libraries = shared(&self.services.digests, self.request, [&p.to_owned()]);
        let Ok(libraries) = libraries else {
            return true;
        };
        asked::takes_all(p) || libraries.iter().any(|l| asked::takes_all(l))
    }
    /// An error if a program that is no compiler can have seen by something else that it is not
    /// on this machine.
    pub fn asks_alike(&mut self, told: &Told) -> Result<()> {
        for [by, path] in &told.asks {
            // Rust's standard library counts the processors by it.
            ensure!(
                path != "/proc/self/cgroup" || self.only_hands_on(Path::new(by)),
                "{} asks how much of the machine it may use",
                by.display()
            );
        }
        Ok(())
    }
    /// The folders that a program found in another order than here, which the next run has in this
    /// order. An error if this one had it already.
    pub fn lists_alike(&mut self, told: &Told, whole: bool) -> Result<Vec<OsString>> {
        let mut new = vec![];
        for [by, dir, names] in &told.listed {
            let at = self.sent.real(Path::new(dir));
            // What it made itself has another order every time.
            if self.only_hands_on(Path::new(by)) || self.is_written(&dir_of(dir)) {
                continue;
            }
            let here = fs::read_dir(&at).into_iter().flatten().flatten();
            if listing(here.map(|e| e.file_name())) == *names {
                continue;
            }
            if !self.ordered.contains(&at) {
                self.sent.look(dir_of(dir))?;
                new.push(dir_of(dir));
            } else if whole {
                let (by, dir) = (by.display(), dir.display());
                bail!("{by} lists {dir}, which has another order there");
            }
        }
        if !new.is_empty() {
            let shared = new.iter().filter(|p| self.is_shared(Path::new(p)));
            self.learn(&self.tools, shared.cloned());
            let few = new.iter().take(5);
            let few = few.map(|p| p.to_string_lossy().into_owned());
            self.lacked.push(few.collect());
        }
        Ok(new)
    }
}
/// With a slash at the end, as OUT_DIR itself is written to.
fn dir_of(dir: &OsStr) -> OsString {
    Path::new(dir).join("").into()
}
/// What Cargo sets for a build script besides what it sets for a compile.
fn read_by_scripts(k: &str) -> bool {
    let names = [
        "CARGO_ENCODED_RUSTFLAGS",
        "DEBUG",
        "HOST",
        "NUM_JOBS",
        "OPT_LEVEL",
        "PROFILE",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTDOC",
        "TARGET",
    ];
    let sets = ["CARGO_CFG_", "CARGO_FEATURE_", "CARGO_TRIM_PATHS_", "DEP_"];
    names.contains(&k) || sets.iter().any(|p| k.starts_with(p))
}
/// What C compilers, pkg-config and the C library read, for these targets.
fn for_compilers(k: &str, targets: &[&OsStr]) -> bool {
    let names = [
        "COMPILER_PATH",
        "CPATH",
        "C_INCLUDE_PATH",
        "CPLUS_INCLUDE_PATH",
        "OBJC_INCLUDE_PATH",
        "GCC_EXEC_PREFIX",
        "GCONV_PATH",
        "GLIBC_TUNABLES",
        "LIBRARY_PATH",
        "LOCPATH",
        "NASMENV",
        "NLSPATH",
        "SOURCE_DATE_EPOCH",
        "TZ",
        "TZDIR",
    ];
    let tools = [
        "CC",
        "CXX",
        "CPP",
        "AR",
        "AS",
        "LD",
        "NM",
        "RANLIB",
        "CFLAGS",
        "CXXFLAGS",
        "CPPFLAGS",
        "ASFLAGS",
        "ARFLAGS",
        "LDFLAGS",
        "CMAKE",
        "PKG_CONFIG",
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "PKG_CONFIG_SYSROOT_DIR",
    ];
    names.contains(&k) || k.starts_with("MALLOC_") || tools.iter().any(|t| is_for(k, t, targets))
}
/// What describes a session or a build of any user, and is no secret.
fn of_a_session(k: &str) -> bool {
    let names = [
        "CARGO_HOME",
        "CARGO_INCREMENTAL",
        "CARGO_TARGET_DIR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLORTERM",
        "COLUMNS",
        "DBUS_SESSION_BUS_ADDRESS",
        "DISPLAY",
        "EDITOR",
        "HOSTNAME",
        "LESSCLOSE",
        "LESSOPEN",
        "LINES",
        "LOGNAME",
        "LS_COLORS",
        "MAIL",
        "NO_COLOR",
        "OLDPWD",
        "PAGER",
        "PWD",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTDOCFLAGS",
        "RUSTFLAGS",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUST_RECURSION_COUNT",
        "SHELL",
        "SHLVL",
        "SSH_AGENT_PID",
        "SSH_AUTH_SOCK",
        "SSH_CLIENT",
        "SSH_CONNECTION",
        "SSH_TTY",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
        "TERM",
        "USER",
        "WAYLAND_DISPLAY",
        "_",
    ];
    let sets = [
        "CARGO_BUILD_",
        "CARGO_NET_",
        "CARGO_PROFILE_",
        "CARGO_TARGET_",
        "CARGO_TERM_",
        "XDG_",
    ];
    names.contains(&k) || sets.iter().any(|p| k.starts_with(p))
}
