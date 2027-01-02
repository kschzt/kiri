//! A compile on a worker.
use super::{messages, needed, quote, tried, umask, Errand, Order, Past};
use crate::{
    execution::client::Client,
    worker::{
        depinfo,
        executor::{Request, Run},
        files::{library_files, wait_for_writers},
        kinds::compile::{clippy_files, Link},
        linker,
        pieces::{self, Pieces},
        rustc::{codegen, Unit},
        services::Services,
        state::{Left, Plan, LIST},
        toolchain::{self, executable},
    },
    Blob,
};
use anyhow::{ensure, Context, Result};
use memchr::memmem;
use serde_json::{json, Value};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    env::consts::DLL_EXTENSION,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

/// Where the linker lists what it read.
const LINKED: &str = "linked";

/// What a compile on another machine needs.
pub struct Compile<'a> {
    pub request: &'a Request,
    pub unit: &'a Unit,
    pub sys: &'a Path,
    /// The compiler, and the linker if this links.
    pub tools: &'a Blob,
    /// Those that rustc reads.
    pub crates: BTreeSet<PathBuf>,
    /// Files that are in the key because a macro may read them.
    pub covered: Arc<BTreeSet<PathBuf>>,
    /// Variables that the build script of the package set, `name=value`.
    pub made: Vec<&'a str>,
    pub link: Option<&'a Link>,
    /// Whether large outputs may come in pieces. Not what other workers read: they need it whole,
    /// and the service has it then.
    pub split: bool,
    /// If rustc keeps state.
    pub state: Option<Plan>,
}
impl Compile<'_> {
    pub async fn run(
        &self,
        client: &Client,
        services: &Services,
        past: Past,
    ) -> Result<(Run, Value)> {
        let (request, u, sys) = (self.request, self.unit, self.sys);
        let real = executable(request, &request.program)?.canonicalize()?;
        let rustc = sys.join("bin/rustc");
        // Around rustc there is only a program of the same toolchain, Clippy. In rustc's
        // place any other program may add arguments of its own.
        let clippy = request.wrapped().then(|| real.clone());
        ensure!(
            clippy.is_some()
                || real == rustc.canonicalize()?
                || real.file_name() == Some(OsStr::new("rustup")),
            "RUSTC is not the toolchain's own compiler"
        );
        let mut tools = vec![rustc.clone()];
        tools.extend(clippy.clone());
        let linkers = self.link.map_or(&[][..], |l| &l.programs);
        tools.extend(linkers.iter().cloned());
        // A linker stops at the first file that it misses.
        let parts = || {
            let looked = self.link.map(|l| linked_here(request, sys, l));
            looked.and_then(Result::ok).unwrap_or_default()
        };
        // The identity of the tools leaves out where the toolchain is.
        let key = Blob::of(&(self.tools, sys))?;
        let trees = self.trees()?;
        let mut listed = vec![u.out.clone()];
        listed.extend(u.dependency.iter().cloned());
        listed.extend(u.search.iter().map(|(_, dir)| dir.clone()));
        let mut errand = Errand::new(client, services, request, sys, key, tools, parts)?;
        errand.past = past;
        // The linker's own parts can be in the user's folder too.
        let own = trees.iter().chain(&listed).chain(linkers).chain([&u.cwd]);
        errand.belongs(own.cloned().collect(), self.crates.iter().cloned());
        // Whoever can read the store has these already, in the output of the script.
        errand.variables(&self.made, |_| false)?;
        for t in trees
            .iter()
            .chain([&sys.join("lib/rustlib/src/rust/library")])
        {
            if t.is_dir() {
                errand.sent.tree(t)?;
            }
        }
        for p in self.files(clippy.is_some())? {
            errand.sent.give(&p);
        }
        // rustc reads a source of a dependency again to expand and to quote its macros, and
        // seldom another one, to quote it in a message. Those would be most of what it gets.
        let known = needed(services, &messages()?).unwrap_or_default();
        let compiled = self.crates.iter().chain(&errand.sent.files);
        let sources = compiled.filter_map(|p| sources(services, p, &u.cwd));
        for (p, defines) in sources.flatten().collect::<Vec<_>>() {
            if defines || known.contains(p.as_os_str()) {
                errand.sent.give(&p);
            } else {
                errand.left.insert(p);
            }
        }
        for p in &*self.covered {
            errand.sent.look(p)?;
        }
        let made = u.slots.iter().map(|n| u.out.join(n).with_extension(""));
        for p in made.chain(u.incremental.clone()) {
            let at = errand.sent.real(&p);
            errand.writes.push(at);
        }
        if let Some(dir) = request.var("TMPDIR") {
            errand.sent.look(dir)?;
        }
        for dir in &listed {
            errand.sent.look(dir)?;
        }
        errand.listed = listed;

        let first = clippy.as_ref().unwrap_or(&rustc).canonicalize()?;
        let compilers = [&first, &rustc].into_iter().chain(linkers);
        errand.compilers = compilers.filter_map(|p| p.canonicalize().ok()).collect();
        errand.first = first;
        let crates = self.crates.iter().filter_map(|p| p.canonicalize().ok());
        errand.libraries = crates.collect();
        // A macro can start any program.
        let shared_library = |p: &PathBuf| p.extension() == Some(OsStr::new(DLL_EXTENSION));
        let any = self.crates.iter().any(shared_library);
        let linkers = linkers.iter().filter_map(|p| p.canonicalize().ok());
        let foreign = any || { linkers }.any(|p| !errand.is_installed(&p));
        if any {
            errand.as_here(request.var("OUT_DIR").map(Path::new))?;
        }
        let mut order = Order {
            words: self.words(clippy.into_iter().chain([rustc]))?,
            out: &u.out,
            archive: "",
            expanded: &u.out.join(&u.slots[0]),
            split: match self.split {
                true => u.slots[1..]
                    .iter()
                    .map(|n| quoted(&u.out.join(n)))
                    .collect::<Result<_>>()?,
                false => vec![],
            },
            after: &self.after(),
            hears: true,
            any,
            foreign,
            ends: false,
            state: u.incremental.as_deref().zip(self.state.clone()),
            dwo: u.dwo(),
        };
        let (done, told) = errand.run(&mut order).await?;
        let began = Instant::now();
        let made = tempfile::tempdir_in(&u.out)?;
        let debug = done.names().filter(|n| u.debug_file(n));
        let outputs: Vec<_> = u.slots.iter().map(String::as_str).chain(debug).collect();
        let there: BTreeSet<_> = done.names().collect();
        let split = outputs.iter().map(|n| (*n, pieces::of(n, &there)));
        let split: BTreeMap<_, _> = split.filter(|(_, p)| !p.is_empty()).collect();
        let whole = outputs.iter().filter(|n| !split.contains_key(**n));
        let names = split.values().flatten().map(String::as_str);
        let state = there.get(LIST).copied();
        let names = names.chain(whole.copied()).chain(u.links.then_some(LINKED));
        let names = names.chain(state);
        let (mut fetch, mut copies) = (BTreeMap::new(), vec![]);
        for n in names {
            let to = made.path().join(n);
            match fetch.entry(done.output(n)?) {
                Entry::Vacant(e) => drop(e.insert(to)),
                Entry::Occupied(e) => copies.push((e.get().clone(), to)),
            }
        }
        client.fetch(fetch).await?;
        for (from, to) in copies {
            fs::copy(from, to)?;
        }
        let here = |pieces: &[String]| -> Vec<_> {
            let here = pieces.iter().map(|p| made.path().join(p));
            here.collect()
        };
        for (n, pieces) in &split {
            let mut to = fs::File::create(made.path().join(n))?;
            pieces::unpack(here(pieces), |from| Ok(io::copy(from, &mut to).map(drop)?))?;
        }
        if let Some(link) = self.link {
            fs::copy(made.path().join(LINKED), &link.list)?;
        }
        let mask = umask()?;
        for n in outputs {
            let p = made.path().join(n);
            let as_there = split.get(n).map_or(n, |p| &p[0]);
            // A service only keeps whether it can be executed.
            let mode = if done.executable(as_there)? {
                0o777
            } else {
                0o666
            };
            fs::set_permissions(&p, fs::Permissions::from_mode(mode & !mask))?;
            wait_for_writers(&p);
            fs::rename(p, u.out.join(n))?;
        }
        let plan = order.state.as_ref().map(|(_, plan)| plan);
        let left = u.incremental.is_some().then(|| {
            let list = state.and_then(|n| fs::read(made.path().join(n)).ok());
            Box::new(Left::new(told.took, list, |n| done.output(n).ok(), plan))
        });
        client.add("fetch", began.elapsed());
        errand.facts["state"] = json!(plan.map(Plan::event));
        let split = split.iter().map(|(n, pieces)| {
            let there = pieces.iter().map(|p| done.output(p));
            let there = there.collect::<Result<_>>()?;
            let pieces = Pieces::new(there, &here(pieces), &u.out.join(n))?;
            Ok(((*n).to_owned(), Arc::new(pieces)))
        });
        let run = Run {
            left,
            pieces: split.collect::<Result<_>>()?,
            ..done.finished()
        };
        Ok((run, errand.facts))
    }
    /// The package, and what its build script made.
    fn trees(&self) -> Result<Vec<PathBuf>> {
        let package = self.request.var("CARGO_MANIFEST_DIR");
        let mut trees = vec![PathBuf::from(package.context("manifest directory")?)];
        trees.extend(self.request.var("OUT_DIR").map(PathBuf::from));
        Ok(trees)
    }
    /// What it needs for sure.
    fn files(&self, clippy: bool) -> Result<BTreeSet<PathBuf>> {
        let u = self.unit;
        let mut files: BTreeSet<_> = toolchain::files(self.sys)?.into_iter().collect();
        if clippy {
            files.extend(clippy_files(self.request)?);
            // It looks for this one to name it in the dep-info.
            files.insert(u.cwd.join("Cargo.toml"));
        }
        files.insert(u.source.clone());
        files.extend(self.crates.iter().cloned());
        for (kind, dir) in &u.search {
            files.extend(library_files(kind, dir)?.into_iter().flatten());
            if u.links {
                // The objects are among those files.
                let names = linker::names(dir, &BTreeSet::new());
                files.extend(names.iter().map(|n| dir.join(n)));
            }
        }
        Ok(files)
    }
    /// The command, which begins with `programs` there.
    fn words(&self, programs: impl Iterator<Item = PathBuf>) -> Result<Vec<String>> {
        let list = self.link.map(|l| l.list.to_string_lossy());
        let list = list.unwrap_or_default();
        let args = self
            .request
            .args
            .iter()
            .skip(self.request.wrapped() as usize);
        let programs = programs.map(PathBuf::into_os_string);
        let words = programs.chain(args.cloned()).map(|a| {
            let a = a.to_str().context("non-UTF-8 argument")?;
            // The name of the temporary file differs each time.
            let report = a.strip_suffix(&*list).filter(|_| self.unit.links);
            Ok(quote(&match report {
                Some(report) => format!("{report}/.kiri/{LINKED}"),
                None => a.to_owned(),
            }))
        });
        words.collect()
    }
    /// Moves what it made to the output.
    fn after(&self) -> String {
        let u = self.unit;
        let made: Vec<_> = u.slots.iter().map(|n| quote(n)).collect();
        let mut after = format!(
            "(cd \"$made\" && mv {} \"$O\") 2>/dev/null\n",
            made.join(" ")
        );
        // See Unit::debug_file(). How many there are is not known before.
        if u.split {
            let unit = quote(u.stem());
            after += &format!(
                "for f in \"$made\"/{unit}*.dwo \"$made\"/*.dwp; do [ ! -f \"$f\" ] || mv \"$f\" \"$O\"; done\n"
            );
        }
        after + &format!("[ ! -e \"$K/{LINKED}\" ] || mv \"$K/{LINKED}\" \"$O\"")
    }
}
/// What rustc and the linker look for here with the options of this link.
fn linked_here(request: &Request, sys: &Path, link: &Link) -> Result<BTreeSet<OsString>> {
    let rustc = sys.join("bin/rustc");
    let list = link.list.to_string_lossy();
    let mut command = vec![rustc.as_os_str(), OsStr::new("main.rs")];
    let options = codegen(&request.args).into_iter().map(|(_, _, o)| o);
    // Those two are where this link writes.
    for o in options.filter(|o| !o.starts_with("incremental=") && !o.contains(&*list)) {
        command.extend(["-C", o].map(OsStr::new));
    }
    if let Some(target) = request.operand("--target") {
        command.extend(["--target".as_ref(), OsStr::new(target)]);
    }
    let mut looked = tried(request, "main.rs", "fn main() { println!(); }", &command)?;
    // The linker took the first that fits. The key has all of that name.
    let files = looked.iter().map(PathBuf::from).collect();
    let others = linker::candidates(&link.dirs, &files);
    looked.extend(others.into_iter().map(Into::into));
    Ok(looked)
}
/// The sources of a compiled crate, from the dep-info beside it, and whether each defines a macro.
fn sources(services: &Services, library: &Path, cwd: &Path) -> Option<Vec<(PathBuf, bool)>> {
    let compiled = ["rmeta", "rlib"].map(OsStr::new);
    library.extension().filter(|x| compiled.contains(x))?;
    let name = library.file_stem()?.to_str()?.strip_prefix("lib")?;
    let list = library.with_file_name(format!("{name}.d"));
    let asked = (list, cwd.to_owned());
    if let Some(known) = services.sources.lock().unwrap().get(&asked) {
        return Some(known.clone());
    }
    let files = depinfo::parse(&fs::read(&asked.0).ok()?).ok()?.files;
    let files = files.into_iter().filter_map(|p| {
        let p = cwd.join(p);
        let text = fs::read(&p).ok()?;
        Some((p, memmem::find(&text, b"macro_rules!").is_some()))
    });
    let files: Vec<_> = files.collect();
    let mut all = services.sources.lock().unwrap();
    all.insert(asked, files.clone());
    Some(files)
}
fn quoted(p: &Path) -> Result<String> {
    p.to_str().map(quote).context("non-UTF-8 path")
}
