//! A compile on a worker.
use super::{environment, quote, tried, Errand, Order};
use crate::{
    execution::client::Client,
    worker::{
        depinfo,
        executor::{Request, Run},
        files::{declared, libraries, wait_for_writers},
        kinds::compile::{clippy_files, Link},
        linker,
        rustc::{codegen, Unit},
        services::Services,
        toolchain::{self, executable},
    },
    Blob,
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// Where the linker lists what it read.
const LINKED: &str = "linked";

pub struct Compile<'a> {
    pub request: &'a Request,
    pub unit: &'a Unit,
    pub sys: &'a Path,
    /// The compiler, and the linker if this links.
    pub tools: &'a Blob,
    /// Those that rustc reads.
    pub crates: BTreeSet<PathBuf>,
    /// Files that are in the key because a macro may read them.
    pub covered: BTreeSet<PathBuf>,
    pub link: Option<&'a Link>,
}
impl Compile<'_> {
    pub async fn run(&self, client: &Client, services: &Services) -> Result<(Run, Value)> {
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
        // The linker's own parts can be in the user's folder too.
        let own = trees.iter().chain(&listed).chain(linkers).chain([&u.cwd]);
        errand.belongs(own.cloned().collect());
        // Whoever can read the store has these already, in the output of the script.
        errand.vars = environment(request, &declared(request, "rustc-env"));
        for t in trees
            .iter()
            .chain([&sys.join("lib/rustlib/src/rust/library")])
        {
            if t.is_dir() {
                errand.sent.tree(t)?;
            }
        }
        for p in self.files(services, clippy.is_some(), &errand.sent.files)? {
            errand.sent.give(&p);
        }
        for p in &self.covered {
            errand.sent.look(p)?;
        }
        let made = u.slots.iter().map(|n| u.out.join(n).with_extension(""));
        errand.writes.extend(made);
        // Kiri keeps no state of a compile that ran elsewhere.
        errand.writes.extend(u.incremental.clone());
        if let Some(dir) = request.var("TMPDIR") {
            errand.sent.look(dir)?;
        }
        for dir in &listed {
            errand.sent.look(dir)?;
        }
        errand.listed = listed;

        let first = clippy.as_ref().unwrap_or(&rustc).canonicalize()?;
        let order = Order {
            words: self.words(clippy.into_iter().chain([rustc]))?,
            out: &u.out,
            archive: "",
            expanded: &u.out.join(&u.slots[0]),
            after: &self.after(),
        };
        let alone = |missing: BTreeSet<PathBuf>| Ok(missing.into_iter().map(Into::into).collect());
        let (done, asked) = errand.run(&order, alone).await?;
        errand.heard(&asked, &first, linkers)?;
        let made = tempfile::tempdir_in(&u.out)?;
        let debug = done.names().filter(|n| u.debug_file(n));
        let outputs: Vec<_> = u.slots.iter().map(String::as_str).chain(debug).collect();
        let (mut fetch, mut copies) = (BTreeMap::new(), vec![]);
        for n in outputs.iter().copied().chain(u.links.then_some(LINKED)) {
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
        if let Some(link) = self.link {
            fs::copy(made.path().join(LINKED), &link.list)?;
        }
        for n in outputs {
            let p = made.path().join(n);
            let mode = if done.executable(n)? { 0o755 } else { 0o644 };
            fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
            wait_for_writers(&p);
            fs::rename(p, u.out.join(n))?;
        }
        Ok((done.finished(), errand.facts))
    }
    /// The package, and what its build script made.
    fn trees(&self) -> Result<Vec<PathBuf>> {
        let package = self.request.var("CARGO_MANIFEST_DIR");
        let mut trees = vec![PathBuf::from(package.context("manifest directory")?)];
        trees.extend(self.request.var("OUT_DIR").map(PathBuf::from));
        Ok(trees)
    }
    /// What it needs for sure.
    fn files(
        &self,
        services: &Services,
        clippy: bool,
        package: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        let u = self.unit;
        let mut files: BTreeSet<_> = toolchain::files(self.sys)?.into_iter().collect();
        if clippy {
            files.extend(clippy_files(self.request)?);
        }
        files.insert(u.source.clone());
        files.extend(self.crates.iter().cloned());
        let built: Vec<_> = files
            .iter()
            .chain(package)
            .filter_map(|p| sources(p, &u.cwd))
            .collect();
        files.extend(built.into_iter().flatten());
        for (kind, dir) in &u.search {
            let found = libraries(&services.digests, kind, dir)?;
            files.extend(found.into_iter().flatten().map(|(p, _)| p));
            if u.links {
                files.extend(linker::names(dir).iter().map(|n| dir.join(n)));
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
/// The sources of a compiled crate, from the dep-info beside it. rustc reads them again
/// to expand and to quote the macros of that crate.
fn sources(library: &Path, cwd: &Path) -> Option<Vec<PathBuf>> {
    let compiled = ["rmeta", "rlib"].map(OsStr::new);
    library.extension().filter(|x| compiled.contains(x))?;
    let name = library.file_stem()?.to_str()?.strip_prefix("lib")?;
    let list = fs::read(library.with_file_name(format!("{name}.d"))).ok()?;
    let files = depinfo::parse(&list).ok()?.files.into_iter();
    Some(files.map(|p| cwd.join(p)).filter(|p| p.is_file()).collect())
}
