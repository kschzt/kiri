//! Combined runner mode, used directly as RUSTC_WRAPPER: restore ordinary
//! libraries, keep incremental state for the test harnesses of the packages the
//! user asked for, and exec rustc with untouched arguments for everything else. See docs/runner-rollout.md.
use super::dep;
use super::{
    completion::{self, Completion},
    editable::installed_event as note,
    incremental_local,
    places::{Bound, Places},
    rust_inputs, script_runs, tool_cache,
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
    io::{self, BufRead, BufReader, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[path = "host_link.rs"]
mod host_link;

const MODE: &str = "KIRI_RUNNER_MODE";
const OPT0: &str = "KIRI_HARNESS_OPT0";
pub(super) const LOOKUP: Duration = Duration::from_secs(3);
pub(super) const TRANSFER: Duration = Duration::from_secs(300);

/// None: variable absent, so the older entry points apply. Any value other than
/// `combined` is off and must behave exactly like running rustc.
pub(super) fn mode() -> Option<bool> {
    let v = env::var_os(MODE)?;
    if v != "combined" && v != "off" && !v.is_empty() {
        say("unknown KIRI_RUNNER_MODE; running plain rustc");
    }
    Some(v == "combined")
}
/// A marker shared by every compiler that one Cargo process starts.
fn once_per_cargo(what: &str) -> Option<PathBuf> {
    // Kept, because a background upload soon has another parent.
    static CARGO: OnceLock<Option<String>> = OnceLock::new();
    let cargo = CARGO.get_or_init(|| {
        let parent = unsafe { libc::getppid() };
        let stat = fs::read_to_string(format!("/proc/{parent}/stat")).ok()?;
        let started = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
        Some(format!("{parent}-{started}"))
    });
    Some(memo_dir()?.join(format!("{what}-{}", cargo.as_ref()?)))
}
fn say(reason: &str) {
    // Cargo hides what its version and configuration probes print.
    if env::args_os().any(|a| a == "--out-dir")
        && once_per_cargo("said").is_some_and(|p| File::create_new(p).is_ok())
    {
        eprintln!("kiri: {reason}");
    }
}

pub(super) fn run(tool: OsString, raw: Vec<OsString>) -> io::Result<i32> {
    if let Some(program) = script_runs::program(&raw) {
        super::editable::occurrence(&tool, &raw);
        let (mut outcome, mut plain) = (Completion::Ready, None);
        let attempt = library(&tool, &raw, &mut outcome);
        let done = outcome.finish(attempt, || {
            plain = Some(script_runs::compile(&tool, &raw, &program));
            io::Error::other("compiled without a store")
        });
        if let Some(done) = plain {
            return done;
        }
        if matches!(done, Ok(0)) {
            script_runs::place(&tool, &raw, &program);
        }
        return done;
    }
    let stock = || Command::new(&tool).args(&raw).exec();
    // Cargo starts a workspace wrapper as `tool` with rustc as its first argument.
    if !raw.first().is_some_and(|a| a.as_bytes().starts_with(b"-")) {
        return Err(stock());
    }
    super::editable::occurrence(&tool, &raw);
    if let Some(depfile) = selected(&raw) {
        return harness(&tool, &raw, &depfile);
    }
    let mut outcome = Completion::Ready;
    let attempt = library(&tool, &raw, &mut outcome);
    outcome.finish(attempt, stock)
}

// ---- test harnesses ----

pub(super) fn operand<'a>(a: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
    a.windows(2)
        .find(|v| v[0] == flag)
        .map(|v| v[1].as_os_str())
}
/// Every codegen option as (index, prefix, option).
fn codegen(a: &[OsString]) -> Vec<(usize, &'static str, &str)> {
    (0..a.len())
        .filter_map(|i| {
            let v = a[i].to_str()?;
            if i > 0 && (a[i - 1] == "-C" || a[i - 1] == "--codegen") {
                Some((i, "", v))
            } else if let Some(o) = v.strip_prefix("--codegen=") {
                Some((i, "--codegen=", o))
            } else {
                v.strip_prefix("-C")
                    .filter(|o| !o.is_empty())
                    .map(|o| (i, "-C", o))
            }
        })
        .collect()
}
/// A test harness of a package named by this Cargo command: Cargo marks those
/// packages with CARGO_PRIMARY_PACKAGE and passes `--test`. Returns its depfile.
fn selected(a: &[OsString]) -> Option<PathBuf> {
    env::var_os("CARGO_PRIMARY_PACKAGE")?;
    let options = codegen(a);
    let supported = a.iter().any(|v| v == "--test")
        && !a.iter().any(|v| v.as_bytes().starts_with(b"@"))
        && a.iter().any(|v| v == "--emit=dep-info,link")
        // rustc refuses LTO together with incremental compilation.
        && !options
            .iter()
            .any(|(_, _, o)| *o == "lto" || (o.starts_with("lto=") && *o != "lto=off"));
    if !supported {
        return None;
    }
    let suffix = options
        .iter()
        .find_map(|(_, _, o)| o.strip_prefix("extra-filename="))?;
    let mut file = operand(a, "--crate-name")?.to_owned();
    file.push(suffix);
    file.push(".d");
    let out = env::current_dir().ok()?.join(operand(a, "--out-dir")?);
    Some(out.join(file))
}
fn opt0(a: &mut [OsString]) {
    for v in a.iter_mut() {
        if v == "-O" {
            *v = "-Copt-level=0".into();
        }
    }
    let levels: Vec<_> = codegen(a)
        .into_iter()
        .filter(|(_, _, o)| o.starts_with("opt-level="))
        .map(|(i, prefix, _)| (i, format!("{prefix}opt-level=0")))
        .collect();
    for (i, v) in levels {
        a[i] = v.into();
    }
}
/// Make Cargo compare our settings with those of the previous build. Without this
/// a retained target would treat a harness built under the other setting as fresh.
fn record_settings(depfile: &Path) -> io::Result<()> {
    let mut lines = b"\n".to_vec();
    for k in [MODE, OPT0] {
        lines.extend(b"# env-dep:");
        lines.extend(k.as_bytes());
        if let Some(v) = env::var_os(k) {
            lines.push(b'=');
            for b in v.as_bytes() {
                match b {
                    b'\\' => lines.extend(b"\\\\"),
                    b'\n' => lines.extend(b"\\n"),
                    b'\r' => lines.extend(b"\\r"),
                    b => lines.push(*b),
                }
            }
        }
        lines.push(b'\n');
    }
    fs::OpenOptions::new()
        .append(true)
        .open(depfile)?
        .write_all(&lines)
}
fn harness(tool: &OsStr, raw: &[OsString], depfile: &Path) -> io::Result<i32> {
    let mut args = raw.to_vec();
    let fast = env::var_os(OPT0).is_some_and(|v| v == "1");
    if fast {
        opt0(&mut args);
    }
    let stock = || {
        let mut c = Command::new(tool);
        c.args(&args);
        c
    };
    let root = env::var_os("KIRI_INCREMENTAL_ROOT").filter(|v| !v.is_empty());
    let prepared = root.as_ref().and_then(|root| {
        let mut args = args.clone();
        if !incremental_local::requested(&args) {
            // prepare() replaces this value.
            args.push("-Cincremental=state".into());
        }
        let _ = fs::create_dir_all(root);
        incremental_local::prepare(tool, &args)
            .map_err(|e| {
                say(&format!("incremental state unavailable: {e}"));
                note(json!({"phase":"incremental_local_fallback","reason":"state_unavailable","published":false}))
            })
            .ok()
    });
    let event = |state: Option<&str>| {
        note(json!({"phase":"selected_harness","opt0":fast,"state_key":state,"published":false}))
    };
    let status = match prepared {
        None => {
            event(None);
            stock().status()?
        }
        Some((mut cmd, _lock, key)) => {
            let dir = PathBuf::from(root.unwrap()).join(&key.hash);
            // rustc cannot see that a file read by the assembler changed, and would
            // reuse the old object. The marker only saves the first of two compiles:
            // the check below runs either way.
            let marker = dir.join(".kiri.plain");
            let plain = marker.exists();
            event((!plain).then_some(&key.hash));
            let mut status = if plain { stock() } else { cmd }.status()?;
            if status.success() {
                match harness_sources(depfile) {
                    Ok(()) if plain => {
                        let _ = fs::remove_file(&marker);
                    }
                    Ok(()) => (),
                    Err(e) if !plain => {
                        note(json!({"phase":"harness_without_state","reason":format!("{e:#}")}));
                        let _ = clear(&dir).and_then(|()| File::create(&marker));
                        // The first compile has already shown the same diagnostics.
                        let o = stock().output()?;
                        if !o.status.success() {
                            io::stdout().write_all(&o.stdout)?;
                            io::stderr().write_all(&o.stderr)?;
                        }
                        status = o.status;
                    }
                    Err(_) => (),
                }
            }
            status
        }
    };
    if status.success() {
        if let Err(e) = record_settings(depfile) {
            eprintln!("kiri: cannot update {}: {e}", depfile.display());
            return Ok(1);
        }
    }
    completion::propagate(status)
}

/// Remove rustc's session directories; the lock file stays.
fn clear(state: &Path) -> io::Result<()> {
    for e in fs::read_dir(state)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            fs::remove_dir_all(e.path())?;
        }
    }
    Ok(())
}
/// Fails if the harness's own sources name files that rustc does not report.
fn harness_sources(depfile: &Path) -> Result<()> {
    let cwd = env::current_dir()?;
    for p in dep::parse(&fs::read(depfile)?)?.files {
        unreported(&fs::read(cwd.join(p))?)?;
    }
    Ok(())
}

