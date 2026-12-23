//! Isolated measurement only. One non-product metadata discovery, then the original
//! unchanged Cargo compiler invocation on a miss. Never synthesize Cargo's depfile.
use super::dep;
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
/// `-L native` directories can change an rlib only by supplying a static library
/// that rustc copies into it. Prove from the product that none was copied.
struct NativeSearch {
    dirs: Vec<PathBuf>,
    /// This compile's `-C extra-filename`, which marks its own objects.
    suffix: Option<String>,
}
impl NativeSearch {
    fn absent_from(&self, rlib: &Path) -> Result<()> {
        let suffix = self.suffix.as_ref().context("unmarked compiler objects")?;
        for (name, _) in crate::host::archive(&fs::read(rlib)?)? {
            // rustc's own members: its metadata and this compile's codegen units.
            ensure!(
                name.starts_with(b"lib.rmeta")
                    || (name.ends_with(b".rcgu.o")
                        && name.windows(suffix.len()).any(|w| w == suffix.as_bytes())),
                "bundled native library input"
            );
        }
        // Bundling an archive with no members leaves no trace in the product.
        for dir in &self.dirs {
            let entries = match fs::read_dir(dir) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for e in entries {
                let p = e?.path();
                if p.is_file() && p.metadata()?.len() < 4096 {
                    let b = fs::read(&p)?;
                    ensure!(
                        !b.starts_with(b"!<arch>\n") || !crate::host::archive(&b)?.is_empty(),
                        "empty native library candidate"
                    );
                }
            }
        }
        Ok(())
    }
}
pub(super) struct Observation {
    pub held: Group,
    native: NativeSearch,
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
        let native = NativeSearch {
            dirs: scopes
                .iter()
                .filter(|(k, _)| k == "native")
                .map(|(_, p)| inv.cwd.join(p))
                .collect(),
            suffix: raw
                .iter()
                .find_map(|a| a.to_str()?.strip_prefix("extra-filename="))
                .filter(|v| !v.is_empty())
                .map(|v| format!("{v}.")),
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
            native,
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
    /// Call on the finished product, before publication.
    pub fn no_native_inputs(&self, rlib: &Path) -> Result<()> {
        if self.native.dirs.is_empty() {
            return Ok(());
        }
        self.native.absent_from(rlib)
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
