//! Reuse the result of running a build script: what it printed and its OUT_DIR.
//!
//! Cargo starts the program itself, so nothing sees the run. After the worker has
//! compiled a build script it therefore leaves a small shell launcher in the
//! program's place and the program beside it. The launcher starts the worker, which
//! asks the stores and runs the program when they have no answer. With the worker
//! off or removed, the launcher just runs the program. See docs/runner-rollout.md.
use super::{
    completion::propagate,
    editable::installed_event as note,
    places::{Bound, Places},
    runner::{
        background, compiler, digest, open, operand, run_streaming, store_failed, stores, within,
        LOOKUP, TRANSFER,
    },
    verified_store::Backend,
};
use anyhow::{bail, ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::Command,
    time::{Duration, Instant, UNIX_EPOCH},
};

// ---- after the compile: put the launcher in place ----

pub(super) const RUN: &str = "--script-run";

/// Where rustc writes the program, if this command compiles a build script. Cargo
/// names every other executable it compiles in CARGO_BIN_NAME.
pub(super) fn program(raw: &[OsString]) -> Option<PathBuf> {
    let name = operand(raw, "--crate-name")?;
    if operand(raw, "--crate-type")? != "bin"
        || raw.iter().any(|a| a == "--test")
        || env::var_os("CARGO_BIN_NAME").is_some()
        || env::var_os("CARGO_CRATE_NAME").as_deref() != Some(name)
    {
        return None;
    }
    let mut file = name.to_owned();
    if let Some(s) = raw.iter().find_map(|a| {
        let a = a.to_str()?;
        a.strip_prefix("-C")
            .unwrap_or(a)
            .strip_prefix("extra-filename=")
    }) {
        file.push(s);
    }
    Some(
        env::current_dir()
            .ok()?
            .join(operand(raw, "--out-dir")?)
            .join(file),
    )
}
/// Compile a build script like stock Cargo would, then place the launcher.
pub(super) fn compile(tool: &OsStr, raw: &[OsString], program: &Path) -> io::Result<i32> {
    let status = Command::new(tool).args(raw).status()?;
    if status.success() {
        place(tool, raw, program);
    }
    propagate(status)
}
/// Never fails: without a launcher, Cargo runs the program directly.
pub(super) fn place(tool: &OsStr, raw: &[OsString], program: &Path) {
    // Under a workspace wrapper such as clippy-driver, rustc is the first argument.
    let rustc = raw
        .first()
        .filter(|a| !a.as_bytes().starts_with(b"-"))
        .map_or(tool, |a| a.as_os_str());
    if let Err(e) = launcher(rustc, program) {
        note(json!({"phase":"script_launcher_skipped","reason":format!("{e:#}")}));
    }
}
fn quoted(s: &Path) -> Result<String> {
    let s = s.to_str().context("path is not UTF-8")?;
    Ok(format!("'{}'", s.replace('\'', r"'\''")))
}
fn launcher(rustc: &OsStr, program: &Path) -> Result<()> {
    ensure!(Path::new("/bin/sh").exists(), "no shell for the launcher");
    let name = program.file_name().context("program name")?;
    let mut beside = name.to_owned();
    beside.push(".program");
    let real = program.with_file_name(&beside);
    let text = format!(
        "#!/bin/sh\n\
         # Placed by kiri-build-worker; the program Cargo compiled is beside this file.\n\
         kiri_program=\"${{0%/*}}\"/{}\n\
         [ -x \"$kiri_program\" ] || kiri_program={}\n\
         if [ \"$KIRI_RUNNER_MODE\" = combined ] && [ -x {worker} ]; then\n  \
         exec {worker} {RUN} {} \"$kiri_program\" \"$@\"\n\
         fi\n\
         exec \"$kiri_program\" \"$@\"\n",
        quoted(Path::new(&beside))?,
        quoted(&real)?,
        compiler(rustc)?.1.hash,
        worker = quoted(&env::current_exe()?)?,
    );
    let mode = fs::metadata(program)?.permissions();
    let mut t = tempfile::NamedTempFile::new_in(program.parent().context("program directory")?)?;
    t.write_all(text.as_bytes())?;
    t.as_file().set_permissions(mode)?;
    // Close it before anything can start it.
    let t = t.into_temp_path();
    fs::rename(program, &real)?;
    if let Err(e) = t.persist(program) {
        fs::rename(&real, program)?;
        return Err(e.into());
    }
    Ok(())
}