// ---- ordinary libraries ----

struct Unit {
    name: String,
    source: PathBuf,
    cwd: PathBuf,
    out: PathBuf,
    /// Where the finished files are read for publishing.
    upload: PathBuf,
    slots: Vec<String>,
    externs: Vec<(String, PathBuf)>,
    dependency: Vec<PathBuf>,
    search: Vec<(String, PathBuf)>,
    /// A proc macro or a program: the linker's inputs belong in the key too.
    links: bool,
    places: Places,
}
impl Unit {
    /// Where dependencies are. Newer Cargo lists only indirect ones for searching.
    fn library_dirs(&self) -> impl Iterator<Item = &Path> {
        let direct = self.externs.iter().filter_map(|(_, p)| p.parent());
        self.dependency.iter().map(PathBuf::as_path).chain(direct)
    }
}
/// Options that neither read files nor add outputs. The full argument list is in
/// the key, so this only has to reject options whose effect is not bound there.
fn known_codegen(o: &str) -> bool {
    let (k, v) = o.split_once('=').unwrap_or((o, ""));
    match k {
        "metadata"
        | "extra-filename"
        | "opt-level"
        | "embed-bitcode"
        | "debug-assertions"
        | "overflow-checks"
        | "strip"
        | "debuginfo"
        | "codegen-units"
        | "panic"
        | "force-frame-pointers"
        | "force-unwind-tables"
        | "relocation-model"
        | "code-model"
        | "symbol-mangling-version"
        | "target-feature"
        | "dwarf-version"
        | "instrument-coverage"
        | "inline-threshold"
        | "no-prepopulate-passes"
        | "no-redzone"
        | "no-vectorize-loops"
        | "no-vectorize-slp"
        | "prefer-dynamic"
        | "relro-level"
        | "rpath"
        | "lto"
        | "linker-plugin-lto"
        | "linker-flavor"
        | "link-self-contained"
        | "link-dead-code"
        | "default-linker-libraries"
        | "linker"
        | "link-arg"
        | "link-args" => true,
        "target-cpu" => v != "native",
        // Other values add output files.
        "split-debuginfo" => v == "off",
        _ => false,
    }
}
fn parse(raw: &[OsString]) -> Option<Unit> {
    let a: Vec<String> = raw
        .iter()
        .map(|v| v.to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    if a.iter().any(|v| v.starts_with('@')) {
        return None;
    }
    let cwd = env::current_dir().ok()?;
    let (mut name, mut out, mut source, mut suffix) = (None, None, None, None);
    let (mut kind, mut emit) = (None, None);
    let mut it = a.iter().map(String::as_str);
    while let Some(w) = it.next() {
        match w {
            "--crate-name" if name.is_none() => name = Some(it.next()?.to_owned()),
            "--out-dir" if out.is_none() => out = Some(cwd.join(it.next()?)),
            "--crate-type" if kind.is_none() => kind = Some(it.next()?),
            "--emit=dep-info,metadata,link" | "--emit=dep-info,link" => emit = Some(w),
            "-l" => {
                if it.next()?.contains("verbatim") {
                    return None;
                }
            }
            "--check-cfg"
            | "--cfg"
            | "--extern"
            | "-L"
            | "--cap-lints"
            | "--allow"
            | "--warn"
            | "--deny"
            | "--forbid"
            | "--force-warn"
            | "-A"
            | "-W"
            | "-D"
            | "-F"
            | "--remap-path-prefix" => {
                it.next()?;
            }
            "-C" => {
                let o = it.next()?;
                if !known_codegen(o) {
                    return None;
                }
                if let Some(s) = o.strip_prefix("extra-filename=") {
                    suffix = Some(s.to_owned());
                }
            }
            "-g" | "-O" => {}
            w if w.starts_with("-Zthreads=") => {}
            w if w.starts_with("-l") && !w.contains("verbatim") => {}
            w if rust_inputs::json_messages(w) => {}
            w if w.starts_with("-C") && known_codegen(&w[2..]) => {}
            w if [
                "--edition=",
                "--error-format=",
                "--diagnostic-width=",
                "--cap-lints=",
                "--allow=",
                "--warn=",
                "--deny=",
                "--forbid=",
                "--force-warn=",
                "--remap-path-prefix=",
                "--remap-path-scope=",
                "--cfg=",
                "--check-cfg=",
                "--extern=",
                "-L",
                "-A",
                "-W",
                "-D",
                "-F",
            ]
            .iter()
            .any(|p| w.starts_with(p)) => {}
            w if source.is_none() && !w.starts_with('-') && w.ends_with(".rs") => {
                source = Some(cwd.join(w))
            }
            _ => return None,
        }
    }
    let links = match (kind?, emit?) {
        ("lib" | "rlib", "--emit=dep-info,metadata,link") => false,
        ("proc-macro" | "bin", "--emit=dep-info,link") => true,
        _ => return None,
    };
    let mut a = a.clone();
    // The toolchain's own crate, named without a path.
    if let Some(i) = a.windows(2).position(|v| v == ["--extern", "proc_macro"]) {
        a.drain(i..i + 2);
    }
    let ops = rust_inputs::every_operand(&a).ok()?;
    // Newer Cargo gives every build script its own directory and no suffix.
    let (name, suffix) = (name?, suffix.unwrap_or_default());
    let stem = format!("{name}{suffix}");
    let place = out.clone()?;
    Some(Unit {
        source: source?,
        upload: out.clone()?,
        out: out?,
        slots: match kind? {
            "proc-macro" => vec![format!("{stem}.d"), format!("lib{stem}.so")],
            "bin" => vec![format!("{stem}.d"), stem],
            _ => vec![
                format!("{stem}.d"),
                format!("lib{stem}.rmeta"),
                format!("lib{stem}.rlib"),
            ],
        },
        links,
        externs: ops.externs,
        dependency: ops.dependency.into_iter().map(|p| cwd.join(p)).collect(),
        search: ops
            .scopes
            .into_iter()
            .filter(|(k, _)| k != "dependency")
            .map(|(k, p)| (k, cwd.join(p)))
            .collect(),
        name,
        places: Places::new(&place, &cwd, None),
        cwd,
    })
}

/// Digests of large files, remembered between wrapper processes by full stat
/// identity. Losing this directory only costs hashing time.
fn memo_dir() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let d = env::temp_dir().join(format!("kiri-runner-{uid}"));
    fs::create_dir_all(&d).ok()?;
    Some(d)
}
fn remembered(
    key: &impl Serialize,
    settled: bool,
    make: impl FnOnce() -> Result<Blob>,
) -> Result<Blob> {
    let slot = match memo_dir() {
        Some(d) if settled => Some((d.join(Blob::of(key)?.hash), d)),
        _ => None,
    };
    if let Some(b) = slot
        .as_ref()
        .and_then(|(p, _)| fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Blob>(&b).ok())
        .filter(|b| b.validate().is_ok())
    {
        return Ok(b);
    }
    let b = make()?;
    if let Some((p, d)) = slot {
        let _ = (|| -> Result<()> {
            let mut t = tempfile::NamedTempFile::new_in(d)?;
            t.write_all(&serde_json::to_vec(&b)?)?;
            t.persist(p)?;
            Ok(())
        })();
    }
    Ok(b)
}
/// A stat identity only proves unchanged contents once the clock has moved on.
fn settled(m: &fs::Metadata) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|n| n.as_secs() as i64 > m.ctime() + 1)
}
pub(super) fn digest(p: &Path) -> Result<Blob> {
    let f = File::open(p)?;
    let m = f.metadata()?;
    ensure!(m.is_file(), "input is not a regular file");
    let stamp = tool_cache::stamp(&m);
    let read = || -> Result<Blob> {
        let b = Blob::read(&f)?;
        let now = f.metadata()?;
        // Not ctime: hard links to finished files come and go all the time.
        ensure!(
            (now.len(), now.mtime(), now.mtime_nsec()) == (m.len(), m.mtime(), m.mtime_nsec()),
            "input changed while reading"
        );
        Ok(b)
    };
    if m.len() < 64 << 10 {
        return read();
    }
    remembered(&("file/1", p, stamp), settled(&m), read)
}

