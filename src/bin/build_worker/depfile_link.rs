//! Cold native GNU-linker depfile capture. This module deliberately has no
//! store capability: positive linker dependencies alone cannot authorize reuse.
//! Caller selects a checked GNU cc→LLD/BFD invocation BEFORE calling emit_once.
use anyhow::{bail, ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::Command,
};
#[path = "../../trusted_unit_dep_info.rs"]
mod rust_dep;
const MAX: usize = 4 << 20;
pub(super) fn bounded(p: &Path) -> Result<Vec<u8>> {
    let mut f = File::open(p)?.take((MAX + 1) as u64);
    let mut b = Vec::new();
    f.read_to_end(&mut b)?;
    ensure!(b.len() <= MAX, "oversized depfile");
    Ok(b)
}
/// GNU LLD -dependency-file dialect. Accept a bounded *literal* subset only;
/// don't interpret make variables, patterns, directives, escapes or recipes.
fn literal(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && s.len() <= 4096
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._-+@".contains(&c)),
        "unsupported make path"
    );
    Ok(())
}
pub(super) fn linker_deps(data: &[u8], output: &Path) -> Result<Vec<PathBuf>> {
    ensure!(
        data.len() <= MAX && data.ends_with(b"\n"),
        "incomplete linker depfile"
    );
    let text = std::str::from_utf8(data)?.replace("\\\n", " ");
    let mut rows = text.lines().filter(|l| !l.is_empty());
    let (lhs, rhs) = rows
        .next()
        .context("missing linker target")?
        .split_once(':')
        .context("missing colon")?;
    literal(lhs)?;
    ensure!(output.as_os_str() == lhs, "crossed linker output");
    let mut inputs = Vec::new();
    let mut unique = BTreeSet::new();
    for s in rhs.split_ascii_whitespace() {
        literal(s)?;
        ensure!(inputs.len() < 16384, "too many inputs");
        inputs.push(PathBuf::from(s));
        unique.insert(s);
    }
    ensure!(!inputs.is_empty(), "empty linker inputs");
    let mut stubs = BTreeSet::new();
    for row in rows {
        let s = row.strip_suffix(':').context("unexpected linker rule")?;
        literal(s)?;
        ensure!(
            unique.contains(s) && stubs.insert(s),
            "unmatched linker prerequisite"
        );
    }
    ensure!(stubs == unique, "incomplete linker prerequisite stubs");
    Ok(inputs)
}
#[derive(Debug)]
pub(super) struct ObservedFile {
    pub path: PathBuf,
    pub resolved: PathBuf,
    pub mode: u32,
    pub blob: Blob,
}
#[derive(Debug)]
pub(super) struct Report {
    pub source: Vec<PathBuf>,
    pub env: std::collections::BTreeMap<String, Option<String>>,
    pub linker: Vec<PathBuf>,
    pub files: Vec<ObservedFile>,
    pub missing: Vec<PathBuf>,
}
pub(super) fn read_input(path: PathBuf) -> Result<Option<ObservedFile>> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.mode(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let before = file.metadata()?;
    ensure!(before.is_file(), "nonregular file");
    let resolved = path.canonicalize()?;
    let blob = Blob::read(&mut file)?;
    ensure!(
        stamp(&before) == stamp(&file.metadata()?)
            && stamp(&before) == stamp(&fs::metadata(&path)?)
            && path.canonicalize()? == resolved,
        "input changed while reading"
    );
    Ok(Some(ObservedFile {
        path,
        resolved,
        mode: before.mode() & 0o7777,
        blob,
    }))
}
/// Do not silently downgrade an unavailable input to compiler-generated. The
/// caller must independently prove private-output provenance or remain local.
pub(super) fn observe(
    cwd: &Path,
    exe: &Path,
    dep: &Path,
    ld: &Path,
    externs: &[PathBuf],
) -> Result<Report> {
    let rust = rust_dep::parse(&bounded(dep)?)?;
    ensure!(
        rust.outputs.len() == 2
            && rust.outputs.contains(&exe.to_path_buf())
            && rust.outputs.contains(&dep.to_path_buf()),
        "crossed rustc product"
    );
    let linker = linker_deps(&bounded(ld)?, exe)?;
    let mut files = Vec::new();
    let mut missing = Vec::new();
    let names = linker
        .iter()
        .chain(&rust.files)
        .chain(externs)
        .map(|p| cwd.join(p))
        .collect::<BTreeSet<_>>();
    for name in names {
        if let Some(f) = read_input(name.clone())? {
            files.push(f)
        } else {
            missing.push(name)
        }
    }
    Ok(Report {
        source: rust.files,
        env: rust.env,
        linker,
        files,
        missing,
    })
}
pub(super) struct CheckedGnuCc<'a> {
    pub rustc: &'a Path,
    pub args: &'a [OsString],
    pub cwd: &'a Path,
    pub executable: &'a Path,
    pub depfile: &'a Path,
    pub externs: &'a [PathBuf],
}
/// None = not started (may execute original). Once a child starts, return its
/// own status even if collecting its dependencies fails. Forward streams and
/// inherited descriptors directly; never replay a compiler/test verdict.
pub(super) fn emit_once(
    plan: CheckedGnuCc<'_>,
    private_work: &Path,
) -> io::Result<Option<(i32, Result<Report>)>> {
    let tmp = match tempfile::Builder::new()
        .prefix("link-dep-")
        .tempdir_in(private_work)
    {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let ld = tmp.path().join("selected.d");
    let Some(name) = ld.to_str() else {
        return Ok(None);
    };
    if !ld.is_absolute() || literal(name).is_err() {
        return Ok(None);
    }
    let status = Command::new(plan.rustc)
        .args(plan.args)
        .args(["-C", &format!("link-arg=-Wl,--dependency-file={name}")])
        .current_dir(plan.cwd)
        .status()?;
    let rc = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
    let report = (|| {
        if rc != 0 {
            bail!("compiler failed")
        }
        observe(plan.cwd, plan.executable, plan.depfile, &ld, plan.externs)
    })();
    Ok(Some((rc, report)))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_syntax() {
        let bytes = b"/o: \\\n /one \\\n /two\n\n/one:\n\n/two:\n";
        assert_eq!(
            linker_deps(bytes, Path::new("/o")).unwrap(),
            vec![PathBuf::from("/one"), PathBuf::from("/two")]
        );
        for bad in [
            &b"/o: /one\n"[..],
            b"/o: $(x)\n\n$(x):\n",
            b"/other: /one\n\n/one:\n",
            b"/o: /one\n\n/one:\n/extra:\n",
        ] {
            assert!(linker_deps(bad, Path::new("/o")).is_err())
        }
    }
}
