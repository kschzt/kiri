//! Isolated measurement only. One non-product metadata discovery, then the original
//! unchanged Cargo compiler invocation on a miss. Never synthesize Cargo's depfile.
use super::{multiguard::Group, rust_inputs::Invocation};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;
fn absent(p: &Path) -> bool {
    p.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
fn norm(p: &Path) -> Result<PathBuf> {
    Ok(p.canonicalize()?)
}
fn pin(p: &Path) -> Result<(u32, Blob)> {
    let f = File::open(p)?;
    let m = f.metadata()?;
    ensure!(m.is_file() && m.len() <= 512 << 20);
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.mode(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let b = Blob::read(&f)?;
    ensure!(stamp(&m) == stamp(&f.metadata()?) && stamp(&m) == stamp(&p.metadata()?));
    Ok((m.mode(), b))
}
fn env_value(k: &str) -> Result<Option<String>> {
    match env::var(k) {
        Ok(v) => Ok(Some(v)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
/// This release pairs with the pinned Linux 1.94 rustc-private helper.
/// A listing, matching crate name alone, or process exit 0 alone is insufficient.
#[derive(Clone)]
struct Query {
    helper: PathBuf,
    sys: PathBuf,
    name: String,
    search: Vec<PathBuf>,
}
impl Query {
    fn new(tool: &std::ffi::OsStr, raw: &[OsString], inv: &Invocation) -> Result<Self> {
        let helper = PathBuf::from(
            env::var_os("KIRI_NATIVE_REQUEST_QUERY")
                .context("native metadata query helper unavailable")?,
        )
        .canonicalize()?;
        let compiler = PathBuf::from(tool).canonicalize()?;
        let sys = compiler
            .parent()
            .and_then(Path::parent)
            .context("compiler root")?
            .to_owned();
        ensure!(
            pin(&compiler)?.1.hash
                == "103b60e1b1339968c1d74202ea1d45686037e82c4ea3e0569de24b18a1e6836a",
            "different compiler build"
        );
        let mut values = raw.windows(2).filter(|v| v[0] == "--crate-name");
        let name = values
            .next()
            .and_then(|v| v[1].to_str())
            .context("crate name")?
            .to_owned();
        ensure!(values.next().is_none());
        Ok(Self {
            helper,
            sys,
            name,
            search: inv.search.clone(),
        })
    }
    fn zero(&self, artifact: &Path, job: &Path) -> Result<()> {
        ensure!(
            pin(&self.helper)?.1.hash
                == "ce8223f5855f6521b8e5b511d5c9a4cb090363b90c80711374af6d7f2eaf2040",
            "query helper mismatch"
        );
        let libs = self.sys.join("lib");
        ensure!(
            pin(&libs.join("librustc_driver-24b10b5e3eb5af70.so"))?
                .1
                .hash
                == "d3bc8f47353620a1160177e68121224a0ee5a40a832112b5e78468535e2ff62b",
            "query driver mismatch"
        );
        let before = pin(artifact)?;
        let tmp = tempfile::tempdir_in(job)?;
        let shim = tmp.path().join("inspect.rs");
        fs::write(&shim, b"extern crate inspect_target;\n")?;
        let mut c = Command::new(&self.helper);
        c.env_clear()
            .env("LD_LIBRARY_PATH", libs)
            .env("LC_ALL", "C")
            .env("INSPECT_CRATE", &self.name)
            .current_dir(tmp.path())
            .arg("--sysroot")
            .arg(&self.sys)
            .args([
                "--crate-type=rlib",
                "--crate-name",
                "inspect_shell",
                "--emit=metadata",
                "--out-dir",
            ])
            .arg(tmp.path())
            .arg("--extern")
            .arg(format!("inspect_target={}", artifact.display()));
        for dir in &self.search {
            c.arg("-L").arg(format!("dependency={}", dir.display()));
        }
        let start = Instant::now();
        let o = c.arg(shim).output()?;
        ensure!(pin(artifact)? == before);
        let zero = o.status.success() && o.stdout == b"request_count=0\n" && o.stderr.is_empty();
        super::editable::installed_event(
            serde_json::json!({"phase":"native_request_query","artifact":before.1,"explicit_zero":zero,"rc":o.status.code(),"elapsed_ns":start.elapsed().as_nanos() as u64}),
        );
        ensure!(zero, "nonzero or unverified native-library request table");
        Ok(())
    }
}
pub(super) struct Observation {
    pub held: Group,
    query: Option<Query>,
    pub namespace: Blob,
    pub direct: Blob,
    files: BTreeMap<PathBuf, (PathBuf, u32, Blob)>,
    env: BTreeMap<String, Option<String>>,
    selected: BTreeSet<PathBuf>,
}
impl Observation {
    pub fn collect(
        tool: &std::ffi::OsStr,
        raw: &[OsString],
        inv: &Invocation,
        scopes: &[(String, PathBuf)],
        sdk: &Path,
        job: &Path,
    ) -> Result<Self> {
        ensure!(
            cfg!(feature = "isolated-depfile-experiment")
                && super::experiment_store()
                && env::var_os("KIRI_BINARY_DEP_DISCOVERY").as_deref()
                    == Some(std::ffi::OsStr::new("missing")),
            "binary discovery not authorized"
        );
        ensure!(
            scopes
                .iter()
                .all(|(k, _)| matches!(k.as_str(), "dependency" | "crate" | "native")),
            "unqualified search scope"
        );
        let query = if scopes.iter().any(|(k, _)| k == "native") {
            Some(Query::new(tool, raw, inv)?)
        } else {
            None
        };
        ensure!(
            env::var_os("RUSTC_BOOTSTRAP").is_none(),
            "compiler bootstrap already set"
        );
        let mut held = Group::new()?;
        let mut direct = vec![];
        for (name, p) in &inv.externs {
            ensure!(norm(p)? == *p);
            let b = held.pin(p)?;
            direct.push((name.clone(), p.clone(), p.metadata()?.mode(), b));
        }
        let tmp = tempfile::tempdir_in(job)?;
        let d = tmp.path().join("selected.d");
        let m = tmp.path().join("libselected.rmeta");
        let mut a = raw.to_vec();
        let i = a
            .iter()
            .position(|v| v == "--emit=dep-info,metadata,link")
            .context("unsupported emit spelling")?;
        a[i] = format!("--emit=dep-info={},metadata={}", d.display(), m.display()).into();
        a.push("-Zbinary-dep-depinfo=yes".into());
        a.push("-Zallow-features=".into());
        let start = Instant::now();
        let res = Command::new(tool)
            .args(a)
            .current_dir(&inv.cwd)
            .env("RUSTC_BOOTSTRAP", "1")
            .output()?;
        super::editable::installed_event(
            serde_json::json!({"phase":"binary_dependency_scan","rc":res.status.code(),"elapsed_ns":start.elapsed().as_nanos() as u64}),
        );
        ensure!(res.status.success(), "binary_dependency_scan_failed");
        ensure!(
            res.stdout.is_empty()
                && res
                    .stderr
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty())
                    .all(|l| serde_json::from_slice::<serde_json::Value>(l)
                        .ok()
                        .is_some_and(|j| {
                            // Newer Cargo also asks for the list of unused externs.
                            j["$message_type"] == "artifact"
                                || j["$message_type"] == "unused_extern"
                        })),
            "discovery emitted non-artifact diagnostics"
        );
        if let Some(q) = &query {
            q.zero(&m, job)?;
        }
        let rawdep = fs::read(&d)?;
        let report = dep::parse(&rawdep)?;
        ensure!(report.outputs.iter().collect::<BTreeSet<_>>() == BTreeSet::from([&d, &m]));
        ensure!(
            !report.env.contains_key("RUSTC_BOOTSTRAP"),
            "discovery env observable by compiler inputs"
        );
        let mut files = BTreeMap::new();
        let mut selected = BTreeSet::new();
        for f in report.files {
            let path = inv.cwd.join(&f);
            let real = norm(&path)?;
            if !real.starts_with(sdk)
                && matches!(
                    real.extension().and_then(|e| e.to_str()),
                    Some("rlib" | "rmeta" | "so" | "dll" | "dylib" | "a")
                )
            {
                ensure!(
                    path.as_os_str() == real.as_os_str(),
                    "unheld selected binary path indirection"
                );
            }
            let ext = real.extension().and_then(|v| v.to_str());
            // The isolated experiment binds reported files, not macro side effects.
            let (mode, b) = if real.starts_with(sdk) {
                pin(&real)?
            } else {
                (real.metadata()?.mode(), held.pin(&real)?)
            };
            if matches!(ext, Some("rlib" | "rmeta" | "so" | "dylib" | "a" | "dll")) {
                selected.insert(real.clone());
            }
            files.insert(path, (real, mode, b));
        }
        ensure!(files.contains_key(&inv.source));
        // Only the dependency report selects product inputs. Group::pin holds
        // the selected inode and watches its exact namespace edges across emit.
        for (k, v) in &report.env {
            ensure!(&env_value(k)? == v, "changed discovery env")
        }
        held.check()?;
        let namespace = Blob::of(&(
            "isolated-reported-selected-binary-files/2",
            &inv.cwd,
            &inv.source,
            &files,
            &selected,
            &report.env,
            scopes,
            &direct,
        ))?;
        Ok(Self {
            held,
            query,
            namespace,
            direct: Blob::of(&direct)?,
            files,
            env: report.env,
            selected,
        })
    }
    pub fn descriptor_paths(&self) -> Result<BTreeSet<PathBuf>> {
        // Cargo's depfile is a stock product; do not cache it if it embeds environment values.
        ensure!(self.env.is_empty(), "env-dep output stays local");
        Ok(self.files.keys().cloned().collect())
    }
    pub fn stock_zero(&self, artifact: &Path, job: &Path) -> Result<()> {
        if let Some(q) = &self.query {
            q.zero(artifact, job)?;
        }
        Ok(())
    }
    pub fn check(&self) -> Result<()> {
        self.held.check()?;
        for (p, (q, mode, b)) in &self.files {
            ensure!(&norm(p)? == q, "redirected selected input");
            if self.held.get(q).is_none() {
                ensure!(
                    pin(q)? == (*mode, b.clone()),
                    "changed selected SDK dependency"
                );
            }
        }
        for (k, v) in &self.env {
            ensure!(&env_value(k)? == v, "changed dep env");
        }
        Ok(())
    }
    pub fn evidence(&self, inv: &Invocation, depfile: &[u8]) -> Result<Blob> {
        self.check()?;
        let d = dep::parse(depfile)?;
        ensure!(
            d.outputs.len() == inv.outputs.len()
                && d.outputs.iter().collect::<BTreeSet<_>>() == inv.outputs.iter().collect()
        );
        ensure!(d.env == self.env, "stock/discovery env mismatch");
        let sources = d
            .files
            .into_iter()
            .map(|p| inv.cwd.join(p))
            .collect::<BTreeSet<_>>();
        ensure!(
            sources.contains(&inv.source)
                && sources.iter().all(|p| self.files.contains_key(p))
                && self
                    .files
                    .iter()
                    .all(|(p, (r, _, _))| sources.contains(p) || self.selected.contains(r)),
            "stock/discovery source mismatch"
        );
        Blob::of(&(
            "stock-product-with-separate-binary-discovery/1",
            &self.namespace,
            Blob::bytes(depfile),
        ))
    }
}