// ---- the run ----

/// `worker --script-run COMPILER PROGRAM [ARG...]`, started by the launcher.
pub(super) fn run(args: Vec<OsString>) -> io::Result<i32> {
    let [compiler, program, rest @ ..] = &args[..] else {
        return Err(io::Error::other("expected a build script"));
    };
    let mut stock = Command::new(program);
    stock.args(rest);
    let script = match Script::new(compiler, Path::new(program), rest) {
        Ok(s) if !stores().is_empty() => s,
        Ok(_) => return Err(stock.exec()),
        Err(e) => {
            note(json!({"phase":"script_local","reason":format!("{e:#}")}));
            return Err(stock.exec());
        }
    };
    if let Some((out, err)) = script.restore() {
        io::stderr().write_all(&err)?;
        io::stdout().write_all(&out)?;
        return Ok(0);
    }
    script.record(stock)
}

/// What a run declared it depends on. Contents are never taken from here.
#[derive(Serialize, Deserialize)]
struct Declared {
    files: BTreeSet<PathBuf>,
    env: BTreeSet<String>,
    /// The places the result belongs to. Set after the key of the rest was made.
    #[serde(default)]
    bound: Bound,
}
struct Script {
    label: String,
    out: PathBuf,
    cwd: PathBuf,
    immutable: Vec<PathBuf>,
    parts: (String, Blob, Vec<OsString>),
    selector: Blob,
    places: Places,
    began: Instant,
}
const ARCHIVE: &str = "script-run";
const LIST: &str = "declared.json";
const MODE: u32 = 0o600;

