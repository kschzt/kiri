//! Opt-in local experiment: positive binary depinfo is *not* complete for arbitrary codegen.
//! Contents are nominated by a verified descriptor; current bytes form the lookup key.
use super::{
    completion::Completion, route::Route, rust_inputs::Invocation, tool_selection::memo::Entry,
    verified_store::Backend,
};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
pub(super) fn active() -> bool {
    cfg!(feature = "isolated-depfile-experiment")
        && super::experiment_store()
        && env::var_os("KIRI_PROJECT_REPORTED_INPUTS").as_deref()
            == Some(OsStr::new("stock-product-v1"))
        && env::var_os("KIRI_BINARY_DEP_DISCOVERY").as_deref() == Some(OsStr::new("missing"))
}
fn mask() -> Result<u32> {
    Ok(u32::from_str_radix(
        fs::read_to_string("/proc/self/status")?
            .lines()
            .find_map(|s| s.strip_prefix("Umask:"))
            .context("umask")?
            .trim(),
        8,
    )?)
}
fn selector(tool: &OsStr, raw: &[OsString], r: &Route) -> Result<Blob> {
    let mut e = env::vars_os()
        .filter(|(k, _)| {
            !matches!(
                k.to_str(),
                Some(
                    "KIRI_NATIVE_METRICS"
                        | "KIRI_RUN_ID"
                        | "KIRI_TRY_ID"
                        | "KIRI_STORE_ROLE"
                        | "KIRI_STORE_URL"
                )
            )
        })
        .collect::<Vec<_>>();
    e.sort();
    Blob::of(&(
        "kiri/stock-product-reported-inputs-v1/selector/2",
        env::consts::ARCH,
        tool,
        raw,
        &r.cwd,
        e,
        mask()?,
    ))
}
type Bound = (PathBuf, u32, Blob);
fn bound(p: &Path) -> Result<Bound> {
    let _t = super::clock::span("descriptor_file_hash");
    let real = p.canonicalize()?;
    let f = File::open(p)?;
    let m = f.metadata()?;
    ensure!(m.is_file() && m.len() <= 512 << 20);
    let s = super::tool_cache::stamp(&m);
    let b = Blob::read(&f)?;
    super::clock::bytes("descriptor_full_read", b.size);
    ensure!(
        super::tool_cache::stamp(&f.metadata()?) == s
            && super::tool_cache::stamp(&fs::metadata(p)?) == s
            && p.canonicalize()? == real
    );
    Ok((real, m.mode(), b))
}
#[derive(Serialize, Deserialize)]
pub(super) struct Desc {
    selector: Blob,
    tool: Entry,
    files: BTreeMap<PathBuf, Bound>,

