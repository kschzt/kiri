//! Per-occurrence discovery, not cache admission. Do not query Cargo metadata,
//! infer an SDK root from a directory name, or run another compiler to route.
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(super) struct Route {
    pub compiler: PathBuf,
    pub cwd: PathBuf,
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
        env::var_os("CARGO_MANIFEST_DIR")?;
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
            compiler: resolve(tool, &cwd)?,
            cwd,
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
