//! Build-owned dependency tables for the implicit roots used by the bounded
//! host frontend. Lookup names come from metadata, not SDK directory membership.
use super::*;
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
#[derive(Serialize, Deserialize)]
struct Root {
    file: PathBuf,
    digest: Blob,
    names: BTreeSet<String>,
}
#[derive(Serialize, Deserialize)]
struct Catalog {
    compiler: PathBuf,
    compiler_digest: Blob,
    roots: BTreeMap<String, Root>,
}
fn pin(p: &Path) -> Result<Blob> {
    Ok(Blob::read(File::open(p)?)?)
}
fn crate_name(s: &str) -> Result<&str> {
    let (n, h) = s.rsplit_once('-').context("metadata crate identity")?;
    ensure!(
        h.len() == 16
            && h.bytes().all(|c| c.is_ascii_hexdigit())
            && !n.is_empty()
            && n.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    );
    Ok(n)
}
/// Executed once by the parent for a build. Only SDK metadata is queried;
/// no project source, product compiler, debugger, or per-unit helper.
pub fn prepare(job: &Path) -> Result<()> {
    let compiler = PathBuf::from(env::var_os("RUSTC").context("compiler")?).canonicalize()?;
    let compiler_digest = pin(&compiler)?;
    let version = Command::new(&compiler).arg("-vV").output()?;
    ensure!(
        version.status.success()
            && String::from_utf8(version.stdout)?
                .lines()
                .any(|l| l == "host: x86_64-unknown-linux-gnu")
    );
    let tl = Command::new(&compiler)
        .args(["--print", "target-libdir"])
        .output()?;
    ensure!(tl.status.success());
    let lib = PathBuf::from(std::str::from_utf8(&tl.stdout)?.trim()).canonicalize()?;
    let mut roots = BTreeMap::new();
    for root in ["core", "std", "test", "compiler_builtins", "panic_unwind"] {
        let mut files = vec![];
        for e in fs::read_dir(&lib)? {
            let e = e?;
            let n = e.file_name();
            let Some(n) = n.to_str() else { continue };
            if n.strip_prefix("lib")
                .and_then(|v| v.strip_suffix(".rmeta"))
                .is_some_and(|v| crate_name(v).ok() == Some(root))
            {
                files.push(e.path())
            }
        }
        ensure!(files.len() == 1, "ambiguous implicit SDK root");
        let file = files.pop().unwrap();
        let digest = pin(&file)?;
        let o = Command::new(&compiler)
            .env("RUSTC_BOOTSTRAP", "1")
            .args(["-Zls=root"])
            .arg(&file)
            .output()?;
        ensure!(o.status.success() && o.stdout.len() < 1 << 20);
        let text = std::str::from_utf8(&o.stdout)?;
        let (info, deps) = text
            .split_once("=External Dependencies=\n")
            .context("SDK crate table")?;
        let name = info
            .lines()
            .find_map(|l| l.strip_prefix("name "))
            .context("SDK crate name")?;
        ensure!(crate_name(name)? == root && info.contains("\nproc_macro false\n"));
        let mut names = BTreeSet::from([root.to_owned()]);
        for (i, line) in deps.trim_end().lines().enumerate() {
            let mut w = line.split_ascii_whitespace();
            ensure!(w.next().and_then(|n| n.parse::<usize>().ok()) == Some(i + 1));
            let n = crate_name(w.next().context("missing crate")?)?;
            ensure!(w.next() == Some("hash"));
            names.insert(n.to_owned());
        }
        ensure!(pin(&file)? == digest);
        roots.insert(
            root.to_owned(),
            Root {
                file,
                digest,
                names,
            },
        );
    }
    ensure!(pin(&compiler)? == compiler_digest);
    fs::write(
        job.join("sdk-requests.json"),
        serde_json::to_vec(&Catalog {
            compiler,
            compiler_digest,
            roots,
        })?,
    )?;
    Ok(())
}
pub fn select(
    job: &Path,
    route: &route::Route,
    root: &Path,
    held: &multiguard::Group,
    extern_rows: impl Iterator<Item = BTreeSet<String>>,
) -> Result<(BTreeSet<String>, Blob)> {
    let c: Catalog = serde_json::from_slice(
        &fs::read(job.join("sdk-requests.json")).context("no verified SDK request metadata")?,
    )?;
    ensure!(route.compiler.canonicalize()? == c.compiler && pin(&c.compiler)? == c.compiler_digest);
    ensure!(held.get(root).is_some()); // Conservative candidate observations, not evidence that rustc requested each root.
    let mut rs = BTreeSet::from(["core".to_owned(), "std".into(), "compiler_builtins".into()]);
    if route.role == "test_harness" {
        rs.insert("test".into());
        rs.insert("panic_unwind".into());
    }
    let mut names = BTreeSet::new();
    let mut pins = vec![];
    for n in &rs {
        let r = c.roots.get(n).context("unknown implicit root")?;
        ensure!(pin(&r.file)? == r.digest);
        names.extend(r.names.iter().cloned());
        pins.push((&r.file, &r.digest));
    }
    for row in extern_rows {
        names.extend(row)
    }
    let key = Blob::of(&(
        "kiri/conservative-sdk-candidates/1",
        &c.compiler_digest,
        &rs,
        pins,
        &names,
    ))?;
    Ok((names, key))
}
