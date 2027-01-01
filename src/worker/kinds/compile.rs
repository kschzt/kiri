//! Compiling a library, a proc macro, a program or a test with rustc.
use super::doctest;
use crate::{
    worker::{
        depinfo::{self, exports_unreported, unreported},
        digest::{each, key, Digests},
        executor::{Cost, Request, Run, Text},
        files::{
            at, declared, generated, identities, is_in, library_files, listing, macro_inputs,
            modified, newest, printed, unreplaced, wait_for_writers, Around, Listing, Time,
        },
        held::Held,
        kinds::archive::{pack, unpack},
        linker,
        pipeline::Action,
        places::{Bound, Places},
        processor::{self, native},
        remote::{self, Compile as There, Job},
        rustc::{parse, state_root, values, without_state_folder, Unit},
        services::Services,
        stage::Stage,
        state,
        toolchain::{described, host, is_same_compiler, known_compiler, library_dirs, part_of},
        why::Seen,
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use memchr::{memmem, memrchr};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{DLL_EXTENSION, DLL_SUFFIX},
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

pub struct Compile {
    services: &'static Services,
    /// As Cargo gave it. Keys are made from this one.
    given: Arc<Request>,
    /// The same, and it makes the linker list what it reads.
    request: Request,
    unit: Unit,
    sys: PathBuf,
    places: Places,
    /// What rustc is asked to do, whoever does it.
    asked: Blob,
    /// The same with the tools, whatever the sources contain now.
    command: Blob,
    /// The compiler, and the linker if this links.
    tools: Blob,
    /// The compiler alone.
    compiler: Blob,
    /// That of the build's earlier compiles, if nobody has looked at its files again.
    remembered: Option<Blob>,
    link: Option<Link>,
    doctest: Option<doctest::Names>,
    /// How long it took to identify the tools, in milliseconds.
    identified: u64,
    /// What the build script of the package printed. Later it may be gone.
    printed: OnceLock<String>,
    /// The files of the package and the variables that its build script named, if the lookup had
    /// to find them. Every key that it makes needs them.
    package: Mutex<Option<Around>>,
    /// Why no store gave it incremental state, if one could have.
    without: OnceLock<state::Without>,
    /// Where the state came from that it began with.
    loaded: OnceLock<Blob>,
    /// The sources that the compile read, and those of its libraries.
    read: OnceLock<Result<state::Files>>,
    /// The libraries that it names, with the contents that are in its key.
    named: Mutex<Option<BTreeMap<PathBuf, Blob>>>,
}
pub struct Link {
    /// The driver, and the linkers it can start.
    pub programs: Vec<PathBuf>,
    /// Where they look for libraries.
    pub dirs: Vec<PathBuf>,
    /// Where the linker lists what it read.
    pub list: tempfile::TempPath,
}
/// Whether another program reads this one and does what it says.
fn is_script(program: &Path) -> bool {
    let mut start = [0; 2];
    let read = fs::File::open(program).and_then(|mut f| f.read_exact(&mut start));
    read.is_ok() && start == *b"#!"
}
/// None if this command cannot be stored, or there is no store. An event tells why.
pub fn recognise(services: &'static Services, request: &Arc<Request>) -> Option<Compile> {
    // Not a compile: Cargo asks the compiler what it can do.
    let name = request.operand("--crate-name");
    let compiles = request.doctest.is_some() || name.is_some_and(|n| n != "___");
    if !compiles || services.stores.none() {
        return None;
    }
    let failed = |e: &anyhow::Error| {
        let event = json!({"phase":"library_local","reason":format!("{e:#}")});
        services.events.note(request, event);
        services.events.ran_unstored(request, Instant::now(), e);
    };
    let compile = || {
        if request.doctest.is_some() {
            let d = doctest::parse(&services.digests, request)?;
            return Compile::new(services, &Arc::new(d.request), d.unit, Some(d.names));
        }
        let after = request.wrapped() as usize;
        let unit = parse(&request.args[after..], &request.cwd)?;
        Compile::new(services, request, unit, None)
    };
    compile().inspect_err(failed).ok()
}
impl Compile {
    fn new(
        services: &'static Services,
        given: &Arc<Request>,
        unit: Unit,
        doctest: Option<doctest::Names>,
    ) -> Result<Self> {
        let (began, digests) = (Instant::now(), &services.digests);
        let ((sys, mut tools), remembered) = known_compiler(digests, given, &given.program)?;
        let remembered = remembered.then(|| tools.clone());
        let places = Places::new(given, &unit.out, &sys);
        if given.wrapped() {
            ensure!(part_of(&sys, given)?, "a workspace wrapper");
            for a in given
                .args
                .iter()
                .chain(given.env.get(OsStr::new("CLIPPY_ARGS")))
            {
                package_lints(a.as_bytes())?;
            }
            tools = key(&(tools, clippy(digests, given, &places)?))?;
        }
        if let Some(t) = &unit.target {
            // The key has the name, and the libraries of every installed target.
            tools = key(&(tools, described(digests, given, &sys, t)?))?;
            // A linker for another system can work differently.
            let alike = !unit.links || *t == host(digests, given, &tools)?;
            ensure!(alike, "argument --target {t}");
        }
        let compiler = tools.clone();
        let (mut request, mut link) = (Request::clone(given), None);
        request.watch = state_root(&given.args, &given.cwd);
        if unit.links {
            let found = linker::programs(digests, given, &sys)?;
            let list = tempfile::NamedTempFile::new_in(services.space.dir())?.into_temp_path();
            let report = linker::report(digests, given, &found.key, &list)?;
            request.args.push(report);
            tools = key(&(tools, found.key))?;
            link = Some(Link {
                programs: found.files,
                dirs: found.libraries.iter().map(|d| given.cwd.join(d)).collect(),
                list,
            });
        }
        if let (Some(root), 2..) = (&request.watch, unit.slots.len()) {
            // Without it only state is not stored.
            let _ = Own::write(root, &unit);
        }
        let asked = asked(given, &unit, &places)?;
        let mut command = key(&(&asked, &tools))?;
        if unit.incremental.is_some() && unit.dwo().is_some() {
            // Up to December 2026 such a result could lack a .dwo file that the program names,
            // so a debugger found nothing about that code. Those are not used any more.
            command = key(&("kiri/compile/dwo/1", &command))?;
        }
        Ok(Self {
            command: match &doctest {
                Some(d) => key(&(command, &d.key))?,
                None => command,
            },
            asked,
            places,
            services,
            given: given.clone(),
            request,
            unit,
            sys,
            tools,
            compiler,
            remembered,
            link,
            doctest,
            identified: began.elapsed().as_millis() as u64,
            printed: OnceLock::new(),
            package: Mutex::new(None),
            without: OnceLock::new(),
            loaded: OnceLock::new(),
            read: OnceLock::new(),
            named: Mutex::default(),
        })
    }
}
impl Compile {
    fn printed(&self) -> &str {
        let read = || printed(&self.given).unwrap_or_default();
        self.printed.get_or_init(read)
    }
    /// Remember for workers what a crate loads that uses the library of this command, which is in
    /// each of these `files`: what the command names, and what comes with that. It can be more than
    /// rustc says, for what the crate names and never uses. If anything is unknown, nothing is noted
    /// and rustc is asked.
    fn note_loads(&self, files: &[(String, Blob)]) {
        let (u, digests) = (&self.unit, &self.services.digests);
        if !remote::is_on(&self.request) || u.search.iter().any(has_crates) {
            return;
        }
        let known = |b: &Blob| digests.recall::<Loads>(&(LOADS, b));
        let new = files.iter().filter(|(n, _)| is_library(n)).map(|(_, b)| b);
        let new: Vec<_> = new.filter(|b| known(b).is_none()).collect();
        let named = self.named.lock().unwrap();
        let (Some(named), false) = (&*named, new.is_empty()) else {
            return;
        };
        let mut all = BTreeSet::new();
        // What a macro was made from does not reach the crates that use it.
        for (p, contents) in named.iter().filter(|_| !u.macros) {
            let name = p.file_stem().and_then(OsStr::to_str);
            let (Some(name), Some(Some(more))) = (name, known(contents)) else {
                return;
            };
            all.insert(name.to_owned());
            all.extend(more);
        }
        let all = Some(all);
        new.iter().for_each(|b| digests.remember(&(LOADS, b), &all));
    }
    /// Where rustc writes the metadata of a library.
    fn metadata(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let u = &self.unit;
        let slots = u.slots.iter().filter(|n| n.ends_with(".rmeta"));
        slots.map(|n| u.out.join(n))
    }
    fn package(&self) -> Listing {
        listing(&self.given, &self.unit, self.printed())
    }
    /// What a worker needs for it.
    fn elsewhere(&self) -> Result<There<'_>> {
        // It makes this compile quicker, and a worker would start from nothing. This comes
        // first: the rest takes time that is lost if the compile runs here.
        ensure!(
            !self.unit.has_state(),
            "rustc has state from an earlier compile here"
        );
        // A shell takes all variables at once, so nobody can tell whether the script reads one
        // that the worker did not get.
        let driver = self.link.as_ref().and_then(|l| l.programs.first());
        ensure!(
            !driver.is_some_and(|p| is_script(p)),
            "the linker is a script, which may read any variable"
        );
        let args = self.request.args.iter().filter_map(|a| a.to_str());
        ensure!(!native(args), "asks for this machine's processor");
        let crates = crates(self)?;
        let covered = match crates.iter().any(|p| shared(p)) {
            true => macro_inputs(&self.given, &self.unit, self.printed())?.0,
            false => Default::default(),
        };
        Ok(There {
            request: &self.request,
            unit: &self.unit,
            sys: &self.sys,
            tools: &self.tools,
            crates,
            covered,
            made: declared(self.printed(), "rustc-env").collect(),
            state: self.request.watch.as_ref().and_then(|_| {
                let command = self.state().ok()?;
                let plan = state::Plan::new(self.services, &command)?;
                // Of two builds of one version, rustc takes the other's state.
                self.same_compiler().ok().map(|()| plan)
            }),
            link: self.link.as_ref(),
            split: !self.read_by_compiles(),
        })
    }
    /// Which of these files with debug info the finished outputs name. Only asked with
    /// incremental state: elsewhere the times tell. A kept target can have thousands.
    fn named(&self, files: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let mut named = BTreeSet::new();
        if files.is_empty() || self.unit.incremental.is_none() {
            return Ok(named);
        }
        let apart = self.unit.debug.apart;
        let end = [apart.as_bytes(), b"\0"].concat();
        for n in &self.unit.slots {
            if n.ends_with(".d") || n.ends_with(".rmeta") {
                continue;
            }
            let p = self.unit.out.join(n);
            let output = at(&p, fs::read(&p))?;
            for i in memmem::find_iter(&output, &end) {
                let path = &output[..i + apart.len()];
                let path = &path[memrchr(0, path).map_or(0, |z| z + 1)..];
                named.extend(at_end(path, self.unit.stem(), files).cloned());
            }
        }
        Ok(named)
    }
    /// An error if the compiler is another one than the build's earlier compiles found.
    fn same_compiler(&self) -> Result<()> {
        let Some(id) = &self.remembered else {
            return Ok(());
        };
        let (given, digests) = (&self.given, &self.services.digests);
        let same = is_same_compiler(digests, given, &given.program, id)?;
        ensure!(same, "the compiler changed");
        Ok(())
    }
    /// What the state of this command is stored under. It belongs to its folders. rustc is done
    /// with it before it links, so what is in the linker does not count.
    fn state(&self) -> Result<Blob> {
        let command = key(&("kiri/state/4", &self.asked, &self.compiler))?;
        self.places.bind(&command, &self.places.all())
    }
}
/// Code that rustc reuses names the .dwo file of the compile that made it. rustc copies what is
/// in the state to a new name, and counts on the old file being there still. In an empty
/// target it is not, so put it there too, and it becomes a part of the result. Apple's linkers
/// name the new files, and rustc packs from those.
/// Their names begin with `stem`, see `Unit::dwo`, and `out` is where rustc writes.
pub fn place_debug_files(session: &Path, out: &Path, stem: &str) -> Result<()> {
    for e in at(session, fs::read_dir(session))? {
        let object = e?.path();
        if object.extension() != Some(OsStr::new("o")) {
            continue;
        }
        let saved = object.with_extension("dwo");
        for name in debug_names(&at(&object, fs::read(&object))?, stem) {
            let to = out.join(name);
            if !to.exists() {
                ensure!(saved.is_file(), "the state lacks a .dwo file");
                fs::hard_link(&saved, &to).or_else(|_| fs::copy(&saved, &to).map(drop))?;
            }
        }
    }
    Ok(())
}
/// The .dwo files beginning with `stem` that an object file names.
fn debug_names(object: &[u8], stem: &str) -> BTreeSet<String> {
    let names = memmem::find_iter(object, b".dwo\0").filter_map(|i| {
        let path = &object[..i + ".dwo".len()];
        let from = path.iter().rposition(|b| matches!(b, 0 | b'/'));
        let name = std::str::from_utf8(&path[from.map_or(0, |z| z + 1)..]).ok()?;
        name.starts_with(stem).then(|| name.to_owned())
    });
    names.collect()
}
/// The one of `files` that `path` ends with. All their names begin with `stem`, which can
/// be as short as `a.` and occur again in the rest of a name.
fn at_end<'a>(path: &[u8], stem: &str, files: &'a BTreeSet<String>) -> Option<&'a String> {
    memmem::find_iter(path, stem.as_bytes())
        .find_map(|s| files.get(std::str::from_utf8(&path[s..]).ok()?))
}
impl Action for Compile {
    type Reads = Inputs;
    const LIST: &'static str = "inputs.json";
    type Before = Listing;
    type After = Libraries;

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
        self.unit.slots.iter().any(|n| is_library(n))
    }
    /// Cargo links programs to where the user looks for them, but not those of tests.
    fn left_alone(&self) -> bool {
        self.unit.test && !self.read_by_compiles()
    }
    fn event(&self, what: &str) -> Value {
        json!({"phase":format!("library_{what}"),"crate":self.unit.name,"identify_ms":self.identified})
    }
    fn places(&self) -> &Places {
        &self.places
    }
    fn text(&self) -> &[String] {
        &self.unit.slots[..1]
    }
    /// rustc hashes the directory it runs in, and `file!()` begins like the source.
    fn belongs(&self) -> Bound {
        if !self.unit.shows_folders {
            return self.places.all();
        }
        let mut bound = Bound::new();
        for path in [&self.unit.cwd, &self.unit.given] {
            self.places.told(path, &mut bound);
        }
        bound
    }
    /// A constant can depend on a variable, and a condition on a `--cfg` value, without a
    /// trace. A macro is a program like a build script: it was told its folders, and does
    /// not say what it does with them.
    fn used(&self, reads: &Inputs, bound: &mut Bound) -> Result<()> {
        if !reads.macros.is_empty() {
            *bound = self.places.all();
            return Ok(());
        }
        let vars = reads.env.iter().filter_map(|k| self.given.var(k));
        for value in vars.chain(values(&self.given.args, "--cfg")) {
            self.places.search(value.as_bytes(), bound);
        }
        Ok(())
    }
    fn selector(&self) -> Result<Blob> {
        if self.doctest.is_some() {
            return key(&(SELECTOR, &self.command));
        }
        // Branches differ in which files they have; each gets its own input list.
        let source = self.services.digests.of(&self.unit.source)?;
        key(&(SELECTOR, &self.command, source))
    }
    fn group(&self) -> Result<Blob> {
        match &self.doctest {
            Some(d) => key(&(SELECTOR, &self.asked, &self.tools, &d.group)),
            None => key(&(SELECTOR, &self.command)),
        }
    }
    fn command(&self) -> Result<Blob> {
        Ok(self.command.clone())
    }
    fn key(
        &self,
        selector: &Blob,
        reads: &Inputs,
        after: Option<&Libraries>,
    ) -> Result<(Blob, Seen)> {
        // Before `read` is known: without that, `keep` stores no state either.
        self.same_compiler()?;
        match after {
            Some(after) => {
                if self.request.watch.is_some() {
                    let files = sources(self, reads).and_then(|files| {
                        let read = each(&files, |p| self.services.digests.of(p))?;
                        Ok(read.into_iter().map(|(p, b)| (p.clone(), b)).collect())
                    });
                    let _ = self.read.set(files);
                }
                product(self, selector, reads, after)
            }
            None => product(self, selector, reads, &Libraries::now(self, &reads.linked)?),
        }
    }
    /// The metadata is much smaller than the library, and there before it.
    fn new_inputs(&self) -> Result<BTreeSet<Blob>> {
        let made = &self.services.made;
        let externs = self.unit.externs.iter();
        let externs = externs.map(|(_, p)| p.with_extension("rmeta"));
        let new: Vec<_> = externs.filter(|p| made.has(p)).collect();
        let new = each(&new, |p| Ok(made.digest(p)))?;
        Ok(new.into_values().flatten().collect())
    }
    fn unknown(&self) {
        self.metadata().for_each(|p| self.services.made.remove(&p));
    }
    fn only_failed_there(&self) {
        // Something may have been missing.
        let digests = &self.services.digests;
        let named = self.unit.externs.iter().map(|(_, p)| digests.of(p));
        for contents in named.flatten() {
            digests.remember(&(LOADS, contents), &Loads::None);
        }
    }
    fn job(&self) -> Option<Result<Job<'_>>> {
        self.doctest
            .is_none()
            .then(|| self.elsewhere().map(Job::Compile))
    }
    fn before(&self) -> Result<Listing> {
        self.metadata().for_each(|p| self.services.made.add(p));
        let known = self.package.lock().unwrap().take();
        Ok(known.map_or_else(
            || self.package(),
            |(files, _)| identities(files.iter().cloned()),
        ))
    }
    /// rustc rewrites dep-info in place, so that one is copied.
    fn collect(&self, start: Time, run: &Run, stage: &mut Stage) -> Result<(Listing, Libraries)> {
        if let (Some(why), Some(cost)) = (self.without.get(), &run.cost) {
            state::went_without(self.services, &self.given, why, cost);
        }
        for (i, n) in self.unit.slots.iter().enumerate() {
            let from = self.unit.out.join(n);
            if i == 0 {
                fs::copy(from, stage.join(n))?;
            } else {
                stage.hold(n, &from)?;
            }
        }
        let mut apart = BTreeSet::new();
        if self.unit.split {
            for e in at(&self.unit.out, fs::read_dir(&self.unit.out))? {
                let name = e?.file_name().into_string().ok();
                apart.extend(name.filter(|n| self.unit.debug_file(n)));
            }
        }
        // Many can be from earlier compiles, and their times do not tell: with incremental
        // state rustc links them again. Code that it reuses still names its old file.
        let named = self.named(&apart)?;
        for name in &apart {
            let from = self.unit.out.join(name);
            let wanted = match name.ends_with(self.unit.debug.apart) && !named.is_empty() {
                true => named.contains(name),
                false => last_change(&from)? >= start,
            };
            if wanted && from.is_dir() {
                pack(&from, &stage.join(name), |size| stage.take(size))?;
            } else if wanted {
                stage.hold(name, &from)?;
            }
        }
        let u = &self.unit;
        let read = depinfo::parse(&fs::read(stage.join(&u.slots[0]))?)?.files;
        let mut read: Vec<_> = read.into_iter().map(|p| u.cwd.join(p)).collect();
        read.push(u.cwd.clone());
        let mut linked = (BTreeSet::new(), BTreeSet::new());
        if let Some(link) = &self.link {
            linked = linker::consumed(u, &self.sys, &fs::read(&link.list)?)?;
            fs::write(stage.join(LINKED), serde_json::to_vec(&linked)?)?;
        }
        let mut libraries = Libraries::now(self, &linked.0)?;
        libraries.dirs = identities(u.library_dirs().map(Path::to_owned));
        let mut all = linked.0;
        all.extend(u.externs.iter().map(|(_, p)| p.clone()));
        all.extend(libraries.files().chain(&libraries.candidates).cloned());
        libraries.hold(all)?;
        read.extend(linked.1);
        Ok((identities(read), libraries))
    }
    fn reads(&self, _: &Run, stage: &Stage, libraries: &Libraries) -> Result<Inputs> {
        let mut inputs = observed(self, stage, libraries)?;
        // rustc does not notice such a file change, and would reuse what it made before.
        let reused = self.unit.incremental.is_some() && inputs.assemble();
        ensure!(!reused, "an incremental compile with assembler includes");
        if self.unit.links {
            let list = fs::read(stage.join(LINKED))?;
            let (read, absent) = serde_json::from_slice::<(BTreeSet<_>, _)>(&list)?;
            inputs.linked.extend(read);
            inputs.absent = absent;
        }
        Ok(inputs)
    }
    fn unchanged(
        &self,
        before: Listing,
        start: Time,
        reads: &Inputs,
        libraries: &Libraries,
    ) -> Result<()> {
        unchanged(self, reads, libraries, before, start)
    }
    /// rustc goes on from the contents that it read, and compares them with the present ones.
    /// Only what the assembler includes it does not compare, and whether there is any shows in
    /// the sources and libraries. So these must be the ones that it read. In `OUT_DIR` a macro
    /// writes before rustc reads.
    fn keeps_alone(&self, start: Time, reads: &Inputs, libraries: &Libraries) -> bool {
        let out = self.given.var("OUT_DIR").map(PathBuf::from);
        let out: Vec<_> = out
            .into_iter()
            .flat_map(|d| [d.canonicalize().ok(), Some(d)])
            .flatten()
            .collect();
        let same = |p: &PathBuf| {
            out.iter().any(|d| is_in(p, d)) || fs::metadata(p).is_ok_and(|m| newest(&m) < start)
        };
        self.request.watch.is_some()
            && reads.files.iter().all(same)
            && dependencies(self, reads, libraries, start).is_ok()
    }
    fn teach(&self, reads: &Inputs, stage: &Stage) -> Result<()> {
        let new = self.unit.slots[1..].iter();
        let new = new.map(|n| Ok((n.clone(), stage.describe(n)?.0)));
        let new: Vec<_> = new.collect::<Result<_>>()?;
        new.iter().for_each(|(n, b)| note(self, reads, n, b));
        self.note_loads(&new);
        Ok(())
    }
    fn prepare(&self) -> Option<PathBuf> {
        let root = self.request.watch.as_ref()?;
        let command = self.state().ok()?;
        let (folder, slot) = state::load(
            self.services,
            &self.given,
            &command,
            root,
            &self.without,
            || self.same_compiler().is_ok(),
            |session| match self.unit.dwo() {
                Some(stem) => place_debug_files(session, &self.unit.out, stem),
                None => Ok(()),
            },
        )?;
        let _ = self.loaded.set(slot);
        Some(folder)
    }
    fn keep(&self, cost: &Cost, replace: bool) {
        let state = (&self.request.watch, self.state(), self.read.get());
        if let (Some(_), Ok(command), Some(read)) = state {
            let crashed = self.loaded.get().filter(|_| replace);
            state::store(self.services, &self.given, &command, read, cost, crashed);
        }
    }
    fn keep_there(&self, left: &state::Left) {
        if let (Ok(command), Some(read)) = (self.state(), self.read.get()) {
            state::store_there(self.services, &self.given, &command, read, left);
        }
    }
    fn renew(&self) {
        if let (Some(_), Ok(command)) = (&self.request.watch, self.state()) {
            state::used(self.services, command);
        }
    }
    fn install(&self, stage: &Path, reads: &Inputs, files: &[(String, Blob)]) -> Result<()> {
        let (slots, apart) = files.split_at(self.unit.slots.len());
        for (n, _) in apart {
            let (from, to) = (stage.join(n), self.unit.out.join(n));
            if to.extension() == Some(OsStr::new("dSYM")) {
                let _ = fs::remove_dir_all(&to);
                fs::create_dir(&to)?;
                unpack(&from, &to)?;
            } else {
                fs::rename(from, to)?;
            }
        }
        self.note_loads(slots);
        for (n, b) in slots {
            note(self, reads, n, b);
            wait_for_writers(&stage.join(n));
            fs::rename(stage.join(n), self.unit.out.join(n))?;
        }
        Ok(())
    }
}
const LINKED: &str = "linked";
/// By the contents of a library, the names of those that it can load.
const LOADS: &str = "loads/1";
/// None if only rustc is to be believed.
type Loads = Option<BTreeSet<String>>;

