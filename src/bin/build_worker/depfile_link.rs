//! Cold native GNU-linker depfile capture. This module deliberately has no
//! store capability: positive linker dependencies alone cannot authorize reuse.
//! Caller selects a checked GNU cc→LLD/BFD invocation before the compiler starts.
use super::dep as rust_dep;
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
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
pub(super) struct Report {
    pub linker: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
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
    let names = linker
        .iter()
        .chain(&rust.files)
        .chain(externs)
        .map(|p| cwd.join(p))
        .collect::<BTreeSet<_>>();
    let missing = names.into_iter().filter(|p| !p.exists()).collect();
    Ok(Report { linker, missing })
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
