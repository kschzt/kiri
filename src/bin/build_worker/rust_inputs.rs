//! Compiler arguments that name input files.
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug)]
pub(crate) struct Invocation {
    pub cwd: PathBuf,
    pub source: PathBuf,
    pub outputs: Vec<PathBuf>,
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
        } else if let Some(joined) = a.strip_prefix("-L") {
            let v = if joined.is_empty() {
                it.next().context("missing search path")?.as_str()
            } else {
                joined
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
            let x = if k.is_empty() {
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
