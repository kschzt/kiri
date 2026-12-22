//! Per-Cargo-run producer evidence for a bounded, ordinary rlib generation.
//! Index rows locate evidence only; read both verified CAS files and compare
//! with the leased in-place Cargo files before constructing frontend authority.
use super::{
    multiguard::Group,
    route::Route,
    rust_inputs::{self as front, Current, Invocation, Producer},
    verified_store::Backend,
};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;
fn key(k: &Blob) -> Result<Blob> {
    Blob::of(&("kiri/isolated-reported-dso-compiler-files/1", &k.hash))
}
fn cas(store: &Path, p: &Blob) -> Result<Vec<u8>> {
    p.validate()?;
    ensure!(p.size < 128 << 20);
    let raw = fs::read(store.join("objects").join(format!("{}-{}", p.hash, p.size)))?;
    ensure!(Blob::bytes(&raw) == *p);
    Ok(raw)
}
fn manifest(store: &Path, action: &Blob) -> Result<(Blob, serde_json::Value)> {
    let k = key(action)?;
    let pin: Blob = serde_json::from_slice(&fs::read(
        store.join("entries").join(format!("{}-{}", k.hash, k.size)),
    )?)?;
    let m: serde_json::Value = serde_json::from_slice(&cas(store, &pin)?)?;
    ensure!(
        m["action"] == serde_json::to_value(k)?
            && m["format"] == "kiri/isolated-reported-dso-compiler-files/1"
    );
    Ok((pin, m))
}
fn locator(path: &Path) -> Result<String> {
    Ok(Blob::of(&("kiri/current-extern-slot/1", path))?.hash)
}
fn publish_once(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut f = tempfile::NamedTempFile::new_in(path.parent().context("parent")?)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist_noclobber(path)?;
    Ok(())
}
pub(super) fn record(
    job: &Path,
    db: &Backend,
    rt: &tokio::runtime::Runtime,
    out: &Path,
    name: &str,
    action: Blob,
    ns: &[String],
    stdout: &[u8],
    stderr: &[u8],
) -> Result<()> {
    let mut held = Group::new()?;
    record_held(
        job, db, rt, out, name, action, ns, stdout, stderr, &mut held, None,
    )
}
pub(super) fn record_held(
    job: &Path,
    db: &Backend,
    rt: &tokio::runtime::Runtime,
    out: &Path,
    name: &str,
    action: Blob,
    ns: &[String],
    stdout: &[u8],
    stderr: &[u8],
    held: &mut Group,
    sdk_requests: Option<&BTreeSet<String>>,
) -> Result<()> {
    // This entrypoint is called only after verified rc0 for a matched lib invocation.
    ensure!(
        ns.len() == 3
            && ns[0].ends_with(".d")
            && ns[1].ends_with(".rmeta")
            && ns[2].ends_with(".rlib")
    );
    let mut expected = BTreeMap::new();
    for n in ns {
        let p = out.join(n);
        expected.insert(p.clone(), held.pin(&p)?);
    }
    let modes = ns
        .iter()
        .map(|n| Ok(out.join(n).metadata()?.mode() & 0o7777))
        .collect::<Result<Vec<_>>>()?;
    rt.block_on(db.publish(&action.hash, ns, out, stdout, stderr, Some(&modes)))?;
    held.check()?;
    let (pin, m) = manifest(&job.join("cas"), &action)?;
    let mut slots = BTreeMap::new();
    for row in m["files"].as_array().context("products")? {
        let n = row["name"].as_str().context("name")?;
        ensure!(ns.iter().any(|a| a == n));
        let p = out.join(n);
        let b: Blob = serde_json::from_value(row["contents"].clone())?;
        ensure!(expected.get(&p) == Some(&b));
        cas(&job.join("cas"), &b)?;
        if n.ends_with(".rmeta") || n.ends_with(".rlib") {
            ensure!(slots.insert(p, b).is_none());
        }
    }
    ensure!(slots.len() == 2);
    let p = Producer {
        action: action.clone(),
        manifest: pin,
        crate_name: name.into(),
        slots,
        dependencies: vec![],
        sdk_requests: sdk_requests.cloned(),
    };
    let bytes = serde_json::to_vec(&p)?;
    for path in p.slots.keys() {
        publish_once(&job.join(locator(path)?), &bytes)?;
    }
    Ok(())
}
#[derive(Serialize, Deserialize)]
pub(super) struct Hint {
    pub dep: Vec<u8>,
    pub external: Vec<PathBuf>,
    #[serde(default)]
    pub lld: Vec<String>,
    #[serde(default)]
    pub cc_args: Vec<String>,
}
pub(super) struct Live {
    ordinary: bool,
    pub held: Group,
    pub namespace: Blob,
    pub sdk_requests: BTreeSet<String>,
    rows: BTreeMap<Blob, Producer>,
    direct: BTreeMap<PathBuf, Blob>,
    search: BTreeMap<(PathBuf, String), Vec<PathBuf>>,
}
/// Harness observations of explicit files, never producer receipts. A linker
/// depfile and ordered native resolver separately bind the final link inputs.
pub(super) struct HarnessFiles {
    pub held: Group,
    direct: Vec<(String, PathBuf, PathBuf, u32, Blob)>,
}
impl HarnessFiles {
    pub fn new(inv: &Invocation) -> Result<Self> {
        let mut held = Group::new()?;
        held.pin(&inv.source)?;
        let mut direct = vec![];
        for (name, path) in &inv.externs {
            let real = path.canonicalize()?;
            ensure!(path == &real, "redirected explicit extern");
            let blob = held.pin(&real)?;
            direct.push((
                name.clone(),
                path.clone(),
                real,
                path.metadata()?.mode() & 0o7777,
                blob,
            ));
        }
        held.check()?;
        Ok(Self { held, direct })
    }
    pub fn evidence(&self, inv: &Invocation, bytes: &[u8]) -> Result<Blob> {
        self.held.check()?;
        let d = dep::parse(bytes)?;
        ensure!(
            inv.outputs.len() == d.outputs.len()
                && inv.outputs.iter().collect::<BTreeSet<_>>() == d.outputs.iter().collect(),
            "crossed harness depfile"
        );
        let mut inputs = BTreeMap::new();
        for n in d.files {
            let p = inv.cwd.join(n);
            let file = File::open(&p)?;
            let m = file.metadata()?;
            let r = p.canonicalize()?;
            let b = Blob::read(&file)?;
            let now = p.metadata()?;
            ensure!(
                r == p.canonicalize()?
                    && m.is_file()
                    && m.dev() == now.dev()
                    && m.ino() == now.ino()
                    && m.ctime() == now.ctime()
                    && m.ctime_nsec() == now.ctime_nsec()
                    && b.size == now.len()
            );
            inputs.insert(p, (r, m.mode() & 0o7777, b));
        }
        ensure!(inputs.contains_key(&inv.source));
        for (n, expected) in &d.env {
            let actual = match env::var(n) {
                Ok(v) => Some(v),
                Err(env::VarError::NotPresent) => None,
                Err(e) => return Err(e.into()),
            };
            ensure!(&actual == expected, "changed environment input");
        }
        self.held.check()?;
        Blob::of(&(
            "isolated/harness-selected-externs/1",
            inputs,
            &d.env,
            &self.direct,
        ))
    }
}
impl Live {
    pub fn new(route: &Route, inv: &Invocation, job: &Path) -> Result<Self> {
        Self::build(route, inv, job, false)
    }
    pub fn ordinary(route: &Route, inv: &Invocation, job: &Path) -> Result<Self> {
        Self::build(route, inv, job, true)
    }
    fn build(route: &Route, inv: &Invocation, job: &Path, ordinary: bool) -> Result<Self> {
        let mut held = Group::new()?;
        let root_pin = held.pin(&inv.source)?;
        let namespace = Blob::of(&("kiri/observed-crate-root/1", &inv.source, root_pin))?;
        let mut rows = BTreeMap::new();
        let mut direct = BTreeMap::new();
        let search = BTreeMap::new();
        for (_, path) in &inv.externs {
            let row: Producer = serde_json::from_slice(
                &fs::read(job.join(locator(path)?)).context("no live producer registration")?,
            )?;
            let (mp, m) = manifest(&job.join("cas"), &row.action)?;
            ensure!(
                mp == row.manifest && row.dependencies.is_empty() && row.slots.contains_key(path)
            );
            for (p, b) in &row.slots {
                ensure!(p.parent() == Some(route.out_dir.as_path()) && held.pin(p)? == *b);
                let n = p.file_name().unwrap().to_str().unwrap();
                let fr = m["files"]
                    .as_array()
                    .context("producer record")?
                    .iter()
                    .find(|f| f["name"] == n)
                    .context("crossed producer slot")?;
                ensure!(fr["contents"] == serde_json::to_value(b)?);
                cas(&job.join("cas"), b)?;
                direct.insert(p.clone(), row.action.clone());
            }
            rows.insert(row.action.clone(), row);
        }
        // This native pilot has a sealed, pinned SDK. Any possible competing SDK
        // crate in a mutable dependency root must stay absent for the whole use.
        let parents = rows
            .values()
            .map(|r| {
                r.sdk_requests
                    .clone()
                    .context("missing producer request set")
            })
            .collect::<Result<Vec<_>>>()?;
        let (sdk_requests, requests_pin) =
            super::crate_requests::select(job, route, &inv.source, &held, parents.into_iter())?;
        let namespace = Blob::of(&("kiri/held-actual-sdk-requests/1", namespace, requests_pin))?;
        super::editable::installed_event(
            serde_json::json!({"phase":"unit_requests","sdk":sdk_requests,"explicit":inv.externs.iter().map(|p|&p.0).collect::<Vec<_>>(),"search_dirs":inv.search.len()}),
        );
        held.check()?;
        Ok(Self {
            ordinary,
            held,
            namespace,
            sdk_requests,
            rows,
            direct,
            search,
        })
    }
    pub fn evidence(&self, inv: &Invocation, b: &[u8]) -> Result<Blob> {
        // The frontend pins actual depfile bytes, declared env and selected externs.
        // These are observations, not proof that codegen had no other inputs.
        let reported = front::qualify_exact(self, inv, b)?.pin()?;
        self.held.check()?;
        ensure!(
            cfg!(feature = "isolated-depfile-experiment") && super::experiment_store(),
            "unverified compiler/assembler input closure"
        );
        Ok(reported)
    }