impl Script {
    fn new(compiler: &OsStr, program: &Path, args: &[OsString]) -> Result<Self> {
        let began = Instant::now();
        let home = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".cargo")));
        let mut s = Self {
            label: env::var("CARGO_PKG_NAME").unwrap_or_default(),
            places: Places::new(
                Path::new(&env::var_os("OUT_DIR").context("no OUT_DIR")?),
                &env::current_dir()?,
                None,
            ),
            out: env::var_os("OUT_DIR").context("no OUT_DIR")?.into(),
            cwd: env::current_dir()?,
            // Cargo never looks for changes in these.
            immutable: home
                .iter()
                .flat_map(|h| [h.join("registry"), h.join("git")])
                .collect(),
            parts: (
                compiler.to_string_lossy().into_owned(),
                digest(program)?,
                args.to_vec(),
            ),
            selector: Blob::bytes(b""),
            began,
        };
        s.selector = s.select()?;
        Ok(s)
    }
    /// Everything known before the run. It locates what the last run declared.
    fn select(&self) -> Result<Blob> {
        let mut vars: Vec<_> = env::vars_os()
            .filter(|(k, _)| k.to_str().is_none_or(relevant))
            .collect();
        vars.sort();
        let named: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k, self.places.name_os(v)))
            .collect();
        // Another script's metadata names files it made or found. Cargo runs this
        // script again whenever that one ran again, so look at those files.
        let mut upstream = Vec::new();
        for (_, v) in vars
            .iter()
            .filter(|(k, _)| k.as_bytes().starts_with(b"DEP_"))
        {
            for p in paths(v) {
                let image = ["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt"];
                if !image.iter().any(|d| p.starts_with(d)) && !self.fixed(&p) {
                    self.tree(&p, DECLARED, &mut Vec::new(), &mut upstream)?;
                }
            }
        }
        Blob::of(&(
            "kiri/script-run/selector/2",
            &self.parts,
            self.places.name_path(&self.cwd),
            named,
            upstream,
            tools()?,
        ))
    }
    fn fixed(&self, p: &Path) -> bool {
        self.immutable.iter().any(|d| p.starts_with(d))
    }
    /// The full key: the selector, the declared names and their present contents.
    fn key(&self, d: &Declared) -> Result<Blob> {
        let mut found = Vec::new();
        if d.files.is_empty() && d.env.is_empty() && !self.fixed(&self.cwd) {
            // Cargo then watches the package's own files.
            found = self.package(true)?;
        }
        for p in &d.files {
            let p = self.cwd.join(self.places.real_path(p));
            if self.fixed(&p) || p.starts_with(&self.out) {
                continue;
            }
            // Cargo runs a script every time when a file it declares is missing,
            // and some scripts declare one for exactly that reason.
            ensure!(p.exists(), "declared file is missing: {}", p.display());
            self.tree(&p, DECLARED, &mut Vec::new(), &mut found)?;
        }
        let vars: Vec<_> = d
            .env
            .iter()
            .filter(|k| !matches!(k.as_str(), "NUM_JOBS" | "CARGO_MAKEFLAGS" | "RUSTC_WRAPPER"))
            .map(|k| (k, env::var_os(k).map(|v| self.places.name_os(v))))
            .collect();
        let key = (
            "kiri/script-run/2",
            &self.selector,
            &d.files,
            &d.env,
            found,
            vars,
        );
        Blob::of(&key)
    }
    fn package(&self, read: bool) -> Result<Vec<Found>> {
        let (mut found, walk) = (
            Vec::new(),
            Walk {
                package: true,
                read,
            },
        );
        self.tree(&self.cwd, walk, &mut Vec::new(), &mut found)?;
        Ok(found)
    }
    /// Names and contents below `p`, following links like Cargo does.
    fn tree(
        &self,
        p: &Path,
        walk: Walk,
        above: &mut Vec<(u64, u64)>,
        found: &mut Vec<Found>,
    ) -> Result<()> {
        let mut add = |mode, time, contents| {
            found.push(Found {
                named: self.places.name_path(p),
                path: p.into(),
                mode,
                contents,
                time,
            })
        };
        let Ok(m) = fs::metadata(p) else {
            // A dangling link.
            add(0, None, None);
            return Ok(());
        };
        if !m.is_dir() {
            let contents = if m.is_file() && walk.read {
                Some(digest(p)?)
            } else {
                None
            };
            add(m.mode(), Some(newest(&m)), contents);
            return Ok(());
        }
        let id = (m.dev(), m.ino());
        if above.contains(&id) {
            return Ok(());
        }
        // It moves when a name is added or removed.
        let time = (!walk.package).then(|| (m.mtime(), m.mtime_nsec()));
        add(m.mode(), time, None);
        let mut names: Vec<_> = fs::read_dir(p)?
            .map(|e| e.map(|e| e.path()))
            .collect::<io::Result<_>>()?;
        names.sort();
        above.push(id);
        for q in names {
            // Cargo's own output directory, and what is not part of the package.
            let output = q.join("CACHEDIR.TAG").exists() || Some(&*q) == self.profile();
            let foreign = walk.package
                && (q.file_name() == Some(OsStr::new(".git")) || q.join("Cargo.toml").exists());
            if !output && !foreign {
                self.tree(&q, walk, above, found)?;
            }
        }
        above.pop();
        Ok(())
    }
    /// `target/debug` for `target/debug/build/PACKAGE-HASH/out`.
    fn profile(&self) -> Option<&Path> {
        self.out
            .ancestors()
            .find(|p| p.ends_with("build"))?
            .parent()
    }

    fn restore(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let stores = stores();
        let rt = runtime().ok()?;
        let (list_name, archive_name) = ([LIST.into()], [ARCHIVE.into()]);
        for (tier, url) in &stores {
            let found = rt.block_on(async {
                let t = tempfile::tempdir()?;
                let db = open(url).await?;
                let list = db.restore(&self.selector.hash, &list_name, t.path(), true, None);
                if within(LOOKUP, list).await?.is_none() {
                    return Ok(None);
                }
                let list: Declared = serde_json::from_slice(&fs::read(t.path().join(LIST))?)?;
                // A declared file may simply be gone now.
                let Ok(key) = self.key(&list) else {
                    return Ok(None);
                };
                let key = self.places.bind(&key, &list.bound)?;
                let hit = db.restore(&key.hash, &archive_name, t.path(), true, None);
                let Some((out, err, ..)) = within(TRANSFER, hit).await? else {
                    return Ok(None);
                };
                self.install(&t.path().join(ARCHIVE))?;
                if *tier == "shared" && stores.len() > 1 {
                    // Best effort: the next job here need not ask the shared store.
                    if let Ok(db) = Backend::new(&stores[0].1, true).await {
                        let _ = self.publish(&db, &key, &list, t.path(), (&out, &err)).await;
                    }
                }
                anyhow::Ok(Some((key, out, err)))
            });
            match found {
                Ok(Some((key, out, err))) => {
                    let ms = self.began.elapsed().as_millis() as u64;
                    note(
                        json!({"phase":"script_hit","package":self.label,"tier":tier,"key":key.hash,"ms":ms}),
                    );
                    return Some((self.places.real(&out), self.places.real(&err)));
                }
                Ok(None) => note(json!({"phase":"script_miss","package":self.label,"tier":tier})),
                Err(e) => store_failed(tier, &self.label, &e),
            }
        }
        None
    }
    /// Replace OUT_DIR as a whole, so that a failure leaves the old one.
    fn install(&self, archive: &Path) -> Result<()> {
        let beside = |s: &str| {
            let mut n = self.out.clone().into_os_string();
            n.push(format!(".kiri-{s}-{}", std::process::id()));
            PathBuf::from(n)
        };
        let (new, old) = (beside("new"), beside("old"));
        fs::create_dir(&new)?;
        let done = unpack(archive, &new).and_then(|()| {
            fs::rename(&self.out, &old)?;
            if let Err(e) = fs::rename(&new, &self.out) {
                fs::rename(&old, &self.out)?;
                return Err(e.into());
            }
            Ok(())
        });
        let _ = fs::remove_dir_all(if done.is_ok() { old } else { new });
        done
    }

    /// Run the program once, pass on everything it prints, and publish the result.
    fn record(&self, mut cmd: Command) -> io::Result<i32> {
        let looked = self.began.elapsed().as_millis() as u64;
        let before = self.package(!self.fixed(&self.cwd));
        let empty = fs::read_dir(&self.out).is_ok_and(|mut d| d.next().is_none());
        // Same clock as the files it is compared with.
        let start = tempfile::tempfile()
            .and_then(|f| f.metadata())
            .map(|m| (m.mtime(), m.mtime_nsec()));
        let ran = Instant::now();
        let (status, out, err) = run_streaming(&mut cmd)?;
        let ran = ran.elapsed().as_millis() as u64;
        if !status.success() {
            return propagate(status);
        }
        let own = Instant::now();
        let ready = (|| {
            // Files of an earlier run would be stored under the present inputs.
            ensure!(empty, "OUT_DIR was not empty");
            self.collect(&out, start?, &before?)
        })();
        let own = looked + own.elapsed().as_millis() as u64;
        let (key, list, dir) = match ready {
            Ok(r) => r,
            Err(e) => {
                note(
                    json!({"phase":"script_local","package":self.label,"run_ms":ran,
                    "own_ms":own,"reason":format!("{e:#}")}),
                );
                return Ok(0);
            }
        };
        // Cargo need not wait for the upload; `dir` has a copy of OUT_DIR.
        let dir = dir.keep();
        if !background() {
            return Ok(0);
        }
        let sent = Instant::now();
        let (out, err) = (self.places.name(&out), self.places.name(&err));
        let done = (|| {
            let mut list = list;
            // A compiler that the script started hashes the directory it runs in into
            // crate metadata, where no search finds it.
            self.places.named_in(self.cwd.as_os_str(), &mut list.bound);
            each_file(&fs::read(dir.join(ARCHIVE))?, |b| {
                self.places.search(b, &mut list.bound)
            })?;
            for text in [&out, &err] {
                self.places.search(text, &mut list.bound);
            }
            note(json!({"phase":"script_bound","package":self.label,"bound":list.bound}));
            let key = self.places.bind(&key, &list.bound)?;
            self.upload(&key, &list, &dir, (&out, &err))
        })();
        let _ = fs::remove_dir_all(dir);
        let sent = sent.elapsed().as_millis() as u64;
        note(match done {
            Ok(()) => json!({"phase":"script_published","package":self.label,"key":key.hash,
                "run_ms":ran,"own_ms":own,"upload_ms":sent}),
            Err(e) => json!({"phase":"script_local","package":self.label,"run_ms":ran,
                "own_ms":own,"reason":format!("{e:#}")}),
        });
        unsafe { libc::_exit(0) }
    }
    /// The key of the run that just ended, what it declared, and a packed OUT_DIR.
    fn collect(
        &self,
        out: &[u8],
        start: (i64, i64),
        before: &[Found],
    ) -> Result<(Blob, Declared, tempfile::TempDir)> {
        let list = declared(&self.places.name(out));
        if let Some(p) = self.elsewhere(out) {
            bail!("it names its own file outside OUT_DIR: {}", p.display());
        }
        // Read the inputs before looking for changes, so that none is missed.
        let key = self.key(&list)?;
        // Stored results only bring back OUT_DIR. A file written into the
        // package would be missing, and an input written meanwhile may not be what was read.
        // Writing the same contents again is harmless.
        let mut now = self.package(false)?;
        let gone = before
            .iter()
            .find(|b| !now.iter().any(|f| f.path == b.path));
        ensure!(gone.is_none(), "a file of the package went away");
        for p in &list.files {
            let p = self.cwd.join(self.places.real_path(p));
            if !p.starts_with(&self.out) && p.exists() {
                let walk = Walk {
                    read: false,
                    ..DECLARED
                };
                self.tree(&p, walk, &mut Vec::new(), &mut now)?;
            }
        }
        for f in now.iter().filter(|f| f.time.is_some_and(|t| t >= start)) {
            let same = before.iter().any(|b| {
                b.path == f.path && b.contents.is_some() && b.contents == digest(&f.path).ok()
            });
            ensure!(same, "written during the run: {}", f.path.display());
        }
        ensure!(self.select()? == self.selector, "an input changed");
        let t = tempfile::tempdir()?;
        pack(&self.out, &t.path().join(ARCHIVE))?;
        Ok((key, list, t))
    }
    /// A path the script told Cargo about that a replay would not bring back: inside
    /// the target directory, but neither in OUT_DIR nor where another script told
    /// this one to look.
    fn elsewhere(&self, stdout: &[u8]) -> Option<PathBuf> {
        let real = |p: &Path| p.canonicalize().ok();
        let marked = self
            .out
            .ancestors()
            .find(|d| d.join("CACHEDIR.TAG").exists());
        let target = real(marked.or_else(|| self.profile()?.parent())?)?;
        let mut fine = vec![real(&self.out)?];
        for (_, v) in env::vars_os().filter(|(k, _)| k.as_bytes().starts_with(b"DEP_")) {
            for p in paths(&v).iter().filter_map(|p| real(p)) {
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
            .filter_map(|w| real(&self.cwd.join(w)))
            .find(|p| {
                *p != target && p.starts_with(&target) && !fine.iter().any(|f| p.starts_with(f))
            })
    }
    fn upload(
        &self,
        key: &Blob,
        list: &Declared,
        dir: &Path,
        streams: (&[u8], &[u8]),
    ) -> Result<()> {
        let rt = runtime()?;
        for (tier, url) in &stores() {
            rt.block_on(async {
                let db = open(url).await?;
                within(TRANSFER, self.publish(&db, key, list, dir, streams)).await
            })
            .inspect_err(|e| store_failed(tier, &self.label, e))?;
        }
        Ok(())
    }
    /// Publish the result before the list that leads to it. `dir` holds the archive.
    async fn publish(
        &self,
        db: &Backend,
        key: &Blob,
        list: &Declared,
        dir: &Path,
        (out, err): (&[u8], &[u8]),
    ) -> Result<()> {
        db.publish(&key.hash, &[ARCHIVE.into()], dir, out, err, None)
            .await?;
        let p = dir.join(LIST);
        fs::write(&p, serde_json::to_vec(list)?)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(MODE))?;
        db.publish(&self.selector.hash, &[LIST.into()], dir, &[], &[], None)
            .await?;
        Ok(())
    }
}
#[derive(Serialize)]
struct Found {
    #[serde(skip)]
    path: PathBuf,
    named: PathBuf,
    mode: u32,
    contents: Option<Blob>,
    /// For comparing with the start of a run; not part of any key.
    #[serde(skip)]
    time: Option<(i64, i64)>,
}
#[derive(Clone, Copy)]
struct Walk {
    /// Leave out what Cargo does not count as files of this package.
    package: bool,
    read: bool,
}
const DECLARED: Walk = Walk {
    package: false,
    read: true,
};
fn newest(m: &fs::Metadata) -> (i64, i64) {
    (m.mtime(), m.mtime_nsec()).max((m.ctime(), m.ctime_nsec()))
}
fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}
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
        bound: Bound::new(),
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
/// Variables Cargo sets for scripts, and those compilers and pkg-config read.
fn relevant(k: &str) -> bool {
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
        || k.ends_with("CPATH")
        || k.ends_with("_INCLUDE_PATH")
        || c_tool(k)
}
/// CC, HOST_CC, CC_x86_64_unknown_linux_gnu, TARGET_CFLAGS and so on.
fn c_tool(k: &str) -> bool {
    let k = k
        .strip_prefix("HOST_")
        .or_else(|| k.strip_prefix("TARGET_"))
        .unwrap_or(k);
    [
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
    ]
    .iter()
    .any(|t| {
        k.strip_prefix(t)
            .is_some_and(|r| r.is_empty() || r.starts_with('_'))
    })
}
/// The tools a script is likely to start, as this machine provides them: the usual
/// names on PATH, those named by variables, and the list of installed packages,
/// which stands for headers, libraries and the parts behind a compiler driver.
fn tools() -> Result<BTreeMap<PathBuf, Blob>> {
    let mut names: BTreeSet<OsString> = [
        "cc",
        "c++",
        "gcc",
        "g++",
        "clang",
        "clang++",
        "as",
        "ld",
        "ar",
        "ranlib",
        "nasm",
        "pkg-config",
        "cmake",
        "make",
        "ninja",
        "perl",
        "python3",
        "protoc",
    ]
    .iter()
    .map(Into::into)
    .collect();
    let mut files: BTreeSet<PathBuf> = [
        "/var/lib/dpkg/status",
        "/lib/apk/db/installed",
        "/var/lib/rpm/rpmdb.sqlite",
        "/usr/lib/sysimage/rpm/rpmdb.sqlite",
    ]
    .iter()
    .map(Into::into)
    .collect();
    for (k, v) in env::vars_os() {
        let Some(k) = k.to_str().filter(|k| c_tool(k)) else {
            continue;
        };
        if k.contains("PKG_CONFIG") && (k.contains("PATH") || k.contains("LIBDIR")) {
            for d in env::split_paths(&v) {
                for e in fs::read_dir(d).into_iter().flatten().flatten() {
                    files.insert(e.path());
                }
            }
        } else if !k.contains("FLAGS") {
            names.extend(v.to_string_lossy().split_whitespace().map(Into::into));
        }
    }
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<_> = env::split_paths(&path).collect();
    for n in names {
        // A name with a slash ignores the directory it is joined to.
        files.extend(dirs.iter().map(|d| d.join(&n)).find(|p| p.is_file()));
    }
    files
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let b = digest(&p)?;
            Ok((p, b))
        })
        .collect()
}

