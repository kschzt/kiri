//! What linking a proc macro or a program reads beyond rustc's own inputs.
//!
//! The programs are known before the link: the driver, and the linkers it can
//! find. The files are known after it, from the linker's own dependency file:
//! C runtime objects, libc, native libraries, version scripts and every rlib.
use super::{
    digest::{key, Digests},
    executor::{Request, Text},
    files::at,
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
pub use system::{ENDINGS, VARIABLES};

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
/// The words of all these arguments, and the files with more of them, `@FILE`. The driver
/// or the linker puts the contents in place of the name, also of one in another such file.
fn words(request: &Request) -> (Vec<String>, Vec<PathBuf>) {
    let mut words: Vec<String> = vec![];
    for a in link_args(&request.args) {
        words.push(a.into());
        words.extend(a.split(',').skip(1).map(Into::into));
    }
    let (mut files, mut i) = (vec![], 0);
    while let Some(word) = words.get(i) {
        i += 1;
        let file = word.strip_prefix('@').map(|p| request.cwd.join(p));
        let Some(file) = file.filter(|p| p.is_file() && !files.contains(p)) else {
            continue;
        };
        let text = fs::read(&file).unwrap_or_default();
        for a in unquoted(&String::from_utf8_lossy(&text)) {
            words.extend(a.split(',').map(Into::into));
        }
        files.push(file);
    }
    (words, files)
}
/// The arguments in the text of such a file.
fn unquoted(text: &str) -> Vec<String> {
    let (mut all, mut quote) = (vec![String::new()], None);
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        let last = all.last_mut().unwrap();
        match (c, quote) {
            ('\\', _) => last.extend(rest.next()),
            (_, Some(q)) if c == q => quote = None,
            ('"' | '\'', None) => quote = Some(c),
            (_, None) if c.is_whitespace() => all.push(String::new()),
            _ => last.push(c),
        }
    }
    all.retain(|a| !a.is_empty());
    all
}
/// What decides whether a variable counts, see `system::seen`.
const STRIP: &str = "strip=";
/// Whether one of these options can name a file from the folder of the command.
pub fn names_files(options: &[OsString]) -> bool {
    codegen(options)
        .iter()
        .any(|(_, _, o)| !o.starts_with(STRIP))
}
/// The variables in the key of `programs`, and what they are.
pub fn variables<'a>(
    request: &'a Request,
    driver: &Path,
) -> Vec<(&'static str, Option<&'a OsStr>)> {
    let value = |k: &&'static str| {
        let value = request.var(k);
        (*k, value.filter(|_| system::seen(k, request, driver)))
    };
    system::VARIABLES.iter().map(value).collect()
}
/// All options in `raw` that `programs` looks at.
pub fn options(raw: &[OsString]) -> Vec<OsString> {
    let all = codegen(raw).into_iter().map(|(_, _, o)| o);
    let ours = all.filter(|o| {
        ["linker=", "link-arg=", "link-args=", STRIP]
            .iter()
            .any(|k| o.starts_with(k))
    });
    ours.map(|o| format!("-C{o}").into()).collect()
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
/// What starts when rustc links.
pub struct Programs {
    /// Their contents, and the variables they read.
    pub key: Blob,
    /// The driver and each linker it could start, in search order.
    pub files: Vec<PathBuf>,
    /// Where they look for libraries.
    pub libraries: Vec<PathBuf>,
}
pub fn programs(digests: &Digests, request: &Request, sys: &Path) -> Result<Programs> {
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
    let vars = variables(request, &driver).into_iter();
    let vars: Vec<_> = vars.map(|(_, v)| v.map(Text::from)).collect();
    let mut files = vec![driver];
    let (words, more) = words(request);
    files.extend(system::unlisted(request, &words));
    // The linker does not report these.
    files.extend(more);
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
    files.retain(|p| p.is_file() && seen.insert(p.clone()));
    let contents = files
        .iter()
        .map(|p| Ok((p.strip_prefix(sys).unwrap_or(p), digests.of(p)?)))
        .collect::<Result<Vec<_>>>()?;
    if system::LISTS_ABSENT {
        libraries.clear();
    }
    Ok(Programs {
        key: key(&("kiri/linker/2", contents, vars))?,
        files,
        libraries,
    })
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
    digests.remembered(&("linker-reports/1", programs, choosing(raw)), || {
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
    let (real, out) = (sys.canonicalize()?, at(&u.out, u.out.canonicalize())?);
    // What this compile made itself and leaves there for debuggers. The linker lists paths
    // as they were given, which can lead through a link. A doctest has nothing else there.
    let own = |p: &Path| {
        let name = p.file_name().and_then(OsStr::to_str);
        let here = || p.parent()?.canonicalize().ok();
        (u.alone || name.is_some_and(|n| u.debug_file(n))) && here().as_ref() == Some(&out)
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
/// that was linked; the contents of that file are keyed separately. An object file is only
/// looked for by its full name, so one can only take the place of another with that name.
/// On macOS rustc leaves many beside the libraries, with new names after each compile.
pub fn names(dir: &Path, linked: &BTreeSet<PathBuf>) -> BTreeSet<OsString> {
    let taken = |n: &OsStr| {
        let mut names = linked.iter().filter_map(|p| p.file_name());
        names.any(|l| l.eq_ignore_ascii_case(n))
    };
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|x| ENDINGS.iter().any(|e| x == *e) && (x != "o" || taken(n)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_in_a_file() {
        let text = "-Wl,-x,\"/a b/c\" '-L/d e'\n\t@in\\ side \"it's\"\n";
        let want = ["-Wl,-x,/a b/c", "-L/d e", "@in side", "it's"];
        assert_eq!(unquoted(text), want);
    }
    #[test]
    fn an_object_counts_if_one_with_its_name_was_linked() {
        let dir = tempfile::tempdir().unwrap();
        for n in ["libx.a", "libx.so", "x.o", "app-1.2.rcgu.o", "x.rs"] {
            fs::write(dir.path().join(n), "").unwrap();
        }
        let names = |linked: &str| {
            let linked = [PathBuf::from(linked)].into();
            Vec::from_iter(names(dir.path(), &linked))
        };
        assert_eq!(names("/a/libx.a"), ["libx.a", "libx.so"]);
        assert_eq!(names("/a/x.o"), ["libx.a", "libx.so", "x.o"]);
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