/// Whether this search directory can hold crates that no argument names.
fn has_crates((kind, _): &(String, PathBuf)) -> bool {
    kind != "native" && kind != "framework"
}
fn is_library(name: &str) -> bool {
    let ends = [".rlib", ".rmeta", DLL_SUFFIX];
    ends.iter().any(|e| name.ends_with(e))
}

/// Of a file, or of anything in a directory.
fn last_change(p: &Path) -> Result<Time> {
    let mut last = newest(&at(p, fs::metadata(p))?);
    if p.is_dir() {
        for e in at(p, fs::read_dir(p))? {
            last = last.max(last_change(&e?.path())?);
        }
    }
    Ok(last)
}

const SELECTOR: &str = "kiri/compile/selector/2";
fn asked(given: &Request, unit: &Unit, places: &Places) -> Result<Blob> {
    // Source-level env!() reads are listed in the depfile and bound by value; product()
    // adds those a proc macro commonly reads.
    let vars = given.variables(read_by_rustc);
    // Those of a doctest name the folder that is for it alone; see doctest::Names.
    let args = if unit.alone { &[][..] } else { &given.args };
    // The width of the terminal only changes how messages are wrapped.
    let args = without_state_folder(args);
    let asked = |a: &&OsString| !a.as_bytes().starts_with(b"--diagnostic-width=");
    let args: Vec<_> = args.iter().filter(asked).map(Text::from).collect();
    let key = places.key(&(args, &unit.cwd, vars))?;
    processor::bind(key, given.args.iter().filter_map(|a| a.to_str()))
}
/// Variables that rustc itself reads.
pub fn read_by_rustc(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name.starts_with(b"RUSTC_") && !name.ends_with(b"WRAPPER")
        || name.ends_with(b"_DEPLOYMENT_TARGET")
}
/// What Clippy reads without reporting it.
fn clippy(digests: &Digests, request: &Request, places: &Places) -> Result<Blob> {
    // Whether the package is one that the build names. Only with this option Clippy asks,
    // and then it leaves out the others.
    let args = request.env.get(OsStr::new("CLIPPY_ARGS"));
    let asks = args.is_some_and(|a| memmem::find(a.as_bytes(), b"--no-deps").is_some());
    let own = |k: &str| {
        k.starts_with("CLIPPY_") || package_variable(k) || asks && k == "CARGO_PRIMARY_PACKAGE"
    };
    let vars = request.variables(|k| k.to_str().is_some_and(own));
    // The first configuration file counts, so a new one matters too. A message about one
    // names it.
    let files = clippy_files(request)?
        .into_iter()
        .filter(|p| p.exists())
        .map(|p| Ok((digests.of(&p)?, p)))
        .collect::<Result<Vec<_>>>()?;
    places.key(&(files, vars))
}
/// Where Clippy looks for its configuration: it goes up from the real folder.
pub fn clippy_files(request: &Request) -> Result<Vec<PathBuf>> {
    let start = request
        .var("CLIPPY_CONF_DIR")
        .or_else(|| request.var("CARGO_MANIFEST_DIR"));
    let start = fs::canonicalize(request.cwd.join(start.unwrap_or_default()))?;
    let files = start
        .ancestors()
        .flat_map(|d| [d.join(".clippy.toml"), d.join("clippy.toml")]);
    Ok(files.collect())
}
/// Clippy's lint group `cargo` reads the manifests of all packages.
fn package_lints(b: &[u8]) -> Result<()> {
    let b = String::from_utf8_lossy(b);
    let names = [
        "clippy::cargo",
        "clippy::multiple_crate_versions",
        "clippy::negative_feature_names",
        "clippy::redundant_feature_names",
        "clippy::wildcard_dependencies",
    ];
    let named = names.iter().any(|n| b.contains(n));
    ensure!(!named, "a Clippy lint reads other manifests");
    Ok(())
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
    /// Where the linker looked for a library and found none, if its list says so.
    absent: BTreeSet<PathBuf>,
}
/// `mod x;` is an error when both x.rs and x/mod.rs exist.
fn other_module(p: &Path) -> Option<PathBuf> {
    if p.file_name() == Some(OsStr::new("mod.rs")) {
        p.parent().map(|d| d.with_extension("rs"))
    } else {
        Some(p.with_extension("").join("mod.rs"))
    }
}
pub fn package_variable(k: &str) -> bool {
    k.starts_with("CARGO_PKG_")
        || k.starts_with("CARGO_MANIFEST_")
        || matches!(k, "CARGO_CRATE_NAME" | "OUT_DIR")
}
impl Inputs {
    /// Whether anything but a proc macro can read files: it mentions assembler includes.
    fn assemble(&self) -> bool {
        let shared = |p: &PathBuf| p.extension() == Some(OsStr::new(DLL_EXTENSION));
        !self.macros.iter().all(shared)
    }
    /// Files the linker would take now instead of what it took.
    fn appeared(&self) -> impl Iterator<Item = &PathBuf> {
        self.absent.iter().filter(|p| p.is_file())
    }
}
/// Files of `OUT_DIR`, if anything mentions assembler includes. There can be thousands, so
/// these are not held: if they are deleted before the key is made, the result is not stored.
fn assembles(c: &Compile, inputs: &Inputs) -> Result<BTreeSet<PathBuf>> {
    if !inputs.assemble() {
        return Ok(BTreeSet::new());
    }
    generated(&c.given)
}
/// Libraries, and what is where they were looked for. Those of a compile that ended are held:
/// a test can delete them, or the next build replace them, before they are read.
pub struct Libraries {
    held: BTreeMap<PathBuf, Arc<Held>>,
    /// Where the crates are.
    dirs: Listing,
    /// What rustc finds in each search directory, if it is there.
    found: Vec<Option<(fs::Metadata, Vec<PathBuf>)>>,
    /// What the linker finds there.
    names: Vec<BTreeSet<OsString>>,
    candidates: BTreeSet<PathBuf>,
}
impl Libraries {
    /// As they are now. `linked`: what the linker read.
    fn now(c: &Compile, linked: &BTreeSet<PathBuf>) -> Result<Self> {
        let u = &c.unit;
        let mut new = Self {
            held: BTreeMap::new(),
            dirs: Listing::new(),
            found: vec![],
            names: vec![],
            candidates: BTreeSet::new(),
        };
        for (kind, dir) in &u.search {
            if !u.links || u.bundles {
                let files = library_files(kind, dir)?;
                let files = files.map(|f| anyhow::Ok((at(dir, fs::metadata(dir))?, f)));
                new.found.push(files.transpose()?);
            }
            if u.links || u.bundles {
                new.names.push(linker::names(dir, linked));
            }
        }
        if u.links || u.bundles {
            new.candidates = linker::candidates(c.link.as_ref().map_or(&[], |l| &l.dirs), linked);
        }
        Ok(new)
    }
    fn hold(&mut self, files: impl IntoIterator<Item = PathBuf>) -> Result<()> {
        for p in files {
            let held = Held::new(&p)?;
            self.held.insert(p, held);
        }
        Ok(())
    }
    fn get(&self, p: &Path) -> Result<Arc<Held>> {
        self.held.get(p).cloned().map_or_else(|| Held::new(p), Ok)
    }
    fn digest(&self, digests: &Digests, p: &Path) -> Result<Blob> {
        match self.held.get(p) {
            Some(held) => held.digest(digests),
            None => digests.of(p),
        }
    }
    fn metadata(&self, p: &Path) -> Result<fs::Metadata> {
        match self.held.get(p) {
            Some(held) => Ok(held.finished.clone()),
            None => at(p, fs::metadata(p)),
        }
    }
    /// The files that rustc finds in the search directories.
    fn files(&self) -> impl Iterator<Item = &PathBuf> {
        self.found.iter().flatten().flat_map(|(_, files)| files)
    }
}
fn product(
    c: &Compile,
    selector: &Blob,
    inputs: &Inputs,
    libraries: &Libraries,
) -> Result<(Blob, Seen)> {
    let (u, digests) = (&c.unit, &c.services.digests);
    let own = c.doctest.is_some() || inputs.files.contains(&u.source);
    ensure!(own, "wrong input list");
    let externs = u.externs.iter().map(|(_, p)| p);
    let all = inputs.files.iter().chain(externs).chain(&inputs.linked);
    let known = each(all, |p| libraries.digest(digests, p))?;
    let named = u.externs.iter().map(|(_, p)| (p.clone(), known[p].clone()));
    *c.named.lock().unwrap() = Some(named.collect());
    let files: BTreeMap<_, _> = inputs
        .files
        .iter()
        .map(|p| {
            let other = other_module(p).is_some_and(|p| p.exists());
            (p, (&known[p], other))
        })
        .collect();
    let mut names = inputs.env.clone();
    let (mut around, mut extra) = (inputs.macros.clone(), BTreeMap::new());
    if !inputs.macros.is_empty() {
        let (read, vars) = {
            let mut package = c.package.lock().unwrap();
            if package.is_none() {
                *package = Some(macro_inputs(&c.given, u, c.printed())?);
            }
            package.clone().unwrap()
        };
        let made = assembles(c, inputs)?;
        around.extend(read.iter().cloned().chain(made));
        let look = |p: &PathBuf| {
            if libraries.held.contains_key(p) {
                return Ok((Some(libraries.digest(digests, p)?), None));
            }
            let now = fs::metadata(p).ok();
            let file = now.as_ref().filter(|m| m.is_file());
            let b = file.map(|m| digests.known(p, m).map_or_else(|| digests.of(p), Ok));
            let dir = now.filter(|m| m.is_dir()).map(|_| p.canonicalize());
            Ok((b.transpose()?, dir.transpose()?))
        };
        extra = each(&around, look)?;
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
    let var = |k| (k, c.given.var(k).map(Text::from));
    let vars: Vec<_> = names.iter().map(var).collect();
    // An extern's metadata carries the hashes of everything below it.
    let externs: Vec<_> = u.externs.iter().map(|(n, p)| (n, p, &known[p])).collect();
    let mut seen = Seen::default();
    for (p, (contents, other)) in &files {
        seen.source(&c.given, p, contents);
        if let Some(p) = other_module(p).filter(|_| *other) {
            seen.file(&c.given, &p, &());
        }
    }
    for (p, now) in &extra {
        match now {
            (Some(contents), _) => seen.source(&c.given, p, contents),
            (None, Some(real)) => seen.file(&c.given, p, real),
            (None, None) => {}
        }
    }
    vars.iter().for_each(|(k, v)| seen.variable(k, v));
    externs.iter().for_each(|(n, _, b)| seen.library(n, b));
    let own = |p: &&PathBuf| u.externs.iter().all(|(_, e)| e != *p);
    let below = inputs.linked.iter().filter(own);
    below.for_each(|p| seen.linked(&c.given, p, &known[p]));
    let search = |seen: &mut Seen| -> Result<Vec<_>> {
        let mut all = vec![];
        for ((k, d), found) in u.search.iter().zip(&libraries.found) {
            let files = match found {
                Some((_, files)) => Some(each(files, |p| libraries.digest(digests, p))?),
                None => None,
            };
            for (p, b) in files.iter().flatten().filter(|(p, _)| own(p)) {
                seen.linked(&c.given, p, b);
            }
            all.push((k, d, files));
        }
        Ok(all)
    };
    if u.links || u.bundles {
        let linked: BTreeMap<_, _> = inputs.linked.iter().map(|p| (p, &known[p])).collect();
        let names = u.search.iter().zip(&libraries.names);
        let names = names.map(|((k, d), names)| {
            let names: Vec<_> = names.iter().map(Text::from).collect();
            (k, d, names)
        });
        let names: Vec<_> = names.collect();
        let candidates: BTreeMap<_, _> = libraries.candidates.iter().map(|p| (p, ())).collect();
        let kind = "kiri/link/1";
        let appeared: Vec<_> = inputs.appeared().collect();
        let linked = (linked, candidates, names, appeared);
        let link = c
            .places
            .key(&(kind, selector, files, extra, vars, externs, linked))?;
        let key = match u.bundles {
            true => {
                let found = search(&mut seen)?;
                c.places.key(&("kiri/static-library/1", link, found))?
            }
            false => link,
        };
        return Ok((key, seen));
    }
    let found = search(&mut seen)?;
    let key = c.places.key(&(
        "kiri/compile/1",
        selector,
        files,
        extra,
        vars,
        externs,
        found,
    ))?;
    Ok((key, seen))
}
/// The inputs of the compile that just finished, or an error if they may be incomplete.
fn observed(c: &Compile, stage: &Stage, libraries: &Libraries) -> Result<Inputs> {
    let (u, digests) = (&c.unit, &c.services.digests);
    let d = depinfo::parse(&fs::read(stage.join(&u.slots[0]))?)?;
    ensure!(
        d.outputs.iter().cloned().collect::<BTreeSet<_>>()
            == u.slots.iter().map(|n| u.out.join(n)).collect(),
        "unexpected compiler outputs"
    );
    let mut inputs = Inputs {
        files: (d.files.into_iter().map(|p| u.cwd.join(p)))
            // The key of a doctest has these.
            .filter(|p| !u.alone || !p.starts_with(&u.out))
            .collect(),
        env: d.env.into_keys().collect(),
        macros: BTreeSet::new(),
        linked: BTreeSet::new(),
        absent: BTreeSet::new(),
    };
    let mut unread: Vec<_> = inputs.files.iter().cloned().collect();
    while let Some(p) = unread.pop() {
        let source = at(&p, fs::read(&p))?;
        if c.given.wrapped() {
            package_lints(&source)?;
        }
        let Some(named) = unreported(&source)? else {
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
    for (_, p) in &u.externs {
        // The metadata may be in a file of its own, and only there.
        let alone = p.with_extension("rmeta");
        let apart = *p != alone && u.externs.iter().any(|(_, p)| *p == alone);
        if u.bundles && !shared(p) {
            inputs.linked.insert(p.clone());
            let below = if apart {
                vec![]
            } else {
                loaded(c, p, libraries)?
            };
            let rlibs = below.into_iter().filter(|p| !shared(p));
            inputs
                .linked
                .extend(rlibs.map(|p| p.with_extension("rlib")));
        }
        if !apart {
            inputs.macros.extend(comes_with(c, p, libraries)?);
        }
    }
    // A checked program or test leaves empty metadata.
    let none = stage.size(&u.slots[1]) == 0;
    if !u.links && !u.bundles && !none && u.search.iter().any(has_crates) {
        // rustc goes by the name of the file.
        let metadata = stage.named(&u.slots[1])?;
        for p in loaded(c, &metadata, libraries)? {
            if shared(&p) || exports_unreported(digests, &*libraries.get(&p)?)? {
                inputs.macros.insert(p);
            }
        }
    }
    Ok(inputs)
}
fn shared(p: &Path) -> bool {
    p.extension() == Some(OsStr::new(DLL_EXTENSION))
}
/// Change it together with the rule for what comes with a library.
const BELOW: &str = "below/2";
/// Remember what is below the library `name` that this unit made or restored, for the
/// units that use it. Without a note they ask rustc.
fn note(c: &Compile, inputs: &Inputs, name: &str, contents: &Blob) {
    let u = &c.unit;
    let p = u.out.join(name);
    let below: Vec<_> = match shared(&p) {
        // What a macro was made from does not reach the crates that use it.
        true if u.macros => vec![&p],
        false if !u.links && !u.bundles => inputs.macros.difference(&inputs.files).collect(),
        _ => return,
    };
    c.services.digests.remember(&(BELOW, &p, contents), &below);
}
/// What leads to the sources of a library that Cargo compiles incrementally, so one of the
/// user's own. Noted before its compile: a crate that uses it can be done first, since Cargo
/// only waits for the metadata. When that is there, so is the dep-info.
/// It is in the folder with the incremental state, so it comes along when a target is copied to
/// a machine where Cargo finds the library fresh and never asks for it.
#[derive(Serialize, Deserialize)]
struct Own {
    /// Another one is meant if the target has moved.
    library: PathBuf,
    dep_info: PathBuf,
    cwd: PathBuf,
    externs: Vec<PathBuf>,
}
impl Own {
    /// The note for `library`, whose path is without extension.
    fn at(root: &Path, library: &Path) -> Result<PathBuf> {
        let name = library.file_name().context("a library without a name")?;
        Ok(root.join(name).with_added_extension("json"))
    }
    fn write(root: &Path, u: &Unit) -> Result<()> {
        let library = u.out.join(&u.slots[1]).with_extension("");
        let to = Self::at(root, &library)?;
        let own = Self {
            library,
            dep_info: u.out.join(&u.slots[0]),
            cwd: u.cwd.clone(),
            externs: u.externs.iter().map(|(_, p)| p.clone()).collect(),
        };
        let own = serde_json::to_vec(&own)?;
        if fs::read(&to).is_ok_and(|old| old == own) {
            return Ok(());
        }
        fs::create_dir_all(root)?;
        let mut f = tempfile::NamedTempFile::new_in(root)?;
        f.write_all(&own)?;
        f.persist(to)?;
        Ok(())
    }
    fn read(root: &Path, library: &Path) -> Option<Self> {
        let note = fs::read(Self::at(root, library).ok()?).ok()?;
        let own: Self = serde_json::from_slice(&note).ok()?;
        (own.library == library).then_some(own)
    }
}
/// The sources of the crate and of the user's own libraries below it. A new type in one of them
/// makes rustc check as much again as one in the crate itself. An error if one was compiled
/// incrementally and has no note, as after plain Cargo: with a part of the list, state would
/// look nearer than it is.
fn sources(c: &Compile, inputs: &Inputs) -> Result<BTreeSet<PathBuf>> {
    let (mut files, mut seen) = (inputs.files.clone(), BTreeSet::new());
    let mut todo: Vec<_> = c.unit.externs.iter().map(|(_, p)| p.clone()).collect();
    let root = c.request.watch.as_ref().context("no incremental state")?;
    let states: Vec<_> = at(root, fs::read_dir(root))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    while let Some(p) = todo.pop() {
        let library = p.with_extension("");
        if !seen.insert(library.clone()) {
            continue;
        }
        let Some(own) = Own::read(root, &library) else {
            // `libNAME-HASH`, and its state is in `NAME-HASH`.
            let name = library.file_name().and_then(|n| n.to_str());
            let name = name.and_then(|n| Some(n.strip_prefix("lib")?.rsplit_once('-')?.0));
            let state = |s: &String| s.rsplit_once('-').map(|(n, _)| n) == name;
            let unknown = name.is_some() && states.iter().any(state);
            ensure!(!unknown, "the sources of {} are not known", p.display());
            continue;
        };
        let list = at(&own.dep_info, fs::read(&own.dep_info))?;
        let list = depinfo::parse(&list)?.files.into_iter();
        files.extend(list.map(|p| own.cwd.join(p)));
        todo.extend(own.externs);
    }
    Ok(files)
}
/// What can read files unreported in any crate that uses the finished library `p`: the
/// proc macros it loads and the libraries that export a macro with assembler includes.
fn comes_with(c: &Compile, p: &Path, libraries: &Libraries) -> Result<BTreeSet<PathBuf>> {
    let digests = &c.services.digests;
    let library = libraries.get(p)?;
    let name = (BELOW, p, library.digest(digests)?);
    let known = digests.recall::<BTreeSet<PathBuf>>(&name);
    let mut with = match known {
        Some(below) => below,
        None => {
            let mut below = BTreeSet::new();
            for p in loaded(c, p, libraries)? {
                if shared(&p) || exports_unreported(digests, &*libraries.get(&p)?)? {
                    below.insert(p);
                }
            }
            ensure!(library.is_there(), "replaced meanwhile: {}", p.display());
            digests.remember(&name, &below);
            below
        }
    };
    if !with.contains(p) && exports_unreported(digests, &library)? {
        ensure!(
            !shared(p),
            "a dynamic library that can export assembler includes"
        );
        with.insert(p.to_owned());
    }
    Ok(with)
}
/// Every crate that the finished library `p` loads, except those of the toolchain. A proc
/// macro loads only itself: what it was made from does not reach the crates that use it.
fn loaded(c: &Compile, p: &Path, libraries: &Libraries) -> Result<Vec<PathBuf>> {
    let found = below(&Shelves::new(c)?, p, &crate_listing(c, p)?)?;
    unreplaced(&libraries.dirs)?;
    Ok(found)
}
/// What rustc says about the finished library `p`.
fn crate_listing(c: &Compile, p: &Path) -> Result<String> {
    let o = c
        .given
        .compiler()
        .env("RUSTC_BOOTSTRAP", "1")
        .arg("-Zls=root")
        .arg(p)
        .output()?;
    ensure!(o.status.success(), "cannot list loaded crates");
    Ok(String::from_utf8(o.stdout)?)
}
/// The libraries that one compile can load, by name: the toolchain's, and those it is given.
struct Shelves {
    sdk: BTreeMap<OsString, PathBuf>,
    dependency: BTreeMap<OsString, PathBuf>,
}
impl Shelves {
    fn new(c: &Compile) -> Result<Self> {
        // Newer Cargo has a directory for each crate, so look into each of them only once.
        Ok(Self {
            sdk: names(library_dirs(&c.sys)?.iter().map(PathBuf::as_path)),
            dependency: names(c.unit.library_dirs()),
        })
    }
    /// The files of these libraries. None if one is not there.
    fn all(&self, names: &BTreeSet<String>) -> Option<Vec<PathBuf>> {
        let file = |n: &String| {
            let mut ends = [".rmeta", ".rlib", DLL_SUFFIX].iter();
            ends.find_map(|e| self.dependency.get(OsStr::new(&format!("{n}{e}"))))
        };
        names.iter().map(|n| file(n).cloned()).collect()
    }
}
/// The crates that `p` loads by this listing.
fn below(shelves: &Shelves, p: &Path, text: &str) -> Result<Vec<PathBuf>> {
    let (about, list) = text
        .split_once("=External Dependencies=\n")
        .context("unknown crate listing")?;
    if about.lines().any(|l| l == "proc_macro true") {
        return Ok(vec![p.to_owned()]);
    }
    ensure!(!list.trim().is_empty(), "unknown crate listing");
    let mut found = vec![];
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
            Some(&"MacrosOnly") => &[DLL_EXTENSION],
            _ => bail!("unknown crate listing"),
        };
        let find = |all: &BTreeMap<OsString, PathBuf>| {
            let file = |x| all.get(OsStr::new(&format!("lib{}.{x}", w[1])));
            types.iter().find_map(file).cloned()
        };
        match find(&shelves.dependency) {
            Some(p) => found.push(p),
            None => ensure!(
                find(&shelves.sdk).is_some(),
                "loaded crate not found: {}",
                w[1]
            ),
        }
    }
    Ok(found)
}
/// The compiled crates that rustc needs for this unit. Others in the same directories do
/// not belong to it, and can be half written.
fn crates(c: &Compile) -> Result<BTreeSet<PathBuf>> {
    let (u, digests, shelves) = (&c.unit, &c.services.digests, Shelves::new(c)?);
    // Many units use the same library, so its listing is kept.
    let loaded = |p: &Path| {
        let library = Held::new(p)?;
        let contents = library.digest(digests)?;
        let noted = digests.recall::<Loads>(&(LOADS, &contents)).flatten();
        if let Some(all) = noted.and_then(|n| shelves.all(&n)) {
            return Ok(all);
        }
        let listing = digests.once(&("crates/1", &contents), true, || {
            let listing = crate_listing(c, p)?;
            ensure!(library.is_there(), "replaced meanwhile: {}", p.display());
            Ok(listing)
        })?;
        below(&shelves, p, &listing)
    };
    let mut found = BTreeSet::new();
    for (_, p) in &u.externs {
        let alone = p.with_extension("rmeta");
        if *p == alone || !u.externs.iter().any(|(_, p)| *p == alone) {
            found.extend(loaded(p)?);
        }
        found.insert(p.clone());
    }
    if u.links || u.bundles {
        let whole: Vec<_> = found.iter().map(|p| p.with_extension("rlib")).collect();
        found.extend(whole.into_iter().filter(|p| p.is_file()));
    }
    Ok(found)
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
fn unchanged(
    c: &Compile,
    inputs: &Inputs,
    libraries: &Libraries,
    mut old: Listing,
    start: Time,
) -> Result<()> {
    let mut now = c.package();
    if inputs.macros.is_empty() {
        old.retain(|p, _| inputs.files.contains(p));
        now.retain(|p, _| inputs.files.contains(p));
    }
    let mut all = old.keys().chain(now.keys());
    let differs = || all.find(|p| old.get(*p) != now.get(*p));
    if let Some(p) = (old != now).then(differs).flatten() {
        bail!("package changed during compilation: {}", p.display());
    }
    let same = |p: &Path, touched: Time| {
        let same = touched < start;
        ensure!(same, "source changed during compilation: {}", p.display());
        Ok(())
    };
    for (p, m) in &now {
        m.map_or(Ok(()), |m| same(p, m.touched))?;
    }
    let files = inputs.files.iter().filter(|p| !now.contains_key(*p));
    let others = now
        .keys()
        .chain(files.clone())
        .filter_map(|p| other_module(p));
    let others = others.filter(|p| !now.contains_key(p));
    for p in files.cloned().chain(others) {
        fs::metadata(&p).map_or(Ok(()), |m| same(&p, newest(&m)))?;
    }
    dependencies(c, inputs, libraries, start)
}
/// The same for libraries, and for what an assembler or a linker read.
fn dependencies(c: &Compile, inputs: &Inputs, libraries: &Libraries, start: Time) -> Result<()> {
    let u = &c.unit;
    let mut built: Vec<PathBuf> = u.externs.iter().map(|(_, p)| p.clone()).collect();
    built.extend(inputs.macros.iter().cloned());
    built.extend(assembles(c, inputs)?);
    built.extend(inputs.linked.iter().cloned());
    built.extend(libraries.candidates.iter().cloned());
    built.extend(inputs.appeared().cloned());
    built.extend(libraries.files().cloned());
    let mut built = built
        .into_iter()
        .map(|p| Ok((libraries.metadata(&p)?, p)))
        .collect::<Result<Vec<_>>>()?;
    let dirs = u.search.iter().zip(&libraries.found);
    let dirs = dirs.filter_map(|((_, d), found)| Some((found.as_ref()?.0.clone(), d.clone())));
    built.extend(dirs);
    let cargos: BTreeSet<_> = u.library_dirs().collect();
    for (m, p) in built {
        // Cargo links the libraries it finished to other places, which moves their ctime.
        let time = match p.parent().is_some_and(|d| cargos.contains(d)) {
            true => modified(&m),
            false => newest(&m),
        };
        let same = time < start;
        ensure!(
            same,
            "dependency changed during compilation: {}",
            p.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn debug_files_of_a_crate_with_a_short_name() {
        for stem in ["a.", "u.", "gu."] {
            let name = format!("{stem}x{stem}y{stem}rcgu.dwo");
            let files = BTreeSet::from([name.clone(), format!("{stem}other.rcgu.dwo")]);
            let path = format!("/data.{stem}d/{name}");
            assert_eq!(at_end(path.as_bytes(), stem, &files), Some(&name));
            assert_eq!(at_end(b"/elsewhere", stem, &files), None);
        }
    }
    #[test]
    fn an_object_file_names_its_debug_file() -> Result<()> {
        let raw = "--crate-name a --crate-type lib --emit=dep-info,link -C extra-filename=-1 --out-dir /t src/lib.rs --target x86_64-unknown-linux-gnu -C split-debuginfo=unpacked";
        let raw: Vec<_> = raw.split(' ').map(OsString::from).collect();
        let unit = parse(&raw, Path::new("/w"))?;
        let stem = unit.dwo().unwrap();
        // Another crate's, one that is not a whole name, and its own in two folders.
        let object =
            b"\0/t/b-1.x.0.rcgu.dwo\0/t/a-1.y.0.rcgu.dwo2\0/t/a-1.x.0.rcgu.dwo\0a-1.z.0.rcgu.dwo\0";
        let names = ["a-1.x.0.rcgu.dwo", "a-1.z.0.rcgu.dwo"].map(str::to_owned);
        assert_eq!(debug_names(object, stem), BTreeSet::from(names));

        let dir = tempfile::tempdir()?;
        let (session, out) = (dir.path().join("s"), dir.path().join("out"));
        fs::create_dir(&session)?;
        fs::create_dir(&out)?;
        let [one, other] = ["a-1.x.0.rcgu.dwo", "a-1.z.0.rcgu.dwo"].map(|n| out.join(n));
        fs::write(session.join("x.o"), object)?;
        // Without its file the state is of no use.
        assert!(place_debug_files(&session, &out, stem).is_err());
        fs::write(session.join("x.dwo"), "saved")?;
        fs::write(&other, "there")?;
        place_debug_files(&session, &out, stem)?;
        assert_eq!(fs::read(one)?, b"saved");
        assert_eq!(fs::read(other)?, b"there");
        Ok(())
    }
}
