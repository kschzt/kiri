//! What linking a proc macro or a program reads beyond rustc's own inputs.
//!
//! The programs are known before the link: the driver, and the linkers it can
//! find. The files are known after it, from the linker's own dependency file:
//! C runtime objects, libc, native libraries, version scripts and every rlib.
use super::{
    digest::{key, Digests},
    executor::Request,
    rustc::{codegen, Unit},
    toolchain::executable,
};
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};

// Each part says the same about the linkers of its system: which programs and variables
// take part, how they are asked for a list of what they read, and how to read that.
#[cfg(target_os = "macos")]
mod apple;
#[cfg(target_os = "macos")]
use apple as system;
#[cfg(not(target_os = "macos"))]
mod gnu;
#[cfg(not(target_os = "macos"))]
use gnu as system;
pub use system::ENDINGS;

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
fn driver(request: &Request) -> Result<PathBuf> {
    let named = codegen(&request.args)
        .into_iter()
        .filter_map(|(_, _, o)| o.strip_prefix("linker="))
        .next_back();
    executable(request, OsStr::new(named.unwrap_or("cc")))
}
/// Directories named by `-L` arguments, for the driver or for the linker.
fn search_args(raw: &[OsString]) -> Vec<PathBuf> {
    let mut words = link_args(raw)
        .into_iter()
        .flat_map(|a| a.strip_prefix("-Wl,").unwrap_or(a).split(','));
    let mut dirs = vec![];
    while let Some(w) = words.next() {
        let named = ["--library-path=", "--library-path", "-L"]
            .iter()
            .find_map(|p| w.strip_prefix(p));
        match named {
            Some("") => dirs.extend(words.next().map(PathBuf::from)),
            Some(d) => dirs.push(d.into()),
            None => (),
        }
    }
    dirs
}
/// Where the driver looks for programs and libraries, in its own words, if it says so.
fn ask(request: &Request, driver: &Path) -> Result<(String, bool)> {
    let o = request
        .start(driver)
        .arg("-print-search-dirs")
        .args(link_args(&request.args))
        .env("LC_ALL", "C")
        .output()?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    Ok((text, o.status.success()))
}
/// Contents of the driver and of each linker it could start, in search order, and the
/// directories in which they look for libraries.
pub fn programs(digests: &Digests, request: &Request, sys: &Path) -> Result<(Blob, Vec<PathBuf>)> {
    let raw = &request.args;
    let driver = driver(request)?;
    let mut names: Vec<String> = system::PROGRAMS.iter().map(|n| (*n).into()).collect();
    let mut dirs = vec![];
    for a in choosing(raw) {
        if let Some(d) = a.strip_prefix("-B") {
            dirs.push(PathBuf::from(d));
        } else if let Some((_, n)) = a.split_once('=') {
            // Joining an absolute path to any directory gives that path.
            names.extend([format!("{}{n}", system::PREFIX), n.to_owned()]);
        }
    }
    let text = system::searched(digests, request, &driver)?;
    let listed = |kind: &str| -> Vec<PathBuf> {
        let line = text.lines().find_map(|l| l.strip_prefix(kind));
        line.into_iter().flat_map(env::split_paths).collect()
    };
    dirs.extend(listed("programs: ="));
    let mut libraries = search_args(raw);
    // The driver counts `-B` and LIBRARY_PATH in, but not what is built into GNU ld.
    for d in listed("libraries: =") {
        if let Ok(rest) = d.strip_prefix("/usr/lib") {
            libraries.push(Path::new("/usr/local/lib").join(rest));
        }
        libraries.push(d);
    }
    dirs.extend(request.split("PATH"));
    let mut files = vec![driver];
    files.extend(system::unlisted(request));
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
        .map(|p| Ok((p.strip_prefix(sys).unwrap_or(p), digests.of(p)?)))
        .collect::<Result<Vec<_>>>()?;
    let vars: Vec<_> = system::VARIABLES.iter().map(|k| request.var(k)).collect();
    if system::LISTS_ABSENT {
        libraries.clear();
    }
    Ok((key(&("kiri/linker/2", files, vars))?, libraries))
}
/// The rustc argument that makes the linker list what it read, or an error if this
/// linker cannot. The list does not change the linked file.
pub fn report(
    digests: &Digests,
    request: &Request,
    programs: &Blob,
    list: &Path,
) -> Result<OsString> {
    let raw = &request.args;
    ensure!(
        !link_args(raw)
            .iter()
            .any(|a| a.contains("dependency-file") || a.contains("dependency_info")),
        "the build asks for its own linker dependency file"
    );
    ensure!(
        !codegen(raw).iter().any(|(_, _, o)| o
            .strip_prefix("linker-flavor=")
            .is_some_and(|f| !f.contains("cc"))),
        "the linker is started without a driver"
    );
    digests.remembered(&("linker-reports/1", programs, choosing(raw)), true, || {
        system::can_list(request, &driver(request)?)?;
        Ok(Blob::bytes(b""))
    })?;
    let mut a = OsString::from("-Clink-arg=");
    a.push(listing(list));
    Ok(a)
}
/// What makes the linker write its list.
fn listing(list: &Path) -> OsString {
    let mut a = OsString::from(system::LIST);
    a.push(list);
    a
}
/// Files the link read, without the toolchain's own, which `compiler` covers. Then those
/// it would have preferred, if the linker tells; see `candidates` for the others.
pub fn consumed(
    u: &Unit,
    sys: &Path,
    list: &[u8],
) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let (read, absent) = system::read(list)?;
    let (real, out) = (sys.canonicalize()?, u.out.canonicalize()?);
    // What this compile made itself and leaves there for debuggers. The linker lists paths
    // as they were given, which can lead through a link.
    let own = |p: &Path| {
        let name = p.file_name().and_then(OsStr::to_str);
        let here = || p.parent()?.canonicalize().ok();
        name.is_some_and(|n| u.debug_file(n)) && here().as_ref() == Some(&out)
    };
    let mut found = BTreeSet::new();
    for p in read {
        let p = u.cwd.join(p);
        if p.starts_with(sys) || p.starts_with(&real) || own(&p) {
            continue;
        }
        found.extend(system::beside(&p));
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
    let absent = absent.into_iter().map(|p| u.cwd.join(p));
    let absent = absent.filter(|p| !p.starts_with(sys) && !p.starts_with(&real));
    Ok((found, absent.collect()))
}
/// Every file that has the name of a linked one and is in `dirs`, where the linker looks. It took
/// the first that fits, and its own list does not say what it would have preferred.
pub fn candidates(dirs: &[PathBuf], linked: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let mut names = BTreeSet::new();
    for n in linked.iter().filter_map(|p| p.file_name()?.to_str()) {
        names.insert(n.to_owned());
        // `-lx` means libx.so or libx.a.
        let stem = n.split_once(".so").map(|v| v.0).or(n.strip_suffix(".a"));
        names.extend(
            stem.iter()
                .flat_map(|s| [format!("{s}.so"), format!("{s}.a")]),
        );
    }
    let mut found = BTreeSet::new();
    for d in dirs {
        found.extend(names.iter().map(|n| d.join(n)).filter(|p| p.is_file()));
    }
    found
}
/// Library names in a search directory. A new one can take the place of the file
/// that was linked; the contents of that file are keyed separately.
pub fn names(dir: &Path) -> BTreeSet<OsString> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|x| ENDINGS.iter().any(|e| x == *e))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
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
    #[test]
    fn search_directories_in_every_spelling() {
        let raw: Vec<OsString> = [
            "-Clink-args=-L/a -L /b",
            "-Clink-arg=-Wl,-L/d,-L,/e,--library-path=/f",
            "-Clink-arg=-L",
            "-Clink-arg=/c",
            "-Clink-arg=-lz",
        ]
        .map(Into::into)
        .into();
        let want = ["/a", "/b", "/d", "/e", "/f", "/c"].map(PathBuf::from);
        assert_eq!(search_args(&raw), want);
    }
}
