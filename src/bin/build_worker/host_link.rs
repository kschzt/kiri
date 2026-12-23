//! What linking a proc macro or a program reads beyond rustc's own inputs.
//!
//! The programs are known before the link: the driver, and the linkers it can
//! find. The files are known after it, from the linker's own dependency file:
//! C runtime objects, libc, native libraries, version scripts and every rlib.
use super::*;

/// Every argument for the linker driver.
fn link_args(raw: &[OsString]) -> Vec<&str> {
    codegen(raw)
        .into_iter()
        .flat_map(|(_, _, o)| match o.split_once('=') {
            Some(("link-arg", v)) => vec![v],
            Some(("link-args", v)) => v.split_whitespace().collect(),
            _ => vec![],
        })
        .collect()
}
/// Those that choose which linker the driver starts.
fn choosing(raw: &[OsString]) -> Vec<&str> {
    let mut v = link_args(raw);
    v.retain(|a| a.starts_with("-fuse-ld=") || a.starts_with("-B") || a.starts_with("--ld-path="));
    v
}
fn driver(raw: &[OsString]) -> Result<PathBuf> {
    let named = codegen(raw)
        .into_iter()
        .filter_map(|(_, _, o)| o.strip_prefix("linker="))
        .next_back();
    incremental_local::executable(OsStr::new(named.unwrap_or("cc")))
}
/// Contents of the driver and of each linker it could start, in search order.
pub(super) fn programs(raw: &[OsString], sys: &Path) -> Result<Blob> {
    let driver = driver(raw)?;
    let mut names = vec!["ld".to_owned(), "collect2".to_owned()];
    let mut dirs = vec![];
    for a in choosing(raw) {
        if let Some(d) = a.strip_prefix("-B") {
            dirs.push(PathBuf::from(d));
        } else if let Some((_, n)) = a.split_once('=') {
            // Joining an absolute path to any directory gives that path.
            names.extend([format!("ld.{n}"), n.to_owned()]);
        }
    }
    let o = Command::new(&driver)
        .arg("-print-search-dirs")
        .env("LC_ALL", "C")
        .output()?;
    let text = String::from_utf8_lossy(&o.stdout);
    if let Some(v) = text.lines().find_map(|l| l.strip_prefix("programs: =")) {
        dirs.extend(env::split_paths(v));
    }
    dirs.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let mut files = vec![driver];
    // The driver expands these itself, so the linker does not report them.
    files.extend(
        link_args(raw)
            .iter()
            .filter_map(|a| Some(a.strip_prefix('@')?.into())),
    );
    for d in dirs {
        files.extend(names.iter().map(|n| d.join(n)));
    }
    // The toolchain brings its own linker, the default on some targets.
    for e in fs::read_dir(sys.join("lib/rustlib"))? {
        let bin = e?.path().join("bin");
        for d in [bin.join("gcc-ld"), bin] {
            let mut found: Vec<_> = fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect();
            found.sort();
            files.extend(found);
        }
    }
    let mut seen = BTreeSet::new();
    let files = files
        .iter()
        .filter(|p| p.is_file() && seen.insert(*p))
        .map(|p| Ok((p.strip_prefix(sys).unwrap_or(p), digest(p)?)))
        .collect::<Result<Vec<_>>>()?;
    // GNU ld writes LD_RUN_PATH into the program.
    let vars = [
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LIBRARY_PATH",
        "LD_RUN_PATH",
    ]
    .map(env::var_os);
    Blob::of(&("kiri/linker/2", files, vars))
}
/// The rustc argument that makes the linker list what it read, or an error if this
/// linker cannot. The list does not change the linked file.
pub(super) fn report(raw: &[OsString], programs: &Blob, list: &Path) -> Result<OsString> {
    ensure!(
        !link_args(raw).iter().any(|a| a.contains("dependency-file")),
        "the build asks for its own linker dependency file"
    );
    ensure!(
        !codegen(raw).iter().any(|(_, _, o)| o
            .strip_prefix("linker-flavor=")
            .is_some_and(|f| !f.contains("cc"))),
        "the linker is started without a driver"
    );
    remembered(&("linker-reports/1", programs, choosing(raw)), true, || {
        let o = Command::new(driver(raw)?)
            .args(choosing(raw))
            .arg("-Wl,--help")
            .output()?;
        ensure!(
            String::from_utf8_lossy(&o.stdout).contains("--dependency-file"),
            "the linker cannot list its inputs"
        );
        Ok(Blob::bytes(b""))
    })?;
    let mut a = OsString::from("-Clink-arg=-Wl,--dependency-file=");
    a.push(list);
    Ok(a)
}
/// A directory of links to the finished files, for the upload to read and remove.
pub(super) fn keep(u: &Unit) -> Result<PathBuf> {
    let d = tempfile::tempdir_in(&u.out)?;
    for n in &u.slots {
        fs::hard_link(u.out.join(n), d.path().join(n))?;
    }
    Ok(d.keep())
}
/// The first rule of a linker dependency file.
fn prerequisites(text: &str) -> Result<Vec<PathBuf>> {
    let text = text.replace("\\\n", " ");
    let (_, files) = text
        .lines()
        .next()
        .and_then(|l| l.split_once(": "))
        .context("unknown linker dependency file")?;
    Ok(files
        .replace("\\ ", "\0")
        .split_whitespace()
        .map(|p| p.replace('\0', " ").into())
        .collect())
}
/// Files the link read, without the toolchain's own, which `compiler` covers.
pub(super) fn consumed(u: &Unit, sys: &Path, list: &str) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    for p in prerequisites(list)? {
        let p = u.cwd.join(p);
        if p.starts_with(sys) {
            continue;
        }
        if p.exists() {
            found.insert(p);
        } else if p.extension() == Some(OsStr::new("rlib")) {
            // rustc links a temporary copy of some libraries. Key the original.
            let name = p.file_name().context("library name")?;
            let real = u.library_dirs().map(|d| d.join(name)).find(|p| p.exists());
            found.insert(real.context("a linked library is gone")?);
        }
        // Anything else that is gone was rustc's own temporary object.
    }
    Ok(found)
}
/// Library names in a search directory. A new one can take the place of the file
/// that was linked; the contents of that file are keyed separately.
pub(super) fn names(dir: &Path) -> BTreeSet<OsString> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|x| x == "a" || x == "so" || x == "o")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_linker_dialects() {
        let want: Vec<PathBuf> = vec!["/a b".into(), "/c".into()];
        for s in [
            "/o: \\\n  /a\\ b \\\n  /c\n\n/c:\n",
            "/o: /a\\ b \\\n  /c\n",
        ] {
            assert_eq!(prerequisites(s).unwrap(), want);
        }
        assert!(prerequisites("").is_err());
    }
    #[test]
    fn only_linker_choices_select_programs() {
        let raw: Vec<OsString> = [
            "-C",
            "link-arg=-fuse-ld=mold",
            "-Clink-args=-B/x -Wl,-O1",
            "-Clink-arg=-s",
        ]
        .map(Into::into)
        .into();
        assert_eq!(choosing(&raw), ["-fuse-ld=mold", "-B/x"]);
    }
}
