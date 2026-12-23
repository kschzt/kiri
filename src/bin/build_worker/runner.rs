//! Combined runner mode, used directly as RUSTC_WRAPPER: restore ordinary
//! libraries, keep incremental state for the test harnesses of the packages the
//! user asked for, and exec rustc with untouched arguments for everything else. See docs/runner-rollout.md.
use super::{
    completion::{self, Completion, Layout},
    editable::installed_event as note,
    incremental_local, rust_inputs, tool_cache,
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
    fs::{self, DirBuilder, File},
    io::{self, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;

const MODE: &str = "KIRI_RUNNER_MODE";
const OPT0: &str = "KIRI_HARNESS_OPT0";
const LOOKUP: Duration = Duration::from_secs(3);
const TRANSFER: Duration = Duration::from_secs(60);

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
    let parent = unsafe { libc::getppid() };
    let stat = fs::read_to_string(format!("/proc/{parent}/stat")).ok()?;
    let started = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
    Some(memo_dir()?.join(format!("{what}-{parent}-{started}")))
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
    let stock = || Command::new(&tool).args(&raw).exec();
    // Cargo starts a workspace wrapper as `tool` with rustc as its first argument.
    // It may come from a config file, so the variable alone is not enough.
    if env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some_and(|v| !v.is_empty())
        || !raw.first().is_some_and(|a| a.as_bytes().starts_with(b"-"))
    {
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

fn operand<'a>(a: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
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
    let prepared = if incremental_local::enabled(tool) {
        let mut args = args.clone();
        if !incremental_local::requested(&args) {
            // prepare() replaces this value.
            args.push("-Cincremental=state".into());
        }
        incremental_local::prepare(tool, &args)
            .map_err(|e| {
                say(&format!("incremental state unavailable: {e}"));
                note(json!({"phase":"incremental_local_fallback","reason":"state_unavailable","published":false}))
            })
            .ok()
    } else {
        if env::var_os("KIRI_INCREMENTAL_ROOT").is_some_and(|v| !v.is_empty()) {
            say("incremental state needs an absolute RUSTC; compiling without it");
        }
        None
    };
    let event = |state: Option<&str>| {
        note(json!({"phase":"selected_harness","opt0":fast,"state_key":state,"published":false}))
    };
    let status = match prepared {
        None => {
            event(None);
            stock().status()?
        }
        Some((mut cmd, _lock, key)) => {
            let dir = PathBuf::from(env::var_os("KIRI_INCREMENTAL_ROOT").unwrap()).join(&key.hash);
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
    slots: Vec<String>,
    externs: Vec<(String, PathBuf)>,
    dependency: Vec<PathBuf>,
    search: Vec<(String, PathBuf)>,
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
        | "symbol-mangling-version"
        | "target-feature"
        | "linker"
        | "link-arg"
        | "link-args" => true,
        "target-cpu" => v != "native",
        "split-debuginfo" | "lto" => v == "off",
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
    let (mut lib, mut emit) = (false, false);
    let mut it = a.iter().map(String::as_str);
    while let Some(w) = it.next() {
        match w {
            "--crate-name" if name.is_none() => name = Some(it.next()?.to_owned()),
            "--out-dir" if out.is_none() => out = Some(cwd.join(it.next()?)),
            "--crate-type" if !lib => {
                lib = matches!(it.next()?, "lib" | "rlib");
                if !lib {
                    return None;
                }
            }
            "--emit=dep-info,metadata,link" => emit = true,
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
    if !lib || !emit {
        return None;
    }
    let ops = rust_inputs::every_operand(&a).ok()?;
    let (name, suffix) = (name?, suffix?);
    let stem = format!("{name}{suffix}");
    Some(Unit {
        source: source?,
        out: out?,
        slots: vec![
            format!("{stem}.d"),
            format!("lib{stem}.rmeta"),
            format!("lib{stem}.rlib"),
        ],
        externs: ops.externs,
        dependency: ops.dependency.into_iter().map(|p| cwd.join(p)).collect(),
        search: ops
            .scopes
            .into_iter()
            .filter(|(k, _)| k != "dependency")
            .map(|(k, p)| (k, cwd.join(p)))
            .collect(),
        name,
        cwd,
    })
}

/// Digests of large files, remembered between wrapper processes by full stat
/// identity. Losing this directory only costs hashing time.
fn memo_dir() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let d = env::temp_dir().join(format!("kiri-runner-{uid}"));
    let _ = DirBuilder::new().mode(0o700).create(&d);
    let m = d.symlink_metadata().ok()?;
    (m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0).then_some(d)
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
fn digest(p: &Path) -> Result<Blob> {
    let f = File::open(p)?;
    let m = f.metadata()?;
    ensure!(m.is_file(), "input is not a regular file");
    let stamp = tool_cache::stamp(&m);
    let read = || -> Result<Blob> {
        let b = Blob::read(&f)?;
        ensure!(
            tool_cache::stamp(&f.metadata()?) == stamp,
            "input changed while reading"
        );
        Ok(b)
    };
    if m.len() < 64 << 10 {
        return read();
    }
    remembered(&("file/1", p, stamp), settled(&m), read)
}

/// The file that running `tool` executes.
fn executable(tool: &OsStr) -> Result<PathBuf> {
    if tool.as_bytes().contains(&b'/') {
        return Ok(env::current_dir()?.join(tool));
    }
    env::split_paths(&env::var_os("PATH").context("PATH")?)
        .map(|d| d.join(tool))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
        .context("compiler not found")
}
/// `tool` may be rustc or anything that starts it, such as a script or a version
/// proxy, so the identity has three parts: the file executed, what it reports as
/// its configuration, and the contents of the toolchain it leads to.
fn compiler(tool: &OsStr) -> Result<(PathBuf, Blob)> {
    let front = digest(&executable(tool)?)?;
    let o = Command::new(tool)
        .args(["--crate-name", "___", "--print=sysroot", "--print=cfg"])
        .stdin(std::process::Stdio::null())
        .output()?;
    ensure!(o.status.success(), "cannot query the compiler");
    let end = o.stdout.iter().position(|b| *b == b'\n');
    let (sys, cfg) = o.stdout.split_at(end.context("sysroot")?);
    let sys = PathBuf::from(OsString::from_vec(sys.to_vec()));
    ensure!(sys.is_absolute(), "unexpected sysroot");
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
    let id = remembered(&("compiler/1", &stamps, sources), old, || {
        let all: Vec<_> = files
            .keys()
            .map(|p| Ok((p, digest(p)?)))
            .collect::<Result<_>>()?;
        Blob::of(&("compiler/1", all, sources))
    })?;
    let id = Blob::of(&("compiler/2", tool, front, cfg, id))?;
    Ok((sys, id))
}
fn umask() -> Result<u32> {
    let s = fs::read_to_string("/proc/thread-self/status")?;
    let v = s.lines().find_map(|s| s.strip_prefix("Umask:"));
    Ok(u32::from_str_radix(v.context("umask")?.trim(), 8)?)
}
/// Everything known before reading the input list, which it locates.
fn selector(u: &Unit, raw: &[OsString], compiler: &Blob, mask: u32) -> Result<Blob> {
    // Variables rustc itself reads. Source-level env!() reads are listed in the
    // depfile and bound by value; product() adds those a proc macro commonly reads.
    let mut vars: Vec<_> = env::vars_os()
        .filter(|(k, _)| {
            let k = k.as_bytes();
            (k.starts_with(b"RUST")
                && !k.starts_with(b"RUSTUP_")
                && !matches!(k, b"RUSTC" | b"RUSTC_WRAPPER" | b"RUST_RECURSION_COUNT"))
                || k.starts_with(b"LD_")
                || k.starts_with(b"LC_")
                || matches!(k, b"LANG" | b"SOURCE_DATE_EPOCH")
        })
        .collect();
    vars.sort();
    Blob::of(&(
        "kiri/runner-library/selector/2",
        compiler,
        raw,
        // Branches differ in which files they have; each gets its own input list.
        digest(&u.source)?,
        &u.cwd,
        vars,
        mask,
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
}
/// Variables that this package's build script set for its compile.
fn script_variables() -> BTreeSet<String> {
    let dir = env::var_os("OUT_DIR").and_then(|d| Some(Path::new(&d).parent()?.to_owned()));
    let text = dir.and_then(|d| {
        fs::read_to_string(d.join("output"))
            .or_else(|_| fs::read_to_string(d.join("run/stdout")))
            .ok()
    });
    text.unwrap_or_default()
        .lines()
        .filter_map(|l| {
            l.strip_prefix("cargo::")
                .or_else(|| l.strip_prefix("cargo:"))
        })
        .filter_map(|l| Some(l.strip_prefix("rustc-env=")?.split_once('=')?.0.to_owned()))
        .collect()
}
/// The files of the package being compiled. Macros read manifests, templates and
/// migrations from there, often without reporting them.
fn package() -> Result<Vec<PathBuf>> {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").context("manifest directory")?);
    let (mut found, mut todo) = (Vec::new(), vec![root]);
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(dir)? {
            let e = e?;
            let (p, name) = (e.path(), e.file_name());
            if name.as_bytes().starts_with(b".") {
                continue;
            }
            if !e.file_type()?.is_dir() {
                found.push(p);
            } else if name != "target"
                && !p.join("CACHEDIR.TAG").exists()
                && !p.join("Cargo.toml").exists()
            {
                todo.push(p);
            }
        }
        ensure!(found.len() <= 20_000, "too many files in the package");
    }
    found.sort();
    Ok(found)
}
/// Files in non-dependency `-L` directories, where rustc may find a static library to bundle.
fn libraries(kind: &str, dir: &Path) -> Result<Option<BTreeMap<PathBuf, Blob>>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        v => v?,
    };
    let mut found = BTreeMap::new();
    let mut total = 0;
    for e in entries {
        let p = e?.path();
        // The library named `sub/x` is DIR/libsub/x.a.
        ensure!(
            !(p.is_dir() && p.file_name().unwrap().as_bytes().starts_with(b"lib")),
            "library search directory has a lib* subdirectory"
        );
        let ext = p.extension().and_then(OsStr::to_str).unwrap_or("");
        if !(matches!(ext, "a" | "o" | "lib")
            || (kind != "native" && matches!(ext, "rlib" | "rmeta" | "so")))
            || !p.is_file()
        {
            continue;
        }
        total += p.metadata()?.len();
        ensure!(
            found.len() < 512 && total <= 512 << 20,
            "library search directory too large"
        );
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
    ensure!(inputs.files.contains(&u.source), "wrong input list");
    let files = inputs
        .files
        .iter()
        .map(|p| {
            let other = other_module(p).is_some_and(|p| p.exists());
            Ok((p, digest(p)?, other))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut names = inputs.env.clone();
    let mut extra = Vec::new();
    if !inputs.macros.is_empty() {
        for p in package()?.into_iter().chain(inputs.macros.clone()) {
            let b = p.is_file().then(|| digest(&p)).transpose()?;
            extra.push((p, b));
        }
        names.extend(script_variables());
        names.extend(
            env::vars_os()
                .filter_map(|(k, _)| k.into_string().ok())
                .filter(|k| package_variable(k)),
        );
    }
    let vars: Vec<_> = names.iter().map(|k| (k, env::var_os(k))).collect();
    // An extern's metadata carries the hashes of everything below it.
    let externs = u
        .externs
        .iter()
        .map(|(n, p)| Ok((n, p, digest(p)?)))
        .collect::<Result<Vec<_>>>()?;
    let search = u
        .search
        .iter()
        .map(|(k, d)| Ok((k, d, libraries(k, d)?)))
        .collect::<Result<Vec<_>>>()?;
    Blob::of(&(
        "kiri/runner-library/product/2",
        selector,
        files,
        extra,
        vars,
        externs,
        search,
    ))
}

fn stores() -> Vec<(&'static str, String)> {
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
async fn within<T>(limit: Duration, f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, f).await.context(Unreachable)?
}
async fn open(url: &str, writer: bool) -> Result<Backend> {
    within(LOOKUP, Backend::new(url, writer))
        .await
        .context(Unreachable)
}
/// Report a store failure. The rest of this Cargo run skips a store that did not answer.
fn store_failed(tier: &str, name: &str, e: &anyhow::Error) {
    if e.is::<Unreachable>() {
        if let Some(p) = once_per_cargo(&format!("down-{tier}")) {
            let _ = File::create(p);
        }
    }
    say(&format!("{tier} store problem, compiling instead: {e:#}"));
    note(json!({"phase":"library_store_error","crate":name,"tier":tier,"reason":format!("{e:#}")}));
}
const LIST: &str = "inputs.json";
/// Publish the product before the list that leads to it.
async fn publish(
    db: &Backend,
    u: &Unit,
    selector: &Blob,
    key: &Blob,
    inputs: &Inputs,
    streams: (&[u8], &[u8]),
    modes: &[u32],
) -> Result<()> {
    db.publish(
        &key.hash,
        &u.slots,
        &u.out,
        streams.0,
        streams.1,
        Some(modes),
    )
    .await?;
    let t = tempfile::tempdir()?;
    let p = t.path().join(LIST);
    fs::write(&p, serde_json::to_vec(inputs)?)?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
    db.publish(
        &selector.hash,
        &[LIST.into()],
        t.path(),
        &[],
        &[],
        Some(&[0o600]),
    )
    .await?;
    Ok(())
}
fn library(tool: &OsStr, raw: &[OsString], outcome: &mut Completion) -> Result<Option<i32>> {
    let Some(u) = parse(raw) else {
        return Ok(None);
    };
    let writer = env::var_os("KIRI_STORE_ROLE").is_some_and(|v| v == "writer");
    let stores = stores();
    if stores.is_empty() {
        return Ok(None);
    }
    let (sys, id) = compiler(tool)?;
    let mask = umask()?;
    let sel = selector(&u, raw, &id, mask)?;
    let modes = vec![0o666 & !mask; u.slots.len()];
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
    for (tier, url) in stores.iter().filter(|_| vacant()) {
        let found = rt.block_on(async {
            let t = tempfile::tempdir()?;
            let db = open(url, false).await?;
            if within(
                LOOKUP,
                db.restore(&sel.hash, &[LIST.into()], t.path(), true, Some(&[0o600])),
            )
            .await?
            .is_none()
            {
                return Ok(None);
            }
            let inputs: Inputs = serde_json::from_slice(&fs::read(t.path().join(LIST))?)?;
            // A listed file may simply be gone now.
            let Ok(key) = product(&u, &sel, &inputs) else {
                return Ok(None);
            };
            outcome.attempting_restore(&u.out, &u.slots)?;
            let hit = within(
                TRANSFER,
                db.restore(&key.hash, &u.slots, &u.out, true, Some(&modes)),
            )
            .await?;
            anyhow::Ok(hit.map(|(o, e, ..)| (inputs, key, o, e)))
        });
        match found {
            Ok(Some((inputs, key, o, e))) => {
                if *tier == "shared" && stores.len() > 1 {
                    // Best effort: the next job on this runner need not ask the shared store.
                    let _ = rt.block_on(async {
                        let db = Backend::new(&stores[0].1, true).await?;
                        publish(&db, &u, &sel, &key, &inputs, (&o, &e), &modes).await
                    });
                }
                note(json!({"phase":"library_hit","crate":u.name,"tier":tier,"key":key.hash}));
                io::stdout().write_all(&o)?;
                io::stderr().write_all(&e)?;
                return Ok(Some(0));
            }
            Ok(None) => note(json!({"phase":"library_miss","crate":u.name,"tier":tier})),
            Err(e) => store_failed(tier, &u.name, &e),
        }
        ensure!(vacant(), "incomplete restore");
        outcome.restore_missed();
    }
    if !writer {
        return Ok(None);
    }
    // Same clock as the files it is compared with.
    let marker = tempfile::NamedTempFile::new()?;
    let start = marker.as_file().metadata()?;
    let start = (start.mtime(), start.mtime_nsec());
    let mut cmd = Command::new(tool);
    cmd.args(raw);
    let done = outcome.run(cmd, Layout::Native(u.out.clone()), &u.slots)?;
    if done.status.success() {
        let published = (|| -> Result<Blob> {
            let inputs = observed(&u, tool, &sys)?;
            let key = product(&u, &sel, &inputs)?;
            unchanged(&u, &inputs, start)?;
            // Asked again: the lookup may have found a store that does not answer.
            for (tier, url) in &self::stores() {
                let sent = rt.block_on(async {
                    let db = open(url, true).await?;
                    let streams = (&done.stdout[..], &done.stderr[..]);
                    within(
                        TRANSFER,
                        publish(&db, &u, &sel, &key, &inputs, streams, &modes),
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
            Err(e) => {
                json!({"phase":"library_local","crate":u.name,"reason":format!("{e:#}")})
            }
        });
    }
    Ok(Some(done.status.code().unwrap_or_else(|| {
        128 + done.status.signal().unwrap_or(1)
    })))
}

/// The inputs of the compile that just finished, or an error if they may be incomplete.
fn observed(u: &Unit, tool: &OsStr, sys: &Path) -> Result<Inputs> {
    let d = dep::parse(&fs::read(u.out.join(&u.slots[0]))?)?;
    ensure!(
        d.outputs.iter().cloned().collect::<BTreeSet<_>>()
            == u.slots.iter().map(|n| u.out.join(n)).collect(),
        "unexpected compiler outputs"
    );
    // The depfile is one of the stored files and spells out these values.
    let script = script_variables();
    for (k, v) in &d.env {
        ensure!(
            v.is_none()
                || package_variable(k)
                || k == "CARGO_PRIMARY_PACKAGE"
                || script.contains(k),
            "source reads a private environment variable"
        );
    }
    let mut inputs = Inputs {
        files: d.files.into_iter().map(|p| u.cwd.join(p)).collect(),
        env: d.env.into_keys().collect(),
        macros: BTreeSet::new(),
    };
    for p in &inputs.files {
        unreported(&fs::read(p)?)?;
    }
    // The new metadata lists every crate that was loaded, including proc macros
    // reached through a dependency.
    let o = Command::new(tool)
        .env("RUSTC_BOOTSTRAP", "1")
        .arg("-Zls=root")
        .arg(u.out.join(&u.slots[1]))
        .output()?;
    ensure!(o.status.success(), "cannot list loaded crates");
    let text = String::from_utf8(o.stdout)?;
    let (_, list) = text
        .split_once("=External Dependencies=\n")
        .context("unknown crate listing")?;
    let mut sdk = vec![sys.join("lib")];
    for e in fs::read_dir(sys.join("lib/rustlib"))? {
        sdk.push(e?.path().join("lib"));
    }
    // Newer Cargo lists only indirect dependencies as search directories.
    let mut dependency = u.dependency.clone();
    dependency.extend(
        u.externs
            .iter()
            .filter_map(|(_, p)| Some(p.parent()?.into())),
    );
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
            // Only a clean result is remembered. Change the name together with the rule.
            Some(p) => {
                let m = fs::metadata(&p)?;
                let name = ("unreported/1", &p, tool_cache::stamp(&m));
                remembered(&name, settled(&m), || {
                    unreported(&fs::read(&p)?)?;
                    Ok(Blob::bytes(b""))
                })?;
            }
            None => ensure!(find(&sdk).is_some(), "loaded crate not found: {}", w[1]),
        }
    }
    ensure!(count > 0, "unknown crate listing");
    Ok(inputs)
}
/// Called after the inputs were digested: anything written since just before the
/// compiler started may not be what it read.
fn unchanged(u: &Unit, inputs: &Inputs, start: (i64, i64)) -> Result<()> {
    let mut sources = inputs.files.clone();
    if !inputs.macros.is_empty() {
        sources.extend(package()?);
    }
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
    for (k, dir) in &u.search {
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
        !has(b"incbin", b"") && !has(b".include", b" \t\"\\") && !has(b"+verbatim", b""),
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
            "-C lto=thin",
            "-C profile-use=/x",
            "-Zunstable",
            "--extern m=/t/libm.so",
            "-l static:+verbatim=x.a",
            "--target x86_64-unknown-linux-musl",
        ] {
            assert!(
                parse(&words(&format!("{base} {extra}"))).is_none(),
                "{extra}"
            );
        }
        assert!(parse(&words(&base.replace("lib --emit", "proc-macro --emit"))).is_none());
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
