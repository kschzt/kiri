//! Reconcile the complete external file list, not a table of CRT basenames.
use super::native_search::group_search::Groups;
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
fn stamp(p: &Path) -> Result<(u64, u64, u64, u32, i64, i64)> {
    let m = p.metadata()?;
    Ok((
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}
fn pin(p: &Path) -> Result<(PathBuf, u32, Blob)> {
    let _tim = crate::worker::clock::span("native_hash");
    let a = stamp(p)?;
    let real = p.canonicalize()?;
    let f = File::open(p)?;
    let m = f.metadata()?;
    ensure!(m.is_file() && (m.dev(), m.ino()) == (a.0, a.1));
    super::clock::bytes("native_input", m.len());
    let b = Blob::read(f)?;
    ensure!(b.size == a.2 && stamp(p)? == a && p.canonicalize()? == real);
    Ok((real, a.3, b))
}
fn query(cc: &Path, flags: &[String], opt: &str) -> Result<String> {
    let o = Command::new(cc)
        .args(flags)
        .arg(opt)
        .env("LC_ALL", "C")
        .output()?;
    ensure!(o.status.success(), "driver query failed");
    Ok(String::from_utf8(o.stdout)?.trim().to_owned())
}
pub(super) fn driver_dirs(cc: &Path, cc_args: &[String]) -> Result<Vec<PathBuf>> {
    let _tim = crate::worker::clock::span("driver_query");
    let mut flags = Vec::new();
    for a in cc_args {
        if a.starts_with("-B/") || matches!(a.as_str(), "-m64" | "-fuse-ld=lld") {
            flags.push(a.clone());
        } else {
            ensure!(
                !a.starts_with("--sysroot") && !a.starts_with("-specs") && a != "-B",
                "unmodeled driver search option"
            );
        }
    }
    let search = query(cc, &flags, "-print-search-dirs")?;
    let dirs = std::env::split_paths(
        search
            .lines()
            .find_map(|s| s.strip_prefix("libraries: ="))
            .context("GCC library search order")?,
    )
    .collect::<Vec<_>>();
    ensure!(!dirs.is_empty() && dirs.iter().all(|d| d.is_absolute()));
    Ok(dirs)
}
pub(super) fn reconcile(
    dirs: &[PathBuf],
    cc_args: &[String],
    lld: &[String],
    raw: &[String],
    external: &[PathBuf],
    g: &Groups,
) -> Result<(Blob, usize, usize)> {
    let _t = crate::worker::clock::span("driver_reconcile");
    let grouped = g
        .selections()
        .map(|(_, r)| r.to_owned())
        .collect::<BTreeSet<_>>();
    let explicit = raw
        .windows(2)
        .filter(|a| a[0] == "-C")
        .filter_map(|a| a[1].strip_prefix("link-arg="))
        .filter_map(|v| Path::new(v).canonicalize().ok())
        .collect::<BTreeSet<_>>();
    let mut unresolved = Vec::new();
    let mut rows = Vec::new();
    let mut negatives = 0;
    let mut represented = BTreeSet::new();
    for (pos, s) in lld.iter().enumerate() {
        if !Path::new(s).is_absolute() {
            continue;
        }
        let arg = Path::new(s);
        let Ok(resolved) = arg.canonicalize() else {
            continue;
        };
        if grouped.contains(&resolved) {
            continue;
        }
        if !external
            .iter()
            .any(|e| e.canonicalize().ok().as_ref() == Some(&resolved))
        {
            continue;
        }
        let row = (|| -> Result<_> {
            let mut earlier = vec![];
            let kind = if explicit.contains(&resolved)
                && cc_args
                    .iter()
                    .any(|a| Path::new(a).canonicalize().ok().as_ref() == Some(&resolved))
            {
                "explicit"
            } else {
                ensure!(
                    !cc_args.iter().any(|a| a == s),
                    "compiler-supplied operand without verified selection"
                );
                let name = arg
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("driver operand")?;
                let mut found = false;
                for d in dirs {
                    let p = d.join(name);
                    match p.symlink_metadata() {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => earlier.push(p),
                        Ok(_) => {
                            ensure!(p.canonicalize()? == resolved, "earlier driver candidate");
                            found = true;
                            break;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                ensure!(found, "not selected by driver search");
                "driver"
            };
            Ok((pos, kind, arg.to_owned(), pin(arg)?, earlier))
        })();
        match row {
            Ok(row) => {
                negatives += row.4.len();
                rows.push(row);
                represented.insert(resolved);
            }
            Err(e) => unresolved.push(format!("{}: {e:#}", arg.display())),
        }
    }
    for p in external {
        let r = p.canonicalize()?;
        if !grouped.contains(&r) && !represented.contains(&r) {
            unresolved.push(format!("{}: no verified ordered operand", p.display()));
        }
    }
    ensure!(
        unresolved.is_empty(),
        "unclassified external operands: {}",
        unresolved.join("; ")
    );
    Ok((
        Blob::of(&("kiri/ordered-native-files/1", dirs, &rows))?,
        rows.len(),
        negatives,
    ))
}
