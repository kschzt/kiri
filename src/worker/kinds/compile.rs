//! Compiling a library, a proc macro, a program or a test with rustc.
use crate::{
    worker::{
        depinfo::{self, exports_unreported, unreported},
        digest::key,
        executor::{Request, Run},
        files::{
            generated, libraries, listing, macro_inputs, modified, newest, wait_for_writers,
            Listing, Time,
        },
        linker,
        pipeline::Action,
        processor,
        rustc::{parse, without_state_folder, Unit},
        services::Services,
        stage::Stage,
        toolchain::{compiler, library_dirs},
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
    time::Instant,
};

pub struct Compile<'a> {
    services: &'a Services,
    /// As Cargo gave it. Keys are made from this one.
    given: &'a Request,
    /// The same, and it makes the linker list what it reads.
    request: Request,
    unit: Unit,
    sys: PathBuf,
    /// The compiler, and the linker if this links.
    tools: Blob,
    /// Where the linker looks for libraries.
    linker_dirs: Vec<PathBuf>,
    /// How long it took to identify the tools, in milliseconds.
    identified: u64,
    /// Where the linker lists what it read.
    linked: Option<tempfile::TempPath>,
}
/// None if this command cannot be stored, or there is no store. An event tells why.
pub fn recognise<'a>(services: &'a Services, request: &'a Request) -> Option<Compile<'a>> {
    // Not a compile: Cargo asks the compiler what it can do.
    let name = request.operand("--crate-name")?;
    if name == "___" || services.stores.tiers().is_empty() {
        return None;
    }
    let failed = |e: &anyhow::Error| {
        let event = json!({"phase":"library_local","reason":format!("{e:#}")});
        services.events.note(request, event);
    };
    let compile = || {
        ensure!(!request.wrapped(), "a workspace wrapper");
        let unit = parse(&request.args, &request.cwd)?;
        Compile::new(services, request, unit)
    };
    compile().inspect_err(failed).ok()
}
impl<'a> Compile<'a> {
    fn new(services: &'a Services, given: &'a Request, unit: Unit) -> Result<Self> {
        let (began, digests) = (Instant::now(), &services.digests);
        let (sys, mut tools) = compiler(digests, given, &given.program)?;
        let (mut request, mut linked, mut linker_dirs) = (given.clone(), None, vec![]);
        if unit.links {
            let (programs, dirs) = linker::programs(digests, given, &sys)?;
            linker_dirs = dirs.iter().map(|d| given.cwd.join(d)).collect();
            let list = tempfile::NamedTempFile::new()?.into_temp_path();
            let report = linker::report(digests, given, &programs, &list)?;
            request.args.push(report);
            linked = Some(list);
            tools = key(&(tools, programs))?;
        }
        Ok(Self {
            services,
            given,
            request,
            unit,
            sys,
            tools,
            linker_dirs,
            identified: began.elapsed().as_millis() as u64,
            linked,
        })
    }
}
impl Action for Compile<'_> {
    type Reads = Inputs;
    const LIST: &'static str = "inputs.json";
    type Before = Listing;

    fn request(&self) -> &Request {
        &self.request
    }
    fn out(&self) -> &Path {
        &self.unit.out
    }
    fn names(&self) -> &[String] {
        &self.unit.slots
    }
    fn may_add(&self, name: &str) -> bool {
        self.unit.debug_file(name)
    }
    fn read_by_compiles(&self) -> bool {
        let library = |n: &String| [".rlib", ".rmeta", ".so"].iter().any(|e| n.ends_with(e));
        self.unit.slots.iter().any(library)
    }
    fn event(&self, what: &str) -> Value {
        json!({"phase":format!("library_{what}"),"crate":self.unit.name,"identify_ms":self.identified})
    }
    fn selector(&self) -> Result<Blob> {
        // Branches differ in which files they have; each gets its own input list.
        let source = self.services.digests.of(&self.unit.source)?;
        selector(self, Some(source))
    }
    fn group(&self) -> Result<Blob> {
        selector(self, None)
    }
    fn key(&self, selector: &Blob, reads: &Inputs) -> Result<Blob> {
        product(self, selector, reads)
    }
    fn before(&self) -> Result<Listing> {
        Ok(listing(self.given, &self.unit))
    }
    /// rustc rewrites dep-info in place, so that one is copied.
    fn collect(&self, start: Time, stage: &mut Stage) -> Result<()> {
        for (i, n) in self.unit.slots.iter().enumerate() {
            let from = self.unit.out.join(n);
            if i == 0 {
                fs::copy(from, stage.join(n))?;
            } else {
                stage.hold(n, &from)?;
            }
        }
        let apart = self.unit.split.then(|| fs::read_dir(&self.unit.out));
        for e in apart.transpose()?.into_iter().flatten() {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str().filter(|n| self.unit.debug_file(n)) else {
                continue;
            };
            // Older ones are left from earlier builds.
            if newest(&e.metadata()?) >= start {
                stage.hold(name, &e.path())?;
            }
        }
        if let Some(list) = &self.linked {
            fs::copy(list, stage.join(LINKED))?;
        }
        Ok(())
    }
    fn reads(&self, _: &Run, stage: &Stage) -> Result<Inputs> {
        let mut inputs = observed(self, stage)?;
        // rustc does not notice such a file change, and would reuse what it made before.
        let reused = self.unit.incremental && inputs.assemble();
        ensure!(!reused, "an incremental compile with assembler includes");
        if self.unit.links {
            let list = fs::read_to_string(stage.join(LINKED))?;
            let read = linker::consumed(&self.unit, &self.sys, &list)?;
            inputs.linked.extend(read);
        }
        Ok(inputs)
    }
    fn unchanged(&self, before: Listing, start: Time, reads: &Inputs) -> Result<()> {
        unchanged(self, reads, before, start)
    }
    fn install(&self, stage: &Path) -> Result<()> {
        for e in fs::read_dir(stage)? {
            let name = e?.file_name();
            if name.to_str().is_some_and(|n| self.unit.debug_file(n)) {
                fs::rename(stage.join(&name), self.unit.out.join(&name))?;
            }
        }
        for n in &self.unit.slots {
            wait_for_writers(&stage.join(n));
            fs::rename(stage.join(n), self.unit.out.join(n))?;
        }
        Ok(())
    }
}
const LINKED: &str = "linked";