    depfile: Blob,
    selected: BTreeSet<PathBuf>,
    sdk: PathBuf,
    slots: Vec<String>,
}
// Use only current installer-owned tool nominations; never the descriptor's
// prior hash as an answer. Project candidates and all explicit externs keep
// the existing FD-based content check. Reacquire on the install guard.
fn rebound(d: &Desc, i: &Invocation) -> Result<BTreeMap<PathBuf, Bound>> {
    let m = &d.tool.manifest;
    let tools: BTreeSet<_> = m
        .sdk
        .iter()
        .chain(&m.drivers)
        .chain(&m.runtime)
        .chain([&m.compiler, &m.loader, &m.selected_ld])
        .collect();
    let mut rows = BTreeMap::new();
    let mut pending = Vec::new();
    for p in d.files.keys() {
        let real = p
            .canonicalize()
            .with_context(|| format!("missing selected input: {}", p.display()))?;
        let from_sdk = p.parent() == Some(d.sdk.as_path()) && real.starts_with(&d.sdk);
        let allowed = (from_sdk || tools.contains(p))
            && (real.starts_with(m.sysroot.join("lib"))
                || real.starts_with(m.sysroot.join("bin"))
                || ["/usr/lib", "/usr/lib64", "/usr/bin", "/usr/libexec"]
                    .iter()
                    .any(|r| real.starts_with(r)))
            && p != &i.source
            && !i
                .externs
                .iter()
                .any(|(_, x)| x == p || x.canonicalize().ok().as_ref() == Some(&real));
        if !allowed {
            rows.insert(p.clone(), bound(p)?);
            continue;
        }
        let f = File::open(p)?;
        let md = f.metadata()?;
        ensure!(md.is_file() && md.len() <= 512 << 20);
        let st = super::tool_cache::stamp(&md);
        pending.push((p.clone(), real, f, st));
    }
    let keys = pending
        .iter()
        .map(|(_, r, _, s)| (r.clone(), *s))
        .collect::<Vec<_>>();
    let mem = if keys.is_empty() {
        vec![]
    } else {
        super::tool_cache::request(&keys).unwrap_or_else(|_| vec![None; keys.len()])
    };
    ensure!(mem.len() == pending.len());
    for ((p, r, f, s), b) in pending.into_iter().zip(mem) {
        let b = if let Some(b) = b {
            super::clock::bytes("descriptor_owner_bound", b.size);
            b
        } else {
            let _t = super::clock::span("descriptor_file_hash");
            let b = Blob::read(&f)?;
            super::clock::bytes("descriptor_full_read", b.size);
            b
        };
        ensure!(
            super::tool_cache::stamp(&f.metadata()?) == s
                && super::tool_cache::stamp(&fs::metadata(&p)?) == s
                && p.canonicalize()? == r,
            "changed installed file while binding"
        );
        rows.insert(p, (r, s.3, b));
    }
    Ok(rows)
}
impl Desc {
    fn check(&self, sel: &Blob, i: &Invocation, names: &[String]) -> Result<Blob> {
        ensure!(
            self.selector == *sel
                && self.slots == names
                && self.files.contains_key(&i.source)
                && i.externs.iter().all(|(_, p)| self.files.contains_key(p)),
            "crossed descriptor"
        );
        ensure!(
            self.tool.current(),
            "tool selection or earlier tool changed"
        );
        let rows = rebound(self, i)?;
        for (p, prior) in &self.files {
            ensure!(
                rows.get(p) == Some(prior),
                "selected input changed: {}",
                p.display()
            );
        }
        Blob::of(&(
            "kiri/stock-product-reported-inputs-v1/product/1",
            sel,
            &self.tool,
            rows,
            &self.depfile,
            &self.selected,
            names,
        ))
    }
}
fn backend() -> Result<(tokio::runtime::Runtime, Backend)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let db = rt.block_on(Backend::new(
        &env::var("KIRI_STORE_URL")?,
        env::var("KIRI_STORE_ROLE").as_deref() == Ok("writer"),
    ))?;
    Ok((rt, db))
}
pub(super) fn publish(
    r: &Route,
    i: &Invocation,
    tool: &OsStr,
    raw: &[OsString],
    names: &[String],
    files: BTreeSet<PathBuf>,
    sdk: PathBuf,
    depfile: Blob,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<()> {
    let sel = selector(tool, raw, r)?;
    let entry = super::tool_selection::memo::last().context("missing discovery witness")?;
    let selected = files.clone();
    let mut paths = files;
    paths.extend(entry.manifest.nominations().sdk_files.iter().cloned());
    paths.extend(
        entry
            .manifest
            .drivers
            .iter()
            .chain(&entry.manifest.runtime)
            .cloned(),
    );
    paths.extend([
        entry.manifest.compiler.clone(),
        entry.manifest.loader.clone(),
        entry.manifest.selected_ld.clone(),
    ]);
    let files = paths
        .into_iter()
        .map(|p| Ok((p.clone(), bound(&p)?)))
        .collect::<Result<_>>()?;
    let desc = Desc {
        selector: sel.clone(),
        tool: entry,
        files,
        depfile,
        selected,
        sdk,
        slots: names.into(),
    };
    let key = desc.check(&sel, i, names)?;
    let modes = vec![0o666 & !mask()?; names.len()];
    let (rt, db) = backend()?;
    rt.block_on(db.publish_guarded(
        &key.hash,
        names,
        &r.out_dir,
        stdout,
        stderr,
        Some(&modes),
        || {
            ensure!(desc.check(&sel, i, names)? == key);
            Ok(())
        },
    ))?;
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("descriptor.json"),
        serde_json::to_vec(&desc)?,
    )?;
    fs::set_permissions(
        tmp.path().join("descriptor.json"),
        fs::Permissions::from_mode(0o600),
    )?;
    rt.block_on(db.publish(
        &sel.hash,
        &["descriptor.json".into()],
        tmp.path(),
        &[],
        &[],
        Some(&[0o600]),
    ))?;
    note("descriptor_published", &key.hash);
    Ok(())
}
fn note(phase: &str, reason: &str) {
    super::editable::installed_event(
        serde_json::json!({"phase":phase,"detail":reason,"scope":"private-reported-only"}),
    );
}
pub(super) fn lookup(
    r: &Route,
    i: &Invocation,
    tool: &OsStr,
    raw: &[OsString],
    names: &[String],
    outcome: &mut Completion,
) -> Result<Option<i32>> {
    let sel = selector(tool, raw, r)?;
    let (rt, db) = backend()?;
    let tmp = tempfile::tempdir()?;
    let read = {
        let _t = super::clock::span("descriptor_lookup");
        rt.block_on(db.restore(
            &sel.hash,
            &["descriptor.json".into()],
            tmp.path(),
            true,
            Some(&[0o600]),
        ))?
    };
    if read.is_none() {
        note("descriptor_absent", &sel.hash);
        return Ok(None);
    }
    let check = (|| -> Result<_> {
        let _t = super::clock::span("descriptor_validate");
        let d: Desc = serde_json::from_slice(&fs::read(tmp.path().join("descriptor.json"))?)?;
        let k = d.check(&sel, i, names)?;
        Ok((d, k))
    })();
    let (d, k) = match check {
        Ok(v) => v,
        Err(e) => {
            let _ = e;
            note("descriptor_refused", "current_inputs");
            return Ok(None);
        }
    };
    outcome.attempting_restore(&r.out_dir, names)?;
    let modes = vec![0o666 & !mask()?; names.len()];
    let restored = {
        let _t = super::clock::span("descriptor_product_restore");
        rt.block_on(
            db.restore_guarded(&k.hash, names, &r.out_dir, true, Some(&modes), || {
                let _t = super::clock::span("descriptor_install_guard");
                ensure!(d.check(&sel, i, names)? == k);
                Ok(())
            }),
        )?
    };
    if let Some((o, e, ..)) = restored {
        std::io::stdout().write_all(&o)?;
        std::io::stderr().write_all(&e)?;
        note("descriptor_hit", &k.hash);
        return Ok(Some(0));
    }
    outcome.restore_missed();
    note("descriptor_product_absent", &k.hash);
    Ok(None)
}