    pub fn explicit_slot(&self, p: &Path) -> bool {
        self.direct.contains_key(p)
    }
}
impl Current for Live {
    fn source_namespace(&self) -> Option<Blob> {
        self.held.check().ok()?;
        Some(self.namespace.clone())
    }
    fn source(&self, p: &Path) -> Result<Option<Blob>> {
        self.held.check()?;
        let mut f = File::open(p)?;
        let b = Blob::read(&mut f)?;
        super::clock::bytes("dep_source", b.size);
        let m = f.metadata()?;
        let n = fs::metadata(p)?;
        ensure!(
            m.is_file()
                && m.dev() == n.dev()
                && m.ino() == n.ino()
                && m.size() == n.size()
                && m.ctime() == n.ctime()
                && m.ctime_nsec() == n.ctime_nsec()
        );
        Ok(Some(b))
    }
    fn env(&self, n: &str) -> Result<Option<String>> {
        match env::var(n) {
            Ok(v) => Ok(Some(v)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn producer_at(&self, p: &Path) -> Result<Option<Producer>> {
        Ok(self.direct.get(p).and_then(|k| self.rows.get(k)).cloned())
    }
    fn producer(&self, k: &Blob) -> Result<Option<Producer>> {
        Ok(self.rows.get(k).cloned())
    }
    fn product_bytes(&self, p: &Path) -> Result<Option<Blob>> {
        self.held.check()?;
        Ok(self.held.get(p))
    }
    fn candidates(&self, d: &Path, n: &str) -> Result<Option<Vec<PathBuf>>> {
        self.held.check()?;
        Ok(self.search.get(&(d.into(), n.into())).cloned())
    }
}
pub(super) fn verify_producer_dep(path: &Path, inv: &Invocation, live: &Live) -> Result<()> {
    let bytes = fs::read(path)?;
    live.evidence(inv, &bytes)?;
    ensure!(dep::parse(&bytes)?.env.is_empty());
    Ok(())
}

pub(super) fn missing_locator(job: &Path, inv: &Invocation) -> Result<bool> {
    let mut missing = false;
    for (_, p) in &inv.externs {
        match job.join(locator(p)?).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing = true,
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(m.is_file(), "bad producer locator"),
        }
    }
    Ok(missing)
}
