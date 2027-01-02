//! A build script on a worker, with the C compiles and other tools it starts.
//!
//! A script that does not find a tool or a header often goes on and builds something else, so a
//! run counts only if the worker had all that the script looked for. Until it does, a script can
//! compile everything in vain, so a worker ends such a run soon after it has looked for what is only
//! on this machine.
use super::{
    listing, looked_for, needed, ordinary, quote, settings, shown, Errand, Order, Past, Told, DISK,
    GROUPS, JOBS, JOBSERVER, MACHINE, NEEDED,
};
use crate::{
    execution::client::Client,
    worker::{
        asked,
        executor::{Request, Run},
        sent::shared,
        services::Services,
        stage::Stage,
        toolchain::{self, c_tools, executable, is_for, C_TOOLS},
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
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// The worker shows those of this machine. Every `ls` looks for SELinux in the first, and `sort`
/// takes a part of the memory.
pub const SHOWN: [&str; 3] = ["/proc/filesystems", "/proc/meminfo", "/proc/version"];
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
/// An error if the loader puts a library of the user's into every program.
pub fn loads_nothing_more(request: &Request) -> Result<()> {
    for k in ["LD_PRELOAD", "LD_AUDIT"] {
        ensure!(request.var(k).is_none(), "{k} is set");
    }
    ensure!(
        !Path::new("/etc/ld.so.preload").exists(),
        "this machine has /etc/ld.so.preload"
    );
    Ok(())
}
impl Script<'_> {
    pub async fn run(
        &self,
        client: &Client,
        services: &Services,
        past: Past,
    ) -> Result<(Run, Value)> {
        let (request, sys) = (self.request, self.sys);
        loads_nothing_more(request)?;
        let compilers = c_tools(request);
        let tools = Blob::of(&("tools of a build script", self.tools, sys, &compilers))?;
        // Few scripts need a C compiler and its headers, and those are many files.
        let key = Blob::of(&(&tools, request.var("CARGO_PKG_NAME").map(OsStr::as_bytes)))?;
        let rustc = executable(request, request.var("RUSTC").context("no RUSTC")?)?;
        // Most scripts start rustc.
        let start = vec![sys.join("bin/rustc"), rustc.clone()];
        let more = BTreeSet::new;
        let mut errand = Errand::new(client, services, request, sys, key, start, more)?;
        (errand.kind, errand.past) = (tools, past);
        errand.first = PathBuf::from(&request.program);
        // The program that Cargo starts around rustc is Kiri itself, which only starts rustc there.
        let wrapper = request.var("RUSTC_WRAPPER").filter(|w| {
            let path = request.var("PATH");
            crate::worker::is_this(w, &request.cwd, path)
        });
        let wrapper = wrapper.map(|w| executable(request, w)).transpose()?;
        let program = PathBuf::from(&request.program);
        // Other scripts have packages of their own.
        let own = self.trees.iter().cloned().chain([self.out.to_owned()]);
        let named = [&program, &rustc].into_iter().chain(&wrapper);
        errand.belongs(own.collect(), named.cloned());
        let targets = ["TARGET", "HOST"].map(|t| request.var(t).unwrap_or_default());
        // Every shell takes all variables, so what can go at all goes at once.
        let first = |k: &str| of_a_session(k) || read_by_scripts(k) || for_compilers(k, &targets);
        errand.variables(&[], first)?;
        let mut files: BTreeSet<_> = toolchain::files(sys)?.into_iter().collect();
        files.extend(shared(&services.digests, request, [&program]).unwrap_or_default());
        for t in &self.trees {
            errand.sent.tree(t)?;
        }
        // The last can be rustup's, in a folder that is closed to others.
        for p in files.into_iter().chain([program, rustc.clone()]) {
            errand.sent.give(&p);
        }
        if let Some(at) = wrapper {
            errand.sent.give(&at);
            let loaded = shared(&services.digests, request, [&at]).unwrap_or_default();
            loaded.iter().for_each(|p| errand.sent.give(p));
            errand.vars.insert("KIRI".into(), "off".into());
        }
        let compilers = compilers.into_keys().chain([rustc]);
        let mut compilers: BTreeSet<_> = compilers.filter_map(|p| p.canonicalize().ok()).collect();
        compilers.insert(sys.join("bin/rustc").canonicalize()?);
        // With `KIRI=off` it only starts rustc.
        compilers.insert(env::current_exe()?.canonicalize()?);
        errand.compilers = compilers;
        let out = errand.sent.real(self.out);
        errand.writes.push(out.join(""));

        errand.as_here(Some(self.out))?;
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
            any: true,
            foreign: true,
            ends: true,
            state: None,
            dwo: None,
        };
        let (done, told) = errand.run(&mut order).await?;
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

/// The programs in these folders that one of the files names, if it is a script such as
/// `configure`. It starts one after the other.
fn named<'a>(programs: &[PathBuf], files: impl Iterator<Item = &'a PathBuf>) -> BTreeSet<PathBuf> {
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
    for p in files {
        let mut start = [0; 2];
        let script = fs::File::open(p).and_then(|mut f| f.read_exact(&mut start));
        if script.is_err() || start != *b"#!" {
            continue;
        }
        let text = fs::read(p).unwrap_or_default();
        let part = |b: &u8| b.is_ascii_alphanumeric() || b"_-+.".contains(b);
        let words = text.split(|b| !part(b)).filter(|w| !w.is_empty());
        found.extend(words.filter_map(|w| all.get(OsStr::from_bytes(w)).cloned()));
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
/// The same path in the packages beside this one: whoever reads a workspace asks each member the
/// same.
pub fn in_other_members(p: &OsStr) -> Vec<OsString> {
    let is_package = |d: &&Path| d.join("Cargo.toml").is_file();
    let mut packages = Path::new(p).ancestors().skip(1).filter(is_package);
    let (Some(own), Some(_)) = (packages.next(), packages.next()) else {
        return vec![];
    };
    // With the slash that a listed folder has at its end.
    let rest = &p.as_bytes()[own.as_os_str().len()..];
    let beside = own.parent().and_then(|d| fs::read_dir(d).ok());
    let beside = beside.into_iter().flatten().flatten().map(|e| e.path());
    let there = beside.filter(|d| is_package(&&**d)).map(|d| {
        let mut p = d.into_os_string();
        p.push(OsStr::from_bytes(rest));
        p
    });
    there.filter(|p| Path::new(p).exists()).collect()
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
        } else if p.is_file() && fs::File::open(&p).is_ok() {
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
    /// What goes with files that were missing, as a tool stops at the first that it cannot go on
    /// without: all of the C toolchain with one of its programs, all of a package that Cargo has
    /// fetched, and else the rest of the folder.
    pub fn around(&self, missing: &BTreeSet<OsString>) -> BTreeSet<OsString> {
        let (services, request) = (self.services, self.request);
        let mut more = missing.clone();
        let tools = c_tools(request);
        // `/bin` and `/usr/bin` may be the same folder.
        let real = |p: &Path| p.canonicalize().ok();
        let programs: BTreeSet<_> = tools.keys().filter_map(|p| real(p)).collect();
        let lacks = |p: &OsString| real(Path::new(p)).is_some_and(|p| programs.contains(&p));
        if more.iter().any(lacks) {
            let key = Blob::of(&("C toolchain", &self.kind)).ok();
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
            let own = |p: &&PathBuf| self.own.iter().any(|t| p.starts_with(t));
            let named = named(&programs, self.sent.files.iter().filter(own));
            let loaded = shared(&services.digests, request, &named).unwrap_or_default();
            more.extend(named.into_iter().chain(loaded).map(Into::into));
        }
        let installed = ["/usr", "/lib", "/opt"].map(Path::new);
        let fetched = settings::fetched(request);
        let there = missing
            .iter()
            .filter_map(|p| Path::new(p).canonicalize().ok());
        let packages: Vec<_> = there
            .filter_map(|p| {
                let below = |d: &&Path| fetched.iter().any(|f| d.starts_with(f));
                let mut above = p.ancestors().take_while(below);
                above
                    .find(|d| d.join("Cargo.toml").is_file())
                    .map(Path::to_owned)
            })
            .collect();
        // What packages install. Settings and the user's own files go one by one, also if a link
        // of the system leads there.
        let sys = real(self.sys);
        let installed = |d: &PathBuf| {
            installed
                .iter()
                .copied()
                .chain(sys.as_deref())
                .any(|i| d.starts_with(i))
        };
        let folders = missing.iter().map(Path::new);
        let folders = folders.filter_map(|p| if p.is_dir() { Some(p) } else { p.parent() });
        let folders: BTreeSet<_> = folders
            .filter_map(real)
            .filter(installed)
            .chain(packages)
            .collect();
        for f in folders {
            let mut all = vec![];
            if small(&f, &mut all, &mut 0) {
                more.extend(all.into_iter().map(PathBuf::into_os_string));
            }
        }
        more
    }
    /// For a command that can start anything: what a program can ask about the machine and the user.
    pub fn as_here(&mut self, out: Option<&Path>) -> Result<()> {
        self.tell(MACHINE, machine()?)?;
        self.tell(GROUPS, groups()?)?;
        if let Some(out) = out {
            self.tell(DISK, disk(out)?)?;
        }
        for p in SHOWN {
            self.tell(&shown(Path::new(p)).to_string_lossy(), fs::read(p)?)?;
        }
        // Cargo names folders in the last, and the loader looks for them.
        let folders =
            ["TMPDIR", "LD_LIBRARY_PATH"].map(|k| self.request.var(k).unwrap_or_default());
        let folders = folders.into_iter().flat_map(env::split_paths);
        for dir in folders.chain(["/tmp".into()]).filter(|d| d.is_absolute()) {
            self.sent.look(dir)?;
        }
        Ok(())
    }
    /// Give it what its programs read, which `first` and `ordinary` know, and what the package's
    /// build script set, `made`. Whatever else is known not to be a secret it gets once somebody
    /// asks: the service keeps the values. With these tools others may have asked before. An error
    /// if it is not worth a try with these.
    pub fn variables(&mut self, made: &[&str], first: impl Fn(&str) -> bool) -> Result<()> {
        let request = self.request;
        let known = needed(self.services, &self.names()?).unwrap_or_default();
        let written = settings::written(request, &self.own);
        for (k, v) in &request.env {
            let (Some(k), Some(v)) = (k.to_str(), v.to_str()) else {
                continue;
            };
            // A pipe of another kind has a name, and this is not the place for it.
            let numbers = |v: &str| {
                let auth = v.split_whitespace().find_map(|w| w.strip_prefix(JOBSERVER));
                auth.is_some_and(|a| a.bytes().all(|b| b == b',' || b.is_ascii_digit()))
            };
            if k == "CARGO_MAKEFLAGS" && !numbers(v) {
                continue;
            }
            let told = made.contains(&&*format!("{k}={v}"));
            let session = of_a_session(k) || read_by_scripts(k) || for_compilers(k, &[]);
            let later = session || written.contains(k);
            let name = OsString::from(format!("${k}"));
            let asked = later && (known.contains(&name) || self.past.needs.contains(&name));
            if ordinary(k) || first(k) || told || asked {
                self.vars.insert(k.into(), v.into());
            } else if later {
                self.later.insert(k.into(), v.into());
            }
        }
        self.past.is_worth(&self.stay())
    }
    /// Where it is known which variables others with these tools asked for.
    fn names(&self) -> Result<Blob> {
        Blob::of(&("variables", &self.kind))
    }
    /// The variables that it never gets.
    pub fn stay(&self) -> BTreeSet<String> {
        let unsent = self.unsent().into_iter();
        let unsent = unsent.filter(|k| !self.later.contains_key(&**k));
        unsent.map(Cow::into_owned).collect()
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
    /// If it lacked files or was ended, it can have done something else than here, and only that
    /// counts which it gets.
    /// `any`: all that it starts is heard.
    pub fn wants(&mut self, told: &Told, any: bool, whole: bool) -> Result<Vec<OsString>> {
        let unsent = self.unsent();
        if unsent.is_empty() {
            return Ok(vec![]);
        }
        // The first time it is rustc, unless it has found the first of them.
        let mut once = BTreeSet::from(JOBS);
        let rustc = self.only_hands_on(&self.first) && !self.vars.contains_key(JOBS[0]);
        let asked = told.asked.iter().flatten();
        let asked = asked.filter(|k| !(rustc && once.remove(k.as_str())));
        let names = asked.chain(&told.heard);
        let names = names.filter(|k| unsent.contains(k.as_str()));
        let mut wanted: BTreeSet<_> = names.cloned().collect();
        let mut why = "it reads a variable that stays here".to_owned();
        if let Some(who) = self.reads_all(told, any) {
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
            self.learn(&self.names()?, new.iter().cloned());
            let few = new.iter().take(5).map(|n| n.to_string_lossy().into_owned());
            self.lacked.push(few.collect());
        }
        Ok(new)
    }
    /// Who can have read all variables at once, or some without being heard.
    fn reads_all(&self, told: &Told, any: bool) -> Option<PathBuf> {
        let first = &self.first;
        // Without the trap nobody can tell whether it did.
        let trapped = told.asked.iter().flatten().any(|n| n == asked::SET);
        if told.all || !trapped {
            return Some(first.clone());
        }
        let others = self.others(told);
        // What a linker reads is known, so rustc's own one need not be heard.
        let known = |p: &Path| self.only_hands_on(first) && !others.contains(&p);
        let mut unheard = told.unheard.iter().map(Path::new);
        if let Some(p) = unheard.find(|p| !known(p)) {
            return Some(p.into());
        }
        // A macro can do in rustc what it likes, and is heard only in the first program.
        let later = told.started.iter().skip(1);
        let deaf = !self.only_hands_on(first) || { later }.any(|[p, _]| self.is_rustc(p));
        let macros = |p: &&OsString| {
            let p = Path::new(p);
            p.extension() == Some(OsStr::new("so"))
                && !p.starts_with(self.sys)
                && p.is_file()
                && self.own.iter().any(|d| p.starts_with(d))
        };
        if let Some(p) = told.looked.iter().filter(|_| deaf).find(macros) {
            return Some(p.into());
        }
        others
            .into_iter()
            .find(|p| !any || self.can_read_all(p, told))
            .map(Into::into)
    }
    /// What it started, or what that started, that is no compiler. What a compiler starts is a part
    /// of it.
    pub fn others<'t>(&self, told: &'t Told) -> Vec<&'t Path> {
        let (mut parts, mut others) = (BTreeSet::new(), vec![]);
        for [p, by] in &told.started {
            let part = *by != self.first && (self.only_hands_on(by) || parts.contains(by));
            if part || self.only_hands_on(p) {
                parts.insert(p);
            } else if *p != self.first {
                others.push(&**p);
            }
        }
        others
    }
    /// A compiler, or a part of one.
    pub fn only_hands_on(&self, p: &Path) -> bool {
        self.compilers.contains(p) || p.starts_with(self.sys.join("lib"))
    }
    fn is_rustc(&self, p: &Path) -> bool {
        let rustc = self.sys.join("bin/rustc").canonicalize();
        rustc.is_ok_and(|r| r == p) || *p == self.first && self.only_hands_on(p)
    }
    /// Whether it or a library of it can take all variables at once. The C library has them.
    fn can_read_all(&self, p: &Path, told: &Told) -> bool {
        // One that is not here was looked at there.
        let looked = told.made.contains(p.as_os_str());
        told.takes.contains(p.as_os_str()) || !looked && asked::takes_all(p)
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
        // Where rustc looks for libraries. It sorts what it finds.
        let known = self.listed.iter().map(PathBuf::as_path).chain([self.sys]);
        let known: Vec<_> = known.map(|d| self.sent.real(d)).collect();
        for [by, dir, names] in &told.listed {
            let at = self.sent.real(Path::new(dir));
            let rustc = self.only_hands_on(Path::new(by));
            let known = rustc && (known.contains(&at) || at.starts_with(&known[known.len() - 1]));
            // What it made itself has another order every time. That may be gone.
            if known || !at.is_dir() || self.is_written(&dir_of(dir)) {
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
        "CARGO_MAKEFLAGS",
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
    let settings = ["PATH", "LIBDIR", "SYSROOT_DIR"].map(|s| format!("PKG_CONFIG_{s}"));
    let settings = settings.iter().map(String::as_str);
    let mut tools = settings.chain(C_TOOLS);
    names.contains(&k) || k.starts_with("MALLOC_") || tools.any(|t| is_for(k, t, targets))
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