/// Everything known before reading the input list, which it locates.
fn selector(c: &Compile, source: Option<Blob>) -> Result<Blob> {
    let u = &c.unit;
    // Variables rustc itself reads. Source-level env!() reads are listed in the
    // depfile and bound by value; product() adds those a proc macro commonly reads.
    let vars: Vec<_> = c
        .given
        .env
        .iter()
        .filter(|(k, _)| k.as_bytes().starts_with(b"RUSTC_") && !k.as_bytes().ends_with(b"WRAPPER"))
        .collect();
    // The width of the terminal only changes how messages are wrapped.
    let args: Vec<_> = without_state_folder(&c.given.args)
        .into_iter()
        .filter(|a| !a.as_bytes().starts_with(b"--diagnostic-width="))
        .collect();
    let key = key(&(
        "kiri/runner-library/selector/3",
        &c.tools,
        args,
        source,
        &u.cwd,
        vars,
    ))?;
    processor::bind(key, c.given.args.iter().filter_map(|a| a.to_str()))
}
/// Which inputs one successful compile read. Contents are never taken from here.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inputs {
    files: BTreeSet<PathBuf>,
    env: BTreeSet<String>,
    /// What can read files without reporting it: loaded proc macros, also those reached
    /// through a dependency, and sources and libraries that mention assembler includes.
    macros: BTreeSet<PathBuf>,
    /// What the linker read, or what a static library holds a copy of.
    linked: BTreeSet<PathBuf>,
}
/// `mod x;` is an error when both x.rs and x/mod.rs exist.
fn other_module(p: &Path) -> Option<PathBuf> {
    if p.file_name() == Some(OsStr::new("mod.rs")) {
        p.parent().map(|d| d.with_extension("rs"))
    } else {
        Some(p.with_extension("").join("mod.rs"))
    }
}
fn package_variable(k: &str) -> bool {
    k.starts_with("CARGO_PKG_")
        || k.starts_with("CARGO_MANIFEST_")
        || matches!(k, "CARGO_CRATE_NAME" | "OUT_DIR")
}
impl Inputs {
    /// Whether anything but a proc macro can read files: it mentions assembler includes.
    fn assemble(&self) -> bool {
        let shared = |p: &PathBuf| p.extension() == Some(OsStr::new("so"));
        !self.macros.iter().all(shared)
    }
}
/// Files of `OUT_DIR`, if anything mentions assembler includes.
fn assembles(c: &Compile, inputs: &Inputs) -> Result<BTreeSet<PathBuf>> {
    if !inputs.assemble() {
        return Ok(BTreeSet::new());
    }
    generated(c.given)
}
fn product(c: &Compile, selector: &Blob, inputs: &Inputs) -> Result<Blob> {
    let (u, digests) = (&c.unit, &c.services.digests);
    ensure!(inputs.files.contains(&u.source), "wrong input list");
    let externs = u.externs.iter().map(|(_, p)| p);
    let known = digests.all(inputs.files.iter().chain(externs).chain(&inputs.linked))?;
    let files: Vec<_> = inputs
        .files
        .iter()
        .map(|p| {
            let other = other_module(p).is_some_and(|p| p.exists());
            (p, &known[p], other)
        })
        .collect();
    let mut names = inputs.env.clone();
    let mut extra = Vec::new();
    if !inputs.macros.is_empty() {
        let (read, vars) = macro_inputs(c.given, u)?;
        let made = assembles(c, inputs)?;
        for p in read.into_iter().chain(made).chain(inputs.macros.clone()) {
            let b = p.is_file().then(|| digests.of(&p)).transpose()?;
            let dir = p.is_dir().then(|| p.canonicalize()).transpose()?;
            extra.push((p, b, dir));
        }
        names.extend(vars);
        names.extend(
            c.given
                .env
                .keys()
                .filter_map(|k| k.to_str())
                .filter(|k| package_variable(k))
                .map(Into::into),
        );
    }
    let vars: Vec<_> = names.iter().map(|k| (k, c.given.var(k))).collect();
    // An extern's metadata carries the hashes of everything below it.
    let externs: Vec<_> = u.externs.iter().map(|(n, p)| (n, p, &known[p])).collect();
    let search = || -> Result<Vec<_>> {
        let found = |(k, d)| Ok((k, d, libraries(digests, k, d)?));
        u.search.iter().map(|(k, d)| found((k, d))).collect()
    };
    if u.links || u.bundles {
        let linked: Vec<_> = inputs.linked.iter().map(|p| (p, &known[p])).collect();
        let names: Vec<_> = u
            .search
            .iter()
            .map(|(k, d)| (k, d, linker::names(d)))
            .collect();
        let candidates = linker::candidates(&c.linker_dirs, &inputs.linked);
        let kind = "kiri/runner-link/product/2";
        let linked = (linked, candidates, names);
        let link = key(&(kind, selector, files, extra, vars, externs, linked))?;
        return match u.bundles {
            true => key(&("kiri/runner-archive/product/1", link, search()?)),
            false => Ok(link),
        };
    }
    key(&(
        "kiri/runner-library/product/2",
        selector,
        files,
        extra,
        vars,
        externs,
        search()?,
    ))
}
/// The inputs of the compile that just finished, or an error if they may be incomplete.
fn observed(c: &Compile, stage: &Stage) -> Result<Inputs> {
    let (u, digests) = (&c.unit, &c.services.digests);
    let d = depinfo::parse(&fs::read(stage.join(&u.slots[0]))?)?;
    ensure!(
        d.outputs.iter().cloned().collect::<BTreeSet<_>>()
            == u.slots.iter().map(|n| u.out.join(n)).collect(),
        "unexpected compiler outputs"
    );
    let mut inputs = Inputs {
        files: d.files.into_iter().map(|p| u.cwd.join(p)).collect(),
        env: d.env.into_keys().collect(),
        macros: BTreeSet::new(),
        linked: BTreeSet::new(),
    };
    let mut unread: Vec<_> = inputs.files.iter().cloned().collect();
    while let Some(p) = unread.pop() {
        let Some(named) = unreported(&fs::read(&p)?)? else {
            continue;
        };
        inputs.macros.insert(p);
        for p in named.into_iter().map(|p| u.cwd.join(p)) {
            ensure!(p.is_file(), "no file {} to include", p.display());
            if inputs.files.insert(p.clone()) {
                unread.push(p);
            }
        }
    }
    // The new metadata lists every crate that was loaded, including proc macros
    // reached through a dependency.
    // What was linked or bundled has no such list, but its direct dependencies do.
    let last = u.links || u.bundles;
    let roots: Vec<PathBuf> = if last {
        u.externs.iter().map(|(_, p)| p.clone()).collect()
    } else {
        // rustc goes by the name of the file.
        let metadata = &u.slots[1];
        symlink(stage.source(metadata), stage.join(metadata))?;
        vec![stage.join(metadata)]
    };
    let mut list = String::new();
    for p in &roots {
        // The metadata may be in a file of its own, and only there.
        let alone = p.with_extension("rmeta");
        let apart = *p != alone && roots.contains(&alone);
        if p.extension() == Some(OsStr::new("so")) {
            inputs.macros.insert(p.clone());
            continue;
        }
        if last && exports_unreported(digests, p)? {
            inputs.macros.insert(p.clone());
        }
        if u.bundles {
            inputs.linked.insert(p.clone());
        }
        if apart {
            continue;
        }
        let o = c
            .given
            .start(&c.given.program)
            .env("RUSTC_BOOTSTRAP", "1")
            .arg("-Zls=root")
            .arg(p)
            .output()?;
        ensure!(o.status.success(), "cannot list loaded crates");
        let text = String::from_utf8(o.stdout)?;
        let (_, deps) = text
            .split_once("=External Dependencies=\n")
            .context("unknown crate listing")?;
        list += deps;
    }
    // Newer Cargo has a directory for each crate, so look into each of them only once.
    let sdk = names(library_dirs(&c.sys)?.iter().map(PathBuf::as_path));
    let dependency = names(u.library_dirs());
    let mut count = 0;
    for line in list.lines().filter(|l| !l.trim().is_empty()) {
        let w: Vec<_> = line.split_whitespace().collect();
        let kind = w
            .iter()
            .position(|w| *w == "kind")
            .and_then(|i| w.get(i + 1));
        let types: &[&str] = match kind {
            // Before Rust 1.94 these were called Explicit and Implicit.
            Some(&"Unconditional" | &"Conditional" | &"Explicit" | &"Implicit") => {
                &["rmeta", "rlib"]
            }
            Some(&"MacrosOnly") => &["so"],
            _ => bail!("unknown crate listing"),
        };
        count += 1;
        let find = |all: &BTreeMap<OsString, PathBuf>| {
            let file = |x| all.get(OsStr::new(&format!("lib{}.{x}", w[1])));
            types.iter().find_map(file).cloned()
        };
        // A dependency can export a macro whose expansion reads files unreported.
        match find(&dependency) {
            Some(p) if types == ["so"] => {
                inputs.macros.insert(p);
            }
            Some(p) => {
                if exports_unreported(digests, &p)? {
                    inputs.macros.insert(p.clone());
                }
                if u.bundles {
                    inputs.linked.insert(p.with_extension("rlib"));
                }
            }
            None => ensure!(find(&sdk).is_some(), "loaded crate not found: {}", w[1]),
        }
    }
    ensure!(count > 0 || last, "unknown crate listing");
    Ok(inputs)
}
/// The files in `dirs` by name. The first of them that has a name counts.
fn names<'a>(dirs: impl Iterator<Item = &'a Path>) -> BTreeMap<OsString, PathBuf> {
    let mut found = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for d in dirs.filter(|d| seen.insert(*d)) {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            found.entry(e.file_name()).or_insert_with(|| e.path());
        }
    }
    found
}
/// Called after the inputs were digested: anything written since just before the
/// compiler started may not be what it read.
fn unchanged(c: &Compile, inputs: &Inputs, mut old: Listing, start: Time) -> Result<()> {
    let (u, digests) = (&c.unit, &c.services.digests);
    let mut now = listing(c.given, u);
    if inputs.macros.is_empty() {
        old.retain(|p, _| inputs.files.contains(p));
        now.retain(|p, _| inputs.files.contains(p));
    }
    ensure!(old == now, "package changed during compilation");
    let mut sources = inputs.files.clone();
    sources.extend(now.into_keys());
    for p in sources.into_iter().filter(|p| p.exists()) {
        let other = other_module(&p).filter(|p| p.exists());
        for p in [Some(p), other].into_iter().flatten() {
            let same = newest(&fs::metadata(p)?) < start;
            ensure!(same, "source changed during compilation");
        }
    }
    // Cargo hard-links finished libraries, which moves their ctime, so use mtime there.
    let mut built: Vec<PathBuf> = u.externs.iter().map(|(_, p)| p.clone()).collect();
    built.extend(inputs.macros.iter().cloned());
    built.extend(assembles(c, inputs)?);
    built.extend(inputs.linked.iter().cloned());
    built.extend(linker::candidates(&c.linker_dirs, &inputs.linked));
    for (k, dir) in u.search.iter().filter(|_| !u.links || u.bundles) {
        if let Some(found) = libraries(digests, k, dir)? {
            built.push(dir.clone());
            built.extend(found.into_keys());
        }
    }
    for p in built {
        let same = modified(&fs::metadata(p)?) < start;
        ensure!(same, "dependency changed during compilation");
    }
    Ok(())
}