/// `tool` may be rustc or anything that starts it, such as a script or a version
/// proxy, so the identity has three parts: the file executed, what it reports as
/// its configuration, and the contents of the toolchain it leads to.
pub(super) fn compiler(tool: &OsStr) -> Result<(PathBuf, Blob)> {
    let front = digest(&incremental_local::executable(tool)?)?;
    let o = Command::new(tool)
        .args(["--crate-name", "___", "--print=sysroot", "--print=cfg"])
        .stdin(Stdio::null())
        .output()?;
    ensure!(o.status.success(), "cannot query the compiler");
    let end = o.stdout.iter().position(|b| *b == b'\n');
    let (sys, cfg) = o.stdout.split_at(end.context("sysroot")?);
    let sys = PathBuf::from(OsString::from_vec(sys.to_vec()));
    let mut dirs = vec![sys.join("lib")];
    for e in fs::read_dir(sys.join("lib/rustlib"))? {
        let d = e?.path().join("lib");
        if d.is_dir() {
            dirs.push(d);
        }
    }
    let mut files = BTreeMap::new();
    let rustc = sys.join("bin/rustc");
    files.insert(rustc.clone(), fs::metadata(rustc)?);
    for d in dirs {
        for e in fs::read_dir(d)? {
            let p = e?.path();
            let m = fs::metadata(&p)?;
            if m.is_file() {
                files.insert(p, m);
            }
        }
    }
    // With rust-src installed, library spans point at real files.
    let sources = sys.join("lib/rustlib/src/rust/library").is_dir();
    let old = files.values().all(settled);
    let stamps: Vec<_> = files
        .iter()
        .map(|(p, m)| (p, tool_cache::stamp(m)))
        .collect();
    let id = remembered(&("compiler/2", &stamps, sources), old, || {
        let all: Vec<_> = files
            .keys()
            .map(|p| Ok((p.strip_prefix(&sys)?, digest(p)?)))
            .collect::<Result<_>>()?;
        Blob::of(&("compiler/1", all, sources))
    })?;
    let id = Blob::of(&("compiler/3", front, cfg, id))?;
    Ok((sys, id))
}
/// Everything known before reading the input list, which it locates.
fn selector(u: &Unit, raw: &[OsString], compiler: &Blob) -> Result<Blob> {
    // Variables rustc itself reads. Source-level env!() reads are listed in the
    // depfile and bound by value; product() adds those a proc macro commonly reads.
    let mut vars: Vec<_> = env::vars_os()
        .filter(|(k, _)| k.as_bytes().starts_with(b"RUSTC_") && !k.as_bytes().ends_with(b"WRAPPER"))
        .map(|(k, v)| (k, u.places.name_os(v)))
        .collect();
    vars.sort();
    // The width of the terminal only changes how messages are wrapped.
    let args: Vec<_> = raw
        .iter()
        .filter(|a| !a.as_bytes().starts_with(b"--diagnostic-width="))
        .map(|a| u.places.name_os(a))
        .collect();
    Blob::of(&(
        "kiri/runner-library/selector/4",
        compiler,
        args,
        // Branches differ in which files they have; each gets its own input list.
        digest(&u.source)?,
        u.places.name_path(&u.cwd),
        vars,
    ))
}
/// Which inputs one successful compile read. Contents are never taken from here.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    files: BTreeSet<PathBuf>,
    env: BTreeSet<String>,
    /// Loaded proc macros, also those reached through a dependency.
    macros: BTreeSet<PathBuf>,
    /// What the linker read.
    linked: BTreeSet<PathBuf>,
}
impl Inputs {
    fn each(&self, f: impl Fn(&Path) -> PathBuf) -> Self {
        let all = |s: &BTreeSet<PathBuf>| s.iter().map(|p| f(p)).collect();
        Self {
            files: all(&self.files),
            env: self.env.clone(),
            macros: all(&self.macros),
            linked: all(&self.linked),
        }
    }
}
/// What is stored under the selector: input names, with symbols for the places,
/// and the places that the result belongs to.
#[derive(Serialize, Deserialize)]
struct Listed {
    inputs: Inputs,
    bound: Bound,
}
/// What a macro may read without reporting it: the files of the package being
/// compiled, and the files and variables its build script told Cargo to watch.
fn macro_inputs(source: &Path) -> Result<(BTreeSet<PathBuf>, BTreeSet<String>)> {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").context("manifest directory")?);
    let script = env::var_os("OUT_DIR").and_then(|d| {
        let dir = Path::new(&d).parent()?;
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
    // These only matter to a target that is in them, such as an example.
    for dir in ASIDE.map(|d| root.join(d)) {
        if env::current_dir()?.join(source).starts_with(&dir) {
            walk(dir, true, &mut files)?;
        }
    }
    let vars = declared("rerun-if-env-changed").into_iter().map(Into::into);
    Ok((files, vars.collect()))
}
const ASIDE: [&str; 3] = ["tests", "benches", "examples"];
type Listing = BTreeMap<PathBuf, Option<(u64, u64)>>;
/// The same files, each with the inode it is now, so that a deleted file, a renamed
/// directory or a retargeted link shows although no remaining file is newer.
fn listing(source: &Path) -> Listing {
    let files = macro_inputs(source).map(|v| v.0).unwrap_or_default();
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
fn libraries(kind: &str, dir: &Path) -> Result<Option<BTreeMap<PathBuf, Blob>>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        v => v?,
    };
    let mut found = BTreeMap::new();
    for e in entries {
        let p = e?.path();
        // The library named `sub/x` is DIR/libsub/x.a.
        if p.is_dir() && p.file_name().unwrap().as_bytes().starts_with(b"lib") {
            found.extend(libraries(kind, &p)?.unwrap_or_default());
        }
        let ext = p.extension().and_then(OsStr::to_str).unwrap_or("");
        if !(matches!(ext, "a" | "o" | "lib")
            || (kind != "native" && matches!(ext, "rlib" | "rmeta" | "so")))
            || !p.is_file()
        {
            continue;
        }
        let b = digest(&p)?;
        found.insert(p, b);
    }
    Ok(Some(found))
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
fn product(u: &Unit, selector: &Blob, inputs: &Inputs) -> Result<Blob> {
    let name = |p: &Path| u.places.name_path(p);
    ensure!(inputs.files.contains(&u.source), "wrong input list");
    let files = inputs
        .files
        .iter()
        .map(|p| {
            let other = other_module(p).is_some_and(|p| p.exists());
            Ok((name(p), digest(p)?, other))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut names = inputs.env.clone();
    let mut extra = Vec::new();
    if !inputs.macros.is_empty() {
        let (read, vars) = macro_inputs(&u.source)?;
        for p in read.into_iter().chain(inputs.macros.clone()) {
            let b = p.is_file().then(|| digest(&p)).transpose()?;
            let dir = p.is_dir().then(|| p.canonicalize()).transpose()?;
            extra.push((name(&p), b, dir.map(|d| name(&d))));
        }
        names.extend(vars);
        names.extend(
            env::vars_os()
                .filter_map(|(k, _)| k.into_string().ok())
                .filter(|k| package_variable(k)),
        );
    }
    let vars: Vec<_> = names
        .iter()
        .map(|k| (k, env::var_os(k).map(|v| u.places.name_os(v))))
        .collect();
    // An extern's metadata carries the hashes of everything below it.
    let externs = u
        .externs
        .iter()
        .map(|(n, p)| Ok((n, name(p), digest(p)?)))
        .collect::<Result<Vec<_>>>()?;
    if u.links {
        let linked = inputs
            .linked
            .iter()
            .map(|p| Ok((name(p), digest(p)?)))
            .collect::<Result<Vec<_>>>()?;
        let names: Vec<_> = u
            .search
            .iter()
            .map(|(k, d)| (k, name(d), host_link::names(d)))
            .collect();
        let kind = "kiri/runner-link/product/2";
        return Blob::of(&(kind, selector, files, extra, vars, externs, linked, names));
    }
    let search = u
        .search
        .iter()
        .map(|(k, d)| {
            let found = libraries(k, d)?;
            let found = found.map(|f| {
                f.into_iter()
                    .map(|(p, b)| (name(&p), b))
                    .collect::<Vec<_>>()
            });
            Ok((k, name(d), found))
        })
        .collect::<Result<Vec<_>>>()?;
    Blob::of(&(
        "kiri/runner-library/product/3",
        selector,
        files,
        extra,
        vars,
        externs,
        search,
    ))
}

pub(super) fn stores() -> Vec<(&'static str, String)> {
    let mut v = Vec::new();
    if let Some(d) = env::var("KIRI_LOCAL_STORE").ok().filter(|d| !d.is_empty()) {
        v.push(("local", format!("file://{d}")));
    }
    if let Some(u) = env::var("KIRI_STORE_URL").ok().filter(|u| !u.is_empty()) {
        v.push(("shared", u));
    }
    v.retain(|(tier, _)| !once_per_cargo(&format!("down-{tier}")).is_some_and(|p| p.exists()));
    v
}
/// A store that does not answer, as opposed to one damaged entry.
#[derive(Debug)]
struct Unreachable;
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no answer")
    }
}
pub(super) async fn within<T>(
    limit: Duration,
    f: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, f).await.context(Unreachable)?
}
pub(super) async fn open(url: &str) -> Result<Backend> {
    within(LOOKUP, Backend::new(url, true))
        .await
        .context(Unreachable)
}
/// Report a store failure. The rest of this Cargo run skips a store that did not answer.
pub(super) fn store_failed(tier: &str, name: &str, e: &anyhow::Error) {
    if e.is::<Unreachable>() {
        if let Some(p) = once_per_cargo(&format!("down-{tier}")) {
            let _ = File::create(p);
        }
    }
    say(&format!("{tier} store problem, compiling instead: {e:#}"));
    note(json!({"phase":"library_store_error","crate":name,"tier":tier,"reason":format!("{e:#}")}));
}
const LIST: &str = "inputs.json";
/// The finished files as they are stored: dep-info names the places by symbol, the
/// others are what the compiler wrote.
fn staged(u: &Unit) -> Result<tempfile::TempDir> {
    let d = tempfile::tempdir_in(&u.out)?;
    for (i, n) in u.slots.iter().enumerate() {
        let (from, to) = (u.upload.join(n), d.path().join(n));
        if i == 0 {
            fs::write(&to, u.places.name(&fs::read(&from)?))?;
            fs::set_permissions(&to, fs::metadata(&from)?.permissions())?;
        } else {
            fs::hard_link(from, to)?;
        }
    }
    Ok(d)
}
/// The places that a result belongs to: those its files or messages contain. `named`
/// is the dep-info and messages, with symbols, which only hold what has no symbol.
fn bound(u: &Unit, dir: &Path, named: &[&[u8]], inputs: &Inputs) -> Result<Bound> {
    let mut bound = Bound::new();
    for n in &u.slots[1..] {
        u.places.search_file(&dir.join(n), &mut bound)?;
    }
    u.places
        .search(&fs::read(dir.join(&u.slots[0]))?, &mut bound);
    for text in named {
        u.places.search(text, &mut bound);
    }
    // The optimizer can take a short string constant apart, so go by what was read.
    // A macro does not say what it read; these name a place, and so does the directory
    // it runs in.
    let macros = ["OUT_DIR", "CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"];
    let macros = macros.iter().filter(|_| !inputs.macros.is_empty());
    for k in inputs.env.iter().map(String::as_str).chain(macros.copied()) {
        if let Some(v) = env::var_os(k) {
            u.places.named_in(&v, &mut bound);
        }
    }
    if !inputs.macros.is_empty() {
        u.places.named_in(u.cwd.as_os_str(), &mut bound);
    }
    Ok(bound)
}
/// Publish the product before the list that leads to it.
async fn publish(
    db: &Backend,
    u: &Unit,
    selector: &Blob,
    key: &Blob,
    list: &Listed,
    dir: &Path,
    streams: (&[u8], &[u8]),
    guard: impl FnOnce() -> Result<()>,
) -> Result<()> {
    db.publish_guarded(&key.hash, &u.slots, dir, streams.0, streams.1, None, guard)
        .await?;
    let t = tempfile::tempdir()?;
    let p = t.path().join(LIST);
    fs::write(&p, serde_json::to_vec(list)?)?;
    db.publish(&selector.hash, &[LIST.into()], t.path(), &[], &[], None)
        .await?;
    Ok(())
}
fn library(tool: &OsStr, raw: &[OsString], outcome: &mut Completion) -> Result<Option<i32>> {
    let Some(mut u) = parse(raw) else {
        return Ok(None);
    };
    let stores = stores();
    if stores.is_empty() {
        return Ok(None);
    }
    let (sys, mut id) = compiler(tool)?;
    let mut report = None;
    if u.links {
        let programs = host_link::programs(raw, &sys)?;
        let list = tempfile::NamedTempFile::new()?.into_temp_path();
        report = Some((host_link::report(raw, &programs, &list)?, list));
        id = Blob::of(&(id, programs))?;
    }
    u.places = Places::new(&u.out, &u.cwd, Some(&sys));
    let sel = selector(&u, raw, &id)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let vacant = || {
        u.slots.iter().all(|n| {
            u.out
                .join(n)
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        })
    };
    for (tier, url) in &stores {
        let found = rt.block_on(async {
            let t = tempfile::tempdir()?;
            let db = open(url).await?;
            if within(
                LOOKUP,
                db.restore(&sel.hash, &[LIST.into()], t.path(), true, None),
            )
            .await?
            .is_none()
            {
                return Ok(None);
            }
            let list: Listed = serde_json::from_slice(&fs::read(t.path().join(LIST))?)?;
            // A listed file may simply be gone now.
            let Ok(key) = product(&u, &sel, &list.inputs.each(|p| u.places.real_path(p))) else {
                return Ok(None);
            };
            let key = u.places.bind(&key, &list.bound)?;
            // Left by the previous build of a retained target; Cargo wants new ones.
            for n in &u.slots {
                match fs::remove_file(u.out.join(n)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => (),
                }
            }
            outcome.attempting_restore(&u.out, &u.slots)?;
            let hit = within(
                TRANSFER,
                db.restore(&key.hash, &u.slots, &u.out, true, None),
            )
            .await?;
            anyhow::Ok(hit.map(|(o, e, ..)| (list, key, o, e)))
        });
        match found {
            Ok(Some((list, key, o, e))) => {
                // Not through a link: the stored copy keeps its symbols.
                let depfile = u.out.join(&u.slots[0]);
                let text = fs::read(&depfile)?;
                let real = tempfile::NamedTempFile::new_in(&u.out)?;
                fs::write(real.path(), u.places.real(&text))?;
                fs::set_permissions(real.path(), fs::metadata(&depfile)?.permissions())?;
                real.persist(&depfile)?;
                if *tier == "shared" && stores.len() > 1 {
                    // Best effort: the next job on this runner need not ask the shared store.
                    let _ = rt.block_on(async {
                        let db = Backend::new(&stores[0].1, true).await?;
                        let dir = staged(&u)?;
                        let same = || Ok(());
                        publish(&db, &u, &sel, &key, &list, dir.path(), (&o, &e), same).await
                    });
                }
                note(json!({"phase":"library_hit","crate":u.name,"tier":tier,"key":key.hash}));
                io::stdout().write_all(&u.places.real(&o))?;
                io::stderr().write_all(&u.places.real(&e))?;
                return Ok(Some(0));
            }
            Ok(None) => note(json!({"phase":"library_miss","crate":u.name,"tier":tier})),
            Err(e) => store_failed(tier, &u.name, &e),
        }
        if outcome.restoring() {
            ensure!(vacant(), "incomplete restore");
            outcome.restore_missed();
        }
    }
    let listed = listing(&u.source);
    // Same clock as the files it is compared with.
    let start = tempfile::tempfile()?.metadata()?;
    let start = (start.mtime(), start.mtime_nsec());
    let mut args = raw.to_vec();
    args.extend(report.iter().map(|(arg, _)| arg.clone()));
    let (status, stdout, stderr) = run_streaming(Command::new(tool).args(&args))?;
    if !status.success() {
        return completion::propagate(status).map(Some).map_err(Into::into);
    }
    let read = report.map(|(_, list)| fs::read_to_string(&list));
    if u.links {
        // A build script's launcher may take the program's place during the upload.
        let Ok(dir) = host_link::keep(&u) else {
            return Ok(Some(0));
        };
        u.upload = dir;
    }
    // Cargo need not wait for the upload. If this process dies, the next job misses.
    let made = outputs(&u);
    drop(rt);
    if !background() {
        return Ok(Some(0));
    }
    let published = (|| -> Result<Blob> {
        let made = made?;
        let mut inputs = observed(&u, tool, &sys)?;
        if let Some(read) = read {
            inputs.linked = host_link::consumed(&u, &sys, &read?)?;
        }
        let key = product(&u, &sel, &inputs)?;
        unchanged(&u, &inputs, listed, start)?;
        let dir = staged(&u)?;
        let (stdout, stderr) = (u.places.name(&stdout), u.places.name(&stderr));
        let bound = bound(&u, dir.path(), &[&stdout, &stderr], &inputs)?;
        let key = u.places.bind(&key, &bound)?;
        note(json!({"phase":"library_bound","crate":u.name,"bound":bound}));
        let list = Listed {
            inputs: inputs.each(|p| u.places.name_path(p)),
            bound,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        // Asked again: the lookup may have found a store that does not answer.
        let stores = self::stores();
        ensure!(!stores.is_empty(), "no store answers");
        for (tier, url) in &stores {
            let sent = rt.block_on(async {
                let db = open(url).await?;
                let same = || {
                    ensure!(outputs(&u)? == made, "a later build replaced the outputs");
                    Ok(())
                };
                within(
                    TRANSFER,
                    publish(
                        &db,
                        &u,
                        &sel,
                        &key,
                        &list,
                        dir.path(),
                        (&stdout, &stderr),
                        same,
                    ),
                )
                .await
            });
            if let Err(e) = sent {
                store_failed(tier, &u.name, &e);
                return Err(e);
            }
        }
        Ok(key)
    })();
    note(match published {
        Ok(k) => json!({"phase":"library_published","crate":u.name,"key":k.hash}),
        Err(e) => json!({"phase":"library_local","crate":u.name,"reason":format!("{e:#}")}),
    });
    if u.links {
        let _ = fs::remove_dir_all(&u.upload);
    }
    unsafe { libc::_exit(0) }
}
/// Run rustc or a build script and pass its messages on as they come: Cargo starts dependents as soon
/// as it hears that the metadata is ready. Also returns a copy of both streams.
pub(super) fn run_streaming(cmd: &mut Command) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    fn pass(from: impl io::Read, mut to: impl Write) -> Vec<u8> {
        let (mut from, mut all) = (BufReader::new(from), Vec::new());
        loop {
            let old = all.len();
            if !matches!(from.read_until(b'\n', &mut all), Ok(n) if n > 0) {
                return all;
            }
            let _ = to.write_all(&all[old..]).and_then(|()| to.flush());
        }
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (stdout, stderr) = std::thread::scope(|s| {
        let out = s.spawn(|| pass(out, io::stdout()));
        let err = pass(err, io::stderr());
        (out.join().unwrap_or_default(), err)
    });
    Ok((child.wait()?, stdout, stderr))
}
/// Identity of the files rustc just wrote. Cargo links them elsewhere, which moves ctime.
fn outputs(u: &Unit) -> Result<Vec<(u64, u64, i64, i64)>> {
    u.slots
        .iter()
        .map(|n| {
            let m = fs::metadata(u.upload.join(n))?;
            Ok((m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
        })
        .collect()
}
/// Continue in a child that Cargo does not wait for. True in that child. Without a
/// child, nothing is published. Only this thread exists when it is called.
pub(super) fn background() -> bool {
    let Ok(null) = File::options().read(true).write(true).open("/dev/null") else {
        return false;
    };
    let _ = once_per_cargo("said");
    if unsafe { libc::fork() } != 0 {
        return false;
    }
    for fd in 0..3 {
        unsafe { libc::dup2(null.as_raw_fd(), fd) };
    }
    true
}

/// The inputs of the compile that just finished, or an error if they may be incomplete.
fn observed(u: &Unit, tool: &OsStr, sys: &Path) -> Result<Inputs> {
    let d = dep::parse(&fs::read(u.out.join(&u.slots[0]))?)?;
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
    for p in &inputs.files {
        unreported(&fs::read(p)?)?;
    }
    // The new metadata lists every crate that was loaded, including proc macros
    // reached through a dependency.
    // Macros and programs have no such list, but their direct dependencies do.
    let roots: Vec<PathBuf> = if u.links {
        u.externs.iter().map(|(_, p)| p.clone()).collect()
    } else {
        vec![u.out.join(&u.slots[1])]
    };
    let mut list = String::new();
    for p in &roots {
        if p.extension() == Some(OsStr::new("so")) {
            inputs.macros.insert(p.clone());
            continue;
        }
        if u.links {
            reported(p)?;
        }
        let o = Command::new(tool)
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
    let mut sdk = vec![sys.join("lib")];
    for e in fs::read_dir(sys.join("lib/rustlib"))? {
        sdk.push(e?.path().join("lib"));
    }
    let dependency: Vec<PathBuf> = u.library_dirs().map(Into::into).collect();
    let mut count = 0;
    for line in list.lines().filter(|l| !l.trim().is_empty()) {
        let w: Vec<_> = line.split_whitespace().collect();
        let kind = w
            .iter()
            .position(|w| *w == "kind")
            .and_then(|i| w.get(i + 1));
        let types: &[&str] = match kind {
            Some(&"Unconditional" | &"Conditional") => &["rmeta", "rlib"],
            Some(&"MacrosOnly") => &["so"],
            _ => bail!("unknown crate listing"),
        };
        count += 1;
        let find = |dirs: &[PathBuf]| {
            dirs.iter()
                .flat_map(|d| types.iter().map(|x| d.join(format!("lib{}.{x}", w[1]))))
                .find(|p| p.is_file())
        };
        // A dependency can export a macro whose expansion reads files unreported.
        match find(&dependency) {
            Some(p) if types == ["so"] => {
                inputs.macros.insert(p);
            }
            Some(p) => reported(&p)?,
            None => ensure!(find(&sdk).is_some(), "loaded crate not found: {}", w[1]),
        }
    }
    ensure!(count > 0 || u.links, "unknown crate listing");
    Ok(inputs)
}
/// Fails if a library can make its users read files that rustc does not report.
fn reported(p: &Path) -> Result<()> {
    let m = fs::metadata(p)?;
    // Only a clean result is remembered. Change the name together with the rule.
    let name = ("unreported/2", p, tool_cache::stamp(&m));
    remembered(&name, settled(&m), || {
        unreported(&fs::read(p)?)?;
        Ok(Blob::bytes(b""))
    })?;
    Ok(())
}
/// Called after the inputs were digested: anything written since just before the
/// compiler started may not be what it read.
fn unchanged(u: &Unit, inputs: &Inputs, mut old: Listing, start: (i64, i64)) -> Result<()> {
    let mut now = listing(&u.source);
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
            let m = fs::metadata(p)?;
            ensure!(
                (m.ctime(), m.ctime_nsec()) < start && (m.mtime(), m.mtime_nsec()) < start,
                "source changed during compilation"
            );
        }
    }
    // Cargo hard-links finished libraries, which moves their ctime, so use mtime there.
    let mut built: Vec<PathBuf> = u.externs.iter().map(|(_, p)| p.clone()).collect();
    built.extend(inputs.macros.iter().cloned());
    built.extend(inputs.linked.iter().cloned());
    for (k, dir) in u.search.iter().filter(|_| !u.links) {
        if let Some(found) = libraries(k, dir)? {
            built.push(dir.clone());
            built.extend(found.into_keys());
        }
    }
    for p in built {
        let m = fs::metadata(p)?;
        ensure!(
            (m.mtime(), m.mtime_nsec()) < start,
            "dependency changed during compilation"
        );
    }
    Ok(())
}
/// Assembler includes and verbatim native library names name files that rustc
/// does not put in the depfile. LLVM accepts directives in any letter case.
fn unreported(b: &[u8]) -> Result<()> {
    let has = |word: &[u8], next: &[u8]| {
        let mut rest = b;
        while let Some(i) = rest.iter().position(|c| c.eq_ignore_ascii_case(&word[0])) {
            rest = &rest[i..];
            if rest
                .get(..word.len())
                .is_some_and(|w| w.eq_ignore_ascii_case(word))
                && (next.is_empty() || rest.get(word.len()).is_some_and(|c| next.contains(c)))
            {
                return true;
            }
            rest = &rest[1..];
        }
        false
    };
    ensure!(
        !has(b".incbin", b"") && !has(b".include", b" \t\"\\") && !has(b"+verbatim", b""),
        "an input may name files the depfile omits"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(Into::into).collect()
    }
    #[test]
    fn opt0_rewrites_every_spelling() {
        let mut a = words("-C opt-level=2 -Copt-level=3 --codegen=opt-level=s -O -C metadata=1");
        opt0(&mut a);
        assert_eq!(
            a,
            words("-C opt-level=0 -Copt-level=0 --codegen=opt-level=0 -Copt-level=0 -C metadata=1")
        );
    }
    #[test]
    fn only_ordinary_libraries_are_storable() {
        let base = "--crate-name a --edition=2021 src/lib.rs --crate-type lib --emit=dep-info,metadata,link -C extra-filename=-1 --out-dir /t";
        assert_eq!(
            parse(&words(base)).unwrap().slots,
            ["a-1.d", "liba-1.rmeta", "liba-1.rlib"]
        );
        for extra in [
            "--test",
            "@args",
            "-C incremental=/x",
            "-Cincremental=/x",
            "-C target-cpu=native",
            "-C split-debuginfo=packed",
            "-C profile-use=/x",
            "-Zunstable",
            "-l static:+verbatim=x.a",
            "--target x86_64-unknown-linux-musl",
        ] {
            assert!(
                parse(&words(&format!("{base} {extra}"))).is_none(),
                "{extra}"
            );
        }
        assert!(parse(&words(&base.replace("lib --emit", "proc-macro --emit"))).is_none());
        let link = base.replace(",metadata", "");
        let of = |kind| parse(&words(&link.replace("type lib", kind)));
        assert!(of("type lib").is_none());
        assert_eq!(of("type bin").unwrap().slots, ["a-1.d", "a-1"]);
        let m = parse(&words(
            &link.replace("type lib", "type proc-macro --extern proc_macro"),
        ));
        assert_eq!(m.unwrap().slots, ["a-1.d", "liba-1.so"]);
    }
    #[test]
    fn unreported_file_reads_are_found() {
        for s in [
            ".incbin \"x\"",
            ".INCBIN \"x\"",
            ".IncBin \"x\"",
            " .include \"x\"",
            " .INCLUDE\t\"x\"",
            "+verbatim",
        ] {
            assert!(unreported(s.as_bytes()).is_err());
        }
        assert!(unreported(b"#include <x> a.includes(b) include_str!()").is_ok());
    }
}