// ---- OUT_DIR as one file: a JSON line, then the contents in that order ----

#[derive(Serialize, Deserialize)]
enum Entry {
    Dir(PathBuf, u32),
    File(PathBuf, u32, u64, (u64, u32)),
    Link(PathBuf, PathBuf),
    /// Another name of a file listed before.
    Same(PathBuf, PathBuf),
}
fn pack(dir: &Path, to: &Path) -> Result<()> {
    fn walk(
        root: &Path,
        at: &Path,
        seen: &mut BTreeMap<(u64, u64), PathBuf>,
        list: &mut Vec<Entry>,
    ) -> Result<()> {
        let mut names: Vec<_> = fs::read_dir(root.join(at))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for n in names {
            let (rel, p) = (at.join(&n), root.join(at).join(&n));
            let m = p.symlink_metadata()?;
            let mode = m.mode() & 0o7777;
            if m.is_dir() {
                list.push(Entry::Dir(rel.clone(), mode));
                walk(root, &rel, seen, list)?;
            } else if m.is_symlink() {
                list.push(Entry::Link(rel, fs::read_link(p)?));
            } else if m.is_file() {
                if let Some(first) = seen.get(&(m.dev(), m.ino())) {
                    list.push(Entry::Same(rel, first.clone()));
                    continue;
                }
                seen.insert((m.dev(), m.ino()), rel.clone());
                let t = m.modified()?.duration_since(UNIX_EPOCH)?;
                list.push(Entry::File(
                    rel,
                    mode,
                    m.len(),
                    (t.as_secs(), t.subsec_nanos()),
                ));
            } else {
                bail!("OUT_DIR holds a special file: {}", p.display());
            }
        }
        Ok(())
    }
    let mut list = Vec::new();
    walk(dir, Path::new(""), &mut BTreeMap::new(), &mut list)?;
    let f = File::create(to)?;
    f.set_permissions(fs::Permissions::from_mode(MODE))?;
    let mut w = BufWriter::new(f);
    serde_json::to_writer(&mut w, &list)?;
    w.write_all(b"\n")?;
    for e in &list {
        if let Entry::File(p, _, size, _) = e {
            let n = io::copy(&mut File::open(dir.join(p))?, &mut w)?;
            ensure!(n == *size, "OUT_DIR is still being written");
        }
    }
    w.flush()?;
    Ok(())
}
/// The list of an archive, which names link targets, and then the contents of each file.
fn each_file(archive: &[u8], mut f: impl FnMut(&[u8])) -> Result<()> {
    let end = archive.iter().position(|b| *b == b'\n').context("list")?;
    let (list, mut rest) = archive.split_at(end + 1);
    f(list);
    for e in serde_json::from_slice::<Vec<Entry>>(list)? {
        if let Entry::File(_, _, size, _) = e {
            let (file, more) = rest.split_at_checked(size as usize).context("damaged")?;
            f(file);
            rest = more;
        }
    }
    Ok(())
}
fn unpack(from: &Path, dir: &Path) -> Result<()> {
    let mut r = BufReader::new(File::open(from)?);
    let mut line = Vec::new();
    r.read_until(b'\n', &mut line)?;
    let list: Vec<Entry> = serde_json::from_slice(&line)?;
    let at = |p: &Path| -> Result<PathBuf> {
        ensure!(
            p.components().all(|c| matches!(c, Component::Normal(_))),
            "damaged entry"
        );
        Ok(dir.join(p))
    };
    let mode = fs::Permissions::from_mode;
    for e in &list {
        match e {
            Entry::Dir(p, _) => fs::create_dir(at(p)?)?,
            Entry::Link(p, to) => symlink(to, at(p)?)?,
            Entry::Same(p, first) => fs::hard_link(at(first)?, at(p)?)?,
            Entry::File(p, m, size, (s, ns)) => {
                let mut f = File::create_new(at(p)?)?;
                let n = io::copy(&mut (&mut r).take(*size), &mut f)?;
                ensure!(n == *size, "damaged entry");
                f.set_permissions(mode(*m))?;
                f.set_modified(UNIX_EPOCH + Duration::new(*s, *ns))?;
            }
        }
    }
    // Last, because a directory may be read-only.
    for e in list.iter().rev() {
        if let Entry::Dir(p, m) = e {
            fs::set_permissions(at(p)?, mode(*m))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_keeps_modes_links_and_times() -> Result<()> {
        let t = tempfile::tempdir()?;
        let (a, b, file) = (t.path().join("a"), t.path().join("b"), t.path().join("f"));
        fs::create_dir_all(a.join("d/empty"))?;
        fs::write(a.join("d/x"), "one\ntwo")?;
        fs::set_permissions(a.join("d/x"), fs::Permissions::from_mode(0o751))?;
        File::open(a.join("d/x"))?.set_modified(UNIX_EPOCH + Duration::new(1_000_000, 5))?;
        fs::write(a.join("none"), "")?;
        fs::hard_link(a.join("d/x"), a.join("same"))?;
        symlink("d/missing", a.join("link"))?;
        fs::set_permissions(a.join("d"), fs::Permissions::from_mode(0o555))?;
        pack(&a, &file)?;
        fs::create_dir(&b)?;
        unpack(&file, &b)?;
        let m = fs::metadata(b.join("d/x"))?;
        assert_eq!(
            (m.mode() & 0o7777, m.mtime(), m.nlink()),
            (0o751, 1_000_000, 2)
        );
        assert_eq!(fs::read(b.join("same"))?, b"one\ntwo");
        assert_eq!(fs::read_link(b.join("link"))?, Path::new("d/missing"));
        assert_eq!(fs::metadata(b.join("d"))?.mode() & 0o7777, 0o555);
        assert!(b.join("d/empty").is_dir() && b.join("none").is_file());
        for d in [a, b] {
            fs::set_permissions(d.join("d"), fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }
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
