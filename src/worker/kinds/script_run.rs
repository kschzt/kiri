//! Running a build script: what it printed and its OUT_DIR.
use crate::{
    worker::{
        asked::{self, Listener},
        digest::{each, Digests},
        executor::{Request, Run, Text},
        files::{at, identities, modified, newest, Listing, Time},
        kinds::{
            archive::{pack, unpack},
            whole::Description,
        },
        outside::Outside,
        pipeline::Action,
        places::Places,
        processor,
        remote::{self, Job},
        services::Services,
        stage::Stage,
        toolchain::{c_tool, compiler, tools},
        why::Seen,
    },
    Blob,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

/// None if there is no store, or this run cannot be stored.
pub fn recognise(services: &'static Services, request: &Arc<Request>) -> Option<Script> {
    if services.stores.none() {
        return None;
    }
    let script = Script::new(services, request);
    let failed = |e: &anyhow::Error| {
        let event = json!({"phase":"script_local","reason":format!("{e:#}")});
        services.events.note(request, event);
        services.events.ran_unstored(request, Instant::now(), e);
    };
    script.inspect_err(failed).ok()
}

/// What a run declared it depends on. Contents are never taken from here.
#[derive(Serialize, Deserialize)]
pub struct Declared {
    files: BTreeSet<PathBuf>,
    env: BTreeSet<String>,
    /// Not declared, but the script asked for it.
    asked: BTreeSet<String>,
}
pub struct Script {
    services: &'static Services,
    given: Arc<Request>,
    /// The same, with the listener in its environment.
    request: Request,
    listener: Option<Listener>,
    label: String,
    out: PathBuf,
    places: Places,
    immutable: Vec<PathBuf>,
    sys: PathBuf,
    /// The compiler's identity, the program and its arguments.
    parts: (String, Blob, Vec<OsString>),
    names: [String; 1],
}
const ARCHIVE: &str = "script-run";
/// The variables it asked for. Only on the way to `Declared`.
const ASKED: &str = "asked";
/// Where installed packages are, which `tools` covers.
const IMAGE: &[&str] = if cfg!(target_os = "macos") {
    &[
        "/usr",
        "/bin",
        "/opt",
        "/Library",
        "/Applications",
        "/System",
    ]
} else {
    &["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt"]
};

impl Action for Script {
    type Reads = Declared;
    const LIST: &'static str = "declared.json";
    type Before = Vec<Found>;
    type After = ();

    fn request(&self) -> &Request {
        &self.request
    }
    fn out(&self) -> &Path {
        &self.out
    }
    fn names(&self) -> &[String] {
        &self.names
    }
    fn read_by_compiles(&self) -> bool {
        false
    }
    fn event(&self, what: &str) -> Value {
        json!({"phase":format!("script_{what}"),"package":self.label})
    }
    fn places(&self) -> &Places {
        &self.places
    }
    fn part(&self) -> Description {
        let beside = self.out.parent().unwrap_or(&self.out);
        // Newer Cargo has a folder for each run.
        let all = [beside.join("output"), beside.join("run/stdout")];
        Description {
            folder: Some((ARCHIVE.into(), self.out.clone())),
            printed: Some(all[usize::from(beside.join("run").is_dir())].clone()),
            ..Description::default()
        }
    }
    fn outside(&self, d: &Declared) -> Outside {
        let cwd = &self.given.cwd;
        let mut trees: BTreeSet<_> = d.files.iter().map(|p| (cwd.join(p), false)).collect();
        if d.files.is_empty() && d.env.is_empty() {
            trees.insert((cwd.clone(), true));
        }
        for (k, v) in &self.given.env {
            // What another script found, such as an installed library.
            if k.as_bytes().starts_with(b"DEP_") {
                let found = paths(v).into_iter();
                let found = found.filter(|p| !IMAGE.iter().any(|d| p.starts_with(d)));
                trees.extend(found.map(|p| (p, false)));
            }
        }
        let vars = self.given.env.keys().filter_map(|k| k.to_str());
        let vars = vars.filter(|k| relevant(k)).map(Into::into);
        let read = d.env.union(&d.asked).filter(|k| !unrelated(k)).cloned();
        let names = ["Cargo.toml", "Cargo.lock"];
        let values = self.given.env.values().filter_map(|v| v.to_str());
        Outside {
            files: cwd
                .ancestors()
                .flat_map(|d| names.map(|n| d.join(n)))
                .collect(),
            trees,
            vars: vars.chain(read).collect(),
            compilers: self
                .given
                .var("RUSTC")
                .map(Into::into)
                .into_iter()
                .collect(),
            scripts: true,
            native: processor::native(values),
            ..Outside::default()
        }
    }
    fn selector(&self) -> Result<Blob> {
        let needed = |k: &OsStr| k.to_str().is_none_or(relevant);
        let given = self.given.env.iter().filter(|(k, _)| needed(k));
        // Another script's metadata names files it made or found. Cargo runs this
        // script again whenever that one ran again, so look at those files.
        let mut upstream = Vec::new();
        for (_, v) in given
            .clone()
            .filter(|(k, _)| k.as_bytes().starts_with(b"DEP_"))
        {
            for p in paths(v) {
                if !IMAGE.iter().any(|d| p.starts_with(d)) && !self.fixed(&p) {
                    self.tree(&p, DECLARED, &mut upstream)?;
                }
            }
        }
        let (compiler, program, args) = &self.parts;
        let key = self.places.key(&(
            "kiri/script-run/selector/4",
            compiler,
            program,
            args.iter().map(Text::from).collect::<Vec<_>>(),
            &self.given.cwd,
            self.given.variables(needed),
            upstream,
            tools(&self.services.digests, &self.given)?,
        ))?;
        processor::bind(key, given.filter_map(|(_, v)| v.to_str()))
    }
    /// What it is about: its own program can change too.
    fn command(&self) -> Result<Blob> {
        self.places.key(&("script", &self.given.cwd, &self.out))
    }
    fn key(&self, selector: &Blob, d: &Declared, _: Option<&()>) -> Result<(Blob, Seen)> {
        let mut found = Vec::new();
        if d.files.is_empty() && d.env.is_empty() && !self.fixed(&self.given.cwd) {
            // Cargo then watches the package's own files.
            found = self.package(true)?;
        }
        for p in &d.files {
            let p = self.given.cwd.join(p);
            if self.fixed(&p) || p.starts_with(&self.out) {
                continue;
            }
            // Cargo runs a script every time when a file it declares is missing,
            // and some scripts declare one for exactly that reason.
            ensure!(p.exists(), "declared file is missing: {}", p.display());
            self.tree(&p, DECLARED, &mut found)?;
        }
        let vars: Vec<_> = d
            .env
            .union(&d.asked)
            .filter(|k| !matches!(k.as_str(), "NUM_JOBS" | "CARGO_MAKEFLAGS" | "RUSTC_WRAPPER"))
            .map(|k| (k, self.given.var(k).map(Text::from)))
            .collect();
        let files: BTreeMap<_, _> = d.files.iter().map(|p| (p, ())).collect();
        let found: BTreeMap<_, _> = found.iter().map(|f| (&f.path, f)).collect();
        let mut seen = Seen::default();
        let (compiler, program, _) = &self.parts;
        seen.add("the compiler".into(), compiler);
        seen.add("the build script".into(), program);
        let given = self.given.env.iter();
        let given =
            given.filter_map(|(k, v)| Some((k.to_str().filter(|k| relevant(k))?, Text::from(v))));
        given.for_each(|(k, v)| seen.variable(k, &Some(v)));
        vars.iter().for_each(|(k, v)| seen.variable(k, v));
        for (p, f) in &found {
            seen.file(&self.given, p, f);
        }
        let parts = ("kiri/script-run/3", selector, files, found, &vars);
        let key = self.places.key(&parts)?;
        let values = vars.iter().filter_map(|(k, _)| self.given.var(k)?.to_str());
        let key = processor::bind(key, values)?;
        Ok((key, seen))
    }
    fn job(&self) -> Option<Result<Job<'_>>> {
        let vars = self.given.env.iter();
        let mut vars = vars.filter(|(k, _)| k.to_str().is_some_and(relevant));
        if vars.any(|(_, v)| v.to_str().is_some_and(|v| processor::native([v]))) {
            return Some(Err(anyhow!("it asks for this machine's processor")));
        }
        // What other scripts made for this one.
        let upstream = self.given.env.iter();
        let upstream = upstream.filter(|(k, _)| k.as_bytes().starts_with(b"DEP_"));
        let target = self.target();
        let made = |p: PathBuf| {
            let out = p.ancestors().find(|d| d.ends_with("out"))?.to_owned();
            // Any other one is a folder of the user.
            let below = out.canonicalize().ok()?.starts_with(target.as_ref()?);
            below.then_some(out)
        };
        let upstream = upstream.flat_map(|(_, v)| paths(v)).filter_map(made);
        let trees: BTreeSet<_> = upstream.chain([self.given.cwd.clone()]).collect();
        Some(Ok(Job::Script(remote::Script {
            request: &self.given,
            sys: &self.sys,
            tools: &self.parts.0,
            out: &self.out,
            trees: trees.into_iter().collect(),
            archive: ARCHIVE,
            asked: self.listener.as_ref().map(Listener::list),
            install: Box::new(|stage| self.replace(stage)),
        })))
    }
    fn before(&self) -> Result<Vec<Found>> {
        // Files of an earlier run would be stored under the present inputs.
        let empty = at(&self.out, fs::read_dir(&self.out))?.next().is_none();
        ensure!(empty, "OUT_DIR was not empty");
        self.package(!self.fixed(&self.given.cwd))
    }
    fn collect(&self, _: Time, run: &Run, stage: &mut Stage) -> Result<(Listing, ())> {
        if let Some(l) = &self.listener {
            stage.hold(ASKED, &l.list())?;
        }
        pack(&self.out, &stage.join(ARCHIVE), |size| stage.take(size))?;
        let cwd = &self.given.cwd;
        let package = if self.fixed(cwd) {
            vec![]
        } else {
            self.package(false)?
        };
        let declared = declared(&run.stdout).files;
        let declared = declared.into_iter().map(|p| cwd.join(p));
        let read = package.into_iter().map(|f| f.path).chain(declared);
        Ok((identities(read.chain([cwd.clone()])), ()))
    }
    fn reads(&self, run: &Run, stage: &Stage, _: &()) -> Result<Declared> {
        if let Some(p) = self.elsewhere(&run.stdout) {
            bail!("it names its own file outside OUT_DIR: {}", p.display());
        }
        let mut read = declared(&run.stdout);
        if self.listener.is_some() {
            read.asked = asked::names(&stage.source(ASKED)?)?;
            read.asked
                .retain(|k| !unrelated(k) && !read.env.contains(k));
        }
        Ok(read)
    }
    /// Stored results only bring back OUT_DIR. A file written into the package would be
    /// missing, and an input written meanwhile may not be what was read. Writing the
    /// same contents again is harmless.
    fn unchanged(&self, before: Vec<Found>, start: Time, list: &Declared, _: &()) -> Result<()> {
        let mut now = self.package(false)?;
        let gone = before
            .iter()
            .find(|b| !now.iter().any(|f| f.path == b.path));
        ensure!(gone.is_none(), "a file of the package went away");
        for p in &list.files {
            let p = self.given.cwd.join(p);
            if !p.starts_with(&self.out) && p.exists() {
                let walk = Walk {
                    read: false,
                    ..DECLARED
                };
                self.tree(&p, walk, &mut now)?;
            }
        }
        for f in now.iter().filter(|f| f.time.is_some_and(|t| t >= start)) {
            let same = before.iter().any(|b| {
                b.path == f.path
                    && b.contents.is_some()
                    && b.contents == self.services.digests.of(&f.path).ok()
            });
            ensure!(same, "written during the run: {}", f.path.display());
        }
        Ok(())
    }
    fn install(&self, stage: &Path, _: &Self::Reads, _: &[(String, Blob)]) -> Result<()> {
        self.replace(stage)
    }
}
impl Script {
    /// Replace OUT_DIR as a whole, so that a failure leaves the old one.
    fn replace(&self, stage: &Path) -> Result<()> {
        let (new, old) = (stage.join("new"), stage.join("old"));
        fs::create_dir(&new)?;
        unpack(&stage.join(ARCHIVE), &new)?;
        fs::rename(&self.out, &old)?;
        if let Err(e) = fs::rename(&new, &self.out) {
            fs::rename(&old, &self.out)?;
            return Err(e.into());
        }
        Ok(())
    }
    fn new(services: &'static Services, request: &Arc<Request>) -> Result<Self> {
        let digests = &services.digests;
        let rustc = request.var("RUSTC").context("no RUSTC")?;
        let home = request.cargo_home();
        let out = PathBuf::from(request.var("OUT_DIR").context("no OUT_DIR")?);
        let mut started = Request::clone(request);
        // Without it the run is stored all the same, as that of a static program is.
        let beside = out.parent().unwrap_or(&out);
        let listener =
            Listener::new(Path::new(&request.program), beside, false).unwrap_or_default();
        if let Some(l) = &listener {
            started.env.extend(l.variables(request.var("LD_PRELOAD")));
        }
        let (sys, compiler) = compiler(digests, request, rustc)?;
        Ok(Self {
            services,
            places: Places::new(request, &out, &sys),
            given: request.clone(),
            request: started,
            listener,
            sys,
            label: request
                .var("CARGO_PKG_NAME")
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            out,
            // Cargo never looks for changes in these.
            immutable: home
                .iter()
                .flat_map(|h| [h.join("registry"), h.join("git")])
                .collect(),
            parts: (
                compiler.hash,
                digests.of(Path::new(&request.program))?,
                request.args.clone(),
            ),
            names: [ARCHIVE.into()],
        })
    }
    fn fixed(&self, p: &Path) -> bool {
        self.immutable.iter().any(|d| p.starts_with(d))
    }
    fn package(&self, read: bool) -> Result<Vec<Found>> {
        let (mut found, walk) = (
            Vec::new(),
            Walk {
                package: true,
                read,
            },
        );
        self.tree(&self.given.cwd, walk, &mut found)?;
        Ok(found)
    }
    fn tree(&self, p: &Path, walk: Walk, all: &mut Vec<Found>) -> Result<()> {
        all.extend(found(&self.services.digests, p, walk, self.profile())?);
        Ok(())
    }
    /// `target/debug` for `target/debug/build/PACKAGE-HASH/out`.
    fn profile(&self) -> Option<&Path> {
        self.out
            .ancestors()
            .find(|p| p.ends_with("build"))?
            .parent()
    }
    /// The target directory.
    fn target(&self) -> Option<PathBuf> {
        let mut above = self.out.ancestors();
        let marked = above.find(|d| d.join("CACHEDIR.TAG").exists());
        marked
            .or_else(|| self.profile()?.parent())?
            .canonicalize()
            .ok()
    }
    /// A path the script told Cargo about that a replay would not bring back: inside
    /// the target directory, but neither in OUT_DIR nor where another script told
    /// this one to look.
    fn elsewhere(&self, stdout: &[u8]) -> Option<PathBuf> {
        let real = |p: &Path| p.canonicalize().ok();
        let target = self.target()?;
        let mut fine = vec![real(&self.out)?];
        for (_, v) in self
            .given
            .env
            .iter()
            .filter(|(k, _)| k.as_bytes().starts_with(b"DEP_"))
        {
            for p in paths(v).iter().filter_map(|p| real(p)) {
                // All of that script's OUT_DIR is there when this one runs.
                let out = p.ancestors().find(|d| d.ends_with("out"));
                let out = out.filter(|d| d.starts_with(&target));
                fine.push(out.unwrap_or(&p).into());
            }
        }
        let text = String::from_utf8_lossy(stdout);
        text.lines()
            .filter_map(directive)
            .filter(|l| !l.starts_with("rerun-if-"))
            .flat_map(|l| l.split(|c: char| c == '=' || separates(c)))
            .map(|w| w.strip_prefix("-L").unwrap_or(w))
            .filter(|w| w.contains('/'))
            .filter_map(|w| real(&self.given.cwd.join(w)))
            .find(|p| {
                *p != target && p.starts_with(&target) && !fine.iter().any(|f| p.starts_with(f))
            })
    }
}
#[derive(Serialize)]
pub struct Found {
    pub path: PathBuf,
    mode: u32,
    contents: Option<Blob>,
    /// For comparing with the start of a run; not part of any key.
    #[serde(skip)]
    pub time: Option<Time>,
}
#[derive(Clone, Copy)]
pub struct Walk {
    /// Leave out what Cargo does not count as files of this package.
    pub package: bool,
    pub read: bool,
}
/// Names and contents below `p`, following links like Cargo does, without the folder `output`.
pub fn found(digests: &Digests, p: &Path, walk: Walk, output: Option<&Path>) -> Result<Vec<Found>> {
    let mut found = vec![];
    names(p, walk, output, &mut vec![], &mut found)?;
    if walk.read {
        // S_IFMT and S_IFREG, whose type depends on the system.
        let file = |f: &&mut Found| f.mode & 0o170000 == 0o100000;
        let files: Vec<_> = found.iter_mut().filter(file).collect();
        let read = each(files.iter().map(|f| &f.path), |p| digests.of(p))?;
        let read: Vec<_> = files.iter().map(|f| read[&f.path].clone()).collect();
        for (f, b) in files.into_iter().zip(read) {
            f.contents = Some(b);
        }
    }
    Ok(found)
}
/// The same without contents.
fn names(
    p: &Path,
    walk: Walk,
    output: Option<&Path>,
    above: &mut Vec<(u64, u64)>,
    found: &mut Vec<Found>,
) -> Result<()> {
    let mut add = |mode, time| {
        found.push(Found {
            path: p.into(),
            mode,
            contents: None,
            time,
        })
    };
    let Ok(m) = fs::metadata(p) else {
        // A dangling link.
        add(0, None);
        return Ok(());
    };
    if !m.is_dir() {
        add(m.mode(), Some(newest(&m)));
        return Ok(());
    }
    let id = (m.dev(), m.ino());
    if above.contains(&id) {
        return Ok(());
    }
    // It moves when a name is added or removed.
    let time = (!walk.package).then(|| modified(&m));
    add(m.mode(), time);
    let mut inside: Vec<_> = at(p, fs::read_dir(p))?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<_>>()?;
    inside.sort();
    above.push(id);
    for q in inside {
        // Cargo's own output directory, and what is not part of the package.
        let made = q.join("CACHEDIR.TAG").exists() || Some(&*q) == output;
        let foreign = walk.package
            && (q.file_name() == Some(OsStr::new(".git")) || q.join("Cargo.toml").exists());
        if !made && !foreign {
            names(&q, walk, output, above, found)?;
        }
    }
    above.pop();
    Ok(())
}
const DECLARED: Walk = Walk {
    package: false,
    read: true,
};
fn directive(line: &str) -> Option<&str> {
    let line = line.trim();
    line.strip_prefix("cargo::")
        .or_else(|| line.strip_prefix("cargo:"))
}
/// Reads the declarations the way Cargo does.
fn declared(stdout: &[u8]) -> Declared {
    let mut d = Declared {
        files: BTreeSet::new(),
        env: BTreeSet::new(),
        asked: BTreeSet::new(),
    };
    for line in stdout.split(|b| *b == b'\n') {
        let Some(l) = std::str::from_utf8(line).ok().and_then(directive) else {
            continue;
        };
        if let Some(p) = l.strip_prefix("rerun-if-changed=") {
            d.files.insert(p.into());
        } else if let Some(k) = l.strip_prefix("rerun-if-env-changed=") {
            d.env.insert(k.into());
        }
    }
    d
}
fn separates(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | ':' | ',' | '"' | '\'')
}
/// Absolute paths in a value such as `/a/include`, `-I/a;-I/b` or `/a:/b`.
fn paths(v: &OsStr) -> BTreeSet<PathBuf> {
    v.to_string_lossy()
        .split(separates)
        .filter_map(|w| Some(PathBuf::from(&w[w.find('/')?..])))
        .filter(|p| p.components().count() > 2 && p.exists())
        .collect()
}
/// A script may ask for these, but its result does not depend on them: how many jobs may
/// run, where temporary files go, and what Kiri and others put around the compiler.
/// RUSTC is in the key by its contents. What a script declares is taken at its word.
fn unrelated(k: &str) -> bool {
    let names = [
        "NUM_JOBS",
        "CARGO_MAKEFLAGS",
        "MAKEFLAGS",
        "TMPDIR",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
    ];
    names.contains(&k) || k.starts_with("KIRI_")
}
/// Variables Cargo sets for scripts, and those compilers and pkg-config read.
pub fn relevant(k: &str) -> bool {
    if let Some(c) = k.strip_prefix("CARGO_") {
        // The job server and Cargo's own settings. Those that matter to a script
        // reach it as OPT_LEVEL, CARGO_ENCODED_RUSTFLAGS and so on.
        return !matches!(c, "MAKEFLAGS" | "INCREMENTAL")
            && !["BUILD_", "PROFILE_", "TERM_", "REGISTR", "NET_", "HTTP_"]
                .iter()
                .any(|p| c.starts_with(p));
    }
    if k.ends_with("_WRAPPER") || matches!(k, "LD_LIBRARY_PATH" | "LD_PRELOAD") {
        return false;
    }
    // RUSTC itself is in the key by its contents.
    k.starts_with("DEP_")
        || k.starts_with("RUSTC_")
        || matches!(
            k,
            "CARGO"
                | "OUT_DIR"
                | "TARGET"
                | "HOST"
                | "PROFILE"
                | "DEBUG"
                | "OPT_LEVEL"
                | "PATH"
                | "LIBRARY_PATH"
                | "COMPILER_PATH"
                | "GCC_EXEC_PREFIX"
                | "SOURCE_DATE_EPOCH"
        )
        // Clang goes by these for Apple's systems, also on another one.
        || k.ends_with("_DEPLOYMENT_TARGET")
        || matches!(k, "DEVELOPER_DIR" | "SDKROOT" | "TOOLCHAINS")
        || k.ends_with("CPATH")
        || k.ends_with("_INCLUDE_PATH")
        || c_tool(k)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn declarations_are_read_like_cargo_reads_them() {
        let d = declared(b"cargo:rerun-if-changed=a b \n  cargo::rerun-if-env-changed=X\r\nrerun-if-changed=no\n\xff\n");
        assert_eq!(d.files, ["a b".into()].into());
        assert_eq!(d.env, ["X".to_owned()].into());
    }
    #[test]
    fn variables() {
        for k in [
            "CARGO_FEATURE_X",
            "HOST_CC",
            "CFLAGS_x86_64",
            "DEP_Z_ROOT",
            "PKG_CONFIG_PATH",
            "CPATH",
        ] {
            assert!(relevant(k), "{k}");
        }
        for k in [
            "CARGO_MAKEFLAGS",
            "NUM_JOBS",
            "CARGO_REGISTRIES_A_TOKEN",
            "HOME",
            "KIRI_STORE_URL",
            "LANG",
            "LC_ALL",
            "LD_LIBRARY_PATH",
            "RUST_BACKTRACE",
            "RUSTC",
            "RUSTC_WRAPPER",
            "CARGO_PROFILE_DEV_DEBUG",
        ] {
            assert!(!relevant(k), "{k}");
        }
    }
}
