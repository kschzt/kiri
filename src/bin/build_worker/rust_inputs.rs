//! Host-side Rust frontend input proof. No source scanner, extra rustc or
//! diagnostic log. No host is constructed from a depfile, Cargo args or env.
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;

/// Construct only from a producer manifest already verified by the store AND
/// the host for the live generation. Paths are final Cargo slots. dependencies
/// is the complete normal-library closure (direct producer-to-producer edges),
/// not a list guessed from dep-info or package metadata. SDK crates are bound
/// separately in the host's compiler/runtime envelope. No native or macro role.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Producer {
    pub action: Blob,
    pub manifest: Blob,
    pub crate_name: String,
    pub slots: BTreeMap<PathBuf, Blob>,
    pub dependencies: Vec<Blob>,
    #[serde(default)]
    pub sdk_requests: Option<std::collections::BTreeSet<String>>,
}
/// Caller owns a guard valid through use. The namespace pin covers omitted
/// negative source/module paths, metadata, generated roots and implicit SDK
/// inputs of this occurrence, not unrelated workspace members. Producer inputs
/// must be immutable for the duration; fail closed on concurrent membership
/// changes. No requirement to freeze an unrelated Cargo target as a whole.
pub(crate) trait Current {
    fn source_namespace(&self) -> Option<Blob>;
    fn source(&self, path: &Path) -> Result<Option<Blob>>;
    fn env(&self, name: &str) -> Result<Option<String>>;
    fn producer_at(&self, path: &Path) -> Result<Option<Producer>>;
    fn producer(&self, action: &Blob) -> Result<Option<Producer>>;
    fn product_bytes(&self, path: &Path) -> Result<Option<Blob>>;
    /// Complete ordered inventory for this crate in this -L directory (including
    /// dylibs, symlinks, unversioned products and other competing candidates).
    /// None if the host cannot bind the lookup namespace; never use a partial list.
    fn candidates(&self, dir: &Path, name: &str) -> Result<Option<Vec<PathBuf>>>;
}
#[derive(Clone, Debug)]
pub(crate) struct Invocation {
    pub cwd: PathBuf,
    pub source: PathBuf,
    pub outputs: Vec<PathBuf>,
    pub search: Vec<PathBuf>,
    pub externs: Vec<(String, PathBuf)>,
}
/// `--json` values that only choose which messages rustc writes to stderr. Stored
/// results replay stderr, and the whole argument stays in the key. Anything else,
/// such as timings, is left to rustc.
pub(crate) fn json_messages(arg: &str) -> bool {
    arg.strip_prefix("--json=").is_some_and(|v| {
        v.split(',').all(|k| {
            matches!(
                k,
                "diagnostic-short"
                    | "diagnostic-rendered-ansi"
                    | "artifacts"
                    | "future-incompat"
                    | "unused-externs"
                    | "unused-externs-silent"
            )
        })
    })
}
/// Parse only search operands here; the owning dispatcher validates the entire
/// command/role/flags and separately binds its unmodified argv and environment.
pub(crate) struct SearchOperands {
    pub dependency: Vec<PathBuf>,
    pub scopes: Vec<(String, PathBuf)>,
    pub externs: Vec<(String, PathBuf)>,
}
pub(crate) fn operands(args: &[String]) -> Result<SearchOperands> {
    let all = every_operand(args)?;
    // These callers do not bind what a proc macro reads.
    ensure!(
        all.externs.iter().all(|(_, p)| normal(p)),
        "unsupported explicit extern"
    );
    Ok(all)
}
/// Also accepts proc macros.
pub(crate) fn every_operand(args: &[String]) -> Result<SearchOperands> {
    let mut dirs = vec![];
    let mut scopes = vec![];
    let mut edges = vec![];
    let mut names = BTreeSet::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--extern" || a.starts_with("--extern=") {
            let v = a
                .strip_prefix("--extern=")
                .or_else(|| it.next().map(String::as_str))
                .context("missing extern")?;
            let (name, path) = v.split_once('=').context("unbound extern")?;
            let p = PathBuf::from(path);
            ensure!(
                ident(name)
                    && names.insert(name)
                    && absolute(&p)
                    && (normal(&p) || p.extension().is_some_and(|e| e == "so")),
                "unsupported explicit extern"
            );
            edges.push((name.to_owned(), p));
        } else if a.starts_with("-L") {
            let v = if a == "-L" {
                it.next().context("missing search path")?.as_str()
            } else {
                &a[2..]
            };
            let (kind, raw) = ["dependency", "crate", "native", "framework", "all"]
                .iter()
                .find_map(|k| {
                    v.strip_prefix(k)
                        .and_then(|v| v.strip_prefix('='))
                        .map(|raw| (*k, raw))
                })
                .unwrap_or(("all", v));
            ensure!(!raw.is_empty(), "empty compiler search path");
            let p = PathBuf::from(raw);
            scopes.push((kind.to_owned(), p.clone()));
            if kind == "dependency" || kind == "all" {
                dirs.push(p)
            }
        }
    }
    Ok(SearchOperands {
        dependency: dirs,
        scopes,
        externs: edges,
    })
}
fn ident(n: &str) -> bool {
    let mut b = n.bytes();
    b.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}
