//! Per-occurrence discovery, not cache admission. Do not query Cargo metadata,
//! infer an SDK root from a directory name, or run another compiler to route.
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(super) struct Route {
    pub cargo: PathBuf,
    pub worker: PathBuf,
    pub compiler: PathBuf,
    pub cwd: PathBuf,
    pub manifest_dir: PathBuf,
    pub out_dir: PathBuf,
    pub role: &'static str,
}
fn resolve(tool: &OsStr, cwd: &Path) -> Option<PathBuf> {
    let p = Path::new(tool);
    if p.components().count() > 1 || p.is_absolute() {
        return Some(cwd.join(p));
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|d| cwd.join(d).join(p))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0))
}
impl Route {
    pub fn discover(tool: &OsStr, args: &[OsString]) -> Option<Self> {
        let cwd = env::current_dir().ok()?;
        let manifest_dir = cwd.join(env::var_os("CARGO_MANIFEST_DIR")?);
        let cargo = fs::read_link(format!("/proc/{}/exe", unsafe { libc::getppid() })).ok()?;
        let expected = resolve(&env::var_os("CARGO")?, &cwd)?;
        let (a, b) = (fs::metadata(&cargo).ok()?, fs::metadata(expected).ok()?);
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return None;
        }
        let mut out = None;
        let mut harness = false;
        let mut bin = false;
        let mut it = args.iter();
        while let Some(v) = it.next() {
            if v == "--" {
                break;
            }
            if v == "--test" {
                harness = true
            } else if v == "--out-dir" {
                if out.is_some() {
                    return None;
                }
                out = Some(cwd.join(it.next()?));
            } else if v == "--crate-type" {
                bin = it.next()? == "bin";
            }
        }
        Some(Self {
            cargo,
            worker: env::current_exe().ok()?,
            compiler: resolve(tool, &cwd)?,
            cwd,
            manifest_dir,
            out_dir: out?,
            role: if harness {
                "test_harness"
            } else if bin {
                "bin"
            } else {
                "other"
            },
        })
    }
}
/// Opt-in local handoff counter. No raw env/argv or optimistic exit code.
pub fn compiler_handoff(route: Option<&Route>, args: &[OsString]) {
    let (role, reason) = match route {
        None => ("unclassified", "no_cargo_product_route"),
        Some(r)
            if r.role == "test_harness"
                && args
                    .iter()
                    .any(|a| a == "--extern" || a.as_encoded_bytes().starts_with(b"--extern=")) =>
        {
            (r.role, "unverified_extern_closure")
        }
        Some(r) if r.role == "test_harness" => (r.role, "no_runtime_proof"),
        Some(r) => (r.role, "no_qualified_role_handler"),
    };
    event("local_exec_attempt", role, reason);
}
/// Use only at the actual linker delegate boundary. Do not infer this event
/// from --emit=link; it is a handoff, not a successful linker exit.
pub fn linker_handoff() {
    event("linker_exec_attempt", "linker", "no_qualified_link_handler");
}
fn event(phase: &str, role: &str, reason: &str) {
    let Some(path) = env::var_os("KIRI_NATIVE_METRICS") else {
        return;
    };
    let event =
        serde_json::json!({"phase":phase,"role":role,"pid":std::process::id(),"reason":reason});
    // Metrics are best effort; never create a file through a symlink or block on a FIFO.
    if let Ok(mut f) = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        if f.metadata().is_ok_and(|m| m.is_file()) {
            let mut line = event.to_string();
            line.push('\n');
            let _ = f.write(line.as_bytes());
        }
    }
}