fn absolute(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}
fn normal(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|v| v.to_str()),
        Some("rlib" | "rmeta")
    )
}
#[derive(Serialize)]
pub(crate) struct Evidence {
    namespace: Blob,
    files: BTreeMap<PathBuf, Blob>,
    env: Blob,
    direct: Vec<(String, PathBuf, Blob)>,
    producers: Vec<Producer>,
    search: Vec<(PathBuf, BTreeMap<String, Vec<PathBuf>>)>,
}
impl Evidence {
    pub(crate) fn pin(&self) -> Result<Blob> {
        Blob::of(&("kiri/rust-frontend-inputs/1", self))
    }
}
/// The cold path uses dep-info only after the actual emitter exited successfully.
/// The reader uses an authenticated parent hint, validated against the SAME
/// occurrence recipe and current source namespace by the caller before use.
pub(crate) fn qualify(v: &impl Current, inv: &Invocation, bytes: &[u8]) -> Result<Evidence> {
    qualified(v, inv, bytes, false)
}
pub(crate) fn qualify_exact(v: &impl Current, inv: &Invocation, bytes: &[u8]) -> Result<Evidence> {
    qualified(v, inv, bytes, true)
}
pub(crate) fn qualified(
    v: &impl Current,
    inv: &Invocation,
    bytes: &[u8],
    exact: bool,
) -> Result<Evidence> {
    ensure!(
        absolute(&inv.cwd)
            && absolute(&inv.source)
            && !inv.outputs.is_empty()
            && inv.outputs.len() <= 16
            && inv.outputs.iter().all(|p| absolute(p))
            && inv.search.len() <= 64
            && inv.externs.len() <= 1024
    );
    ensure!(inv.search.iter().all(|p| absolute(p)));
    let namespace = v.source_namespace().context("unheld source namespace")?;
    namespace.validate()?;
    let d = dep::parse(bytes)?;
    ensure!(
        inv.outputs.len() == d.outputs.len()
            && inv.outputs.iter().collect::<BTreeSet<_>>() == d.outputs.iter().collect(),
        "wrong product dep-info"
    );
    let mut files = BTreeMap::new();
    for name in d.files {
        let p = inv.cwd.join(name);
        ensure!(absolute(&p));
        let b = v.source(&p)?.context("unbound source")?;
        b.validate()?;
        ensure!(files.insert(p, b).is_none());
    }
    ensure!(files.contains_key(&inv.source), "absent crate root");
    for (k, observed) in &d.env {
        ensure!(
            &v.env(k)? == observed,
            "changed compiler environment dependency"
        );
    }
    let env = Blob::of(&d.env)?;
    let mut direct = vec![];
    let mut todo = vec![];
    let mut direct_records = vec![];
    for (name, path) in &inv.externs {
        let row = v
            .producer_at(path)?
            .context("unbound direct extern producer")?;
        ensure!(row.slots.contains_key(path), "wrong extern slot");
        direct.push((name.clone(), path.clone(), row.action.clone()));
        direct_records.push((row.action.clone(), Blob::of(&row)?));
        todo.push(row.action);
    }
    let mut producers = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let mut search = inv
        .search
        .iter()
        .map(|p| (p.clone(), BTreeMap::new()))
        .collect::<Vec<_>>();
    while let Some(k) = todo.pop() {
        if producers.contains_key(&k) {
            continue;
        }
        ensure!(
            producers.len() < 4096 && todo.len() < 65536,
            "oversized producer closure"
        );
        let row = v.producer(&k)?.context("missing transitive producer")?;
        k.validate()?;
        row.manifest.validate()?;
        ensure!(
            row.action == k
                && ident(&row.crate_name)
                && !row.slots.is_empty()
                && row.slots.len() <= 2
                && row.dependencies.len() <= 4096,
            "invalid producer"
        );
        ensure!(
            owners.insert(row.crate_name.clone(), k.clone()).is_none(),
            "multiple producer versions unsupported"
        );
        let mut stems = BTreeSet::new();
        let mut reachable = BTreeSet::new();
        for (path, b) in &row.slots {
            ensure!(absolute(path) && normal(path));
            b.validate()?;
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("unknown product name")?;
            let suffix = stem
                .strip_prefix(&format!("lib{}-", row.crate_name))
                .context("crossed producer filename")?;
            ensure!(!suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_hexdigit()));
            stems.insert((path.parent(), stem));
            ensure!(
                v.product_bytes(path)?.as_ref() == Some(b),
                "changed producer product"
            );
        }
        ensure!(stems.len() == 1, "mismatched metadata/archive pair");
        if exact {
            ensure!(
                row.dependencies.is_empty()
                    && direct
                        .iter()
                        .any(|(_, p, owner)| owner == &row.action && row.slots.contains_key(p)),
                "non-explicit transitive search unsupported"
            );
        } else {
            for (dir, list) in &mut search {
                let matched = v
                    .candidates(dir, &row.crate_name)?
                    .context("unheld dependency search")?;
                ensure!(matched.len() <= 2, "competing dependency product");
                for p in &matched {
                    ensure!(
                        p.parent() == Some(dir.as_path())
                            && row.slots.contains_key(p)
                            && reachable.insert(p.clone()),
                        "competing dependency product"
                    );
                }
                list.insert(row.crate_name.clone(), matched);
            }
            ensure!(
                reachable.len() == row.slots.len(),
                "incomplete dependency search binding"
            );
        }
        todo.extend(row.dependencies.iter().cloned());
        producers.insert(k, row);
    }
    for (k, pin) in direct_records {
        ensure!(
            Blob::of(producers.get(&k).context("missing direct producer")?)? == pin,
            "crossed direct producer record"
        );
    }
    for (_, p, k) in &direct {
        ensure!(
            producers.get(k).is_some_and(|r| r.slots.contains_key(p)),
            "crossed direct producer"
        );
    }
    Ok(Evidence {
        namespace,
        files,
        env,
        direct,
        producers: producers.into_values().collect(),
        search,
    })
}

#[cfg(test)]
mod search_roles {
    use super::*;
    #[test]
    fn json_values_must_be_understood() {
        assert!(json_messages(
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat"
        ));
        assert!(json_messages(
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent"
        ));
        for v in [
            "--json=",
            "--json=artifacts,timings",
            "--json=artifacts,",
            "--json",
        ] {
            assert!(!json_messages(v), "{v}");
        }
    }
    #[test]
    fn kinds_and_order() -> Result<()> {
        let mut a = vec![];
        for k in ["dependency", "crate", "native", "framework", "all", ""] {
            let x = if k == "" {
                "relative".into()
            } else {
                format!("{k}=relative")
            };
            a.extend(["-L".into(), x.clone(), format!("-L{x}")]);
        }
        let r = operands(&a)?;
        assert_eq!(
            r.scopes.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            [
                "dependency",
                "dependency",
                "crate",
                "crate",
                "native",
                "native",
                "framework",
                "framework",
                "all",
                "all",
                "all",
                "all"
            ]
        );
        assert_eq!(r.dependency.len(), 6);
        ensure!(operands(&["-L".into()]).is_err());
        Ok(())
    }
}
