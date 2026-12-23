//! What the compiler and the C tools of this machine are, by their contents.
use super::{
    digest::{key, settled, stamp, Digests, Stamp},
    executor::Request,
};
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

/// The file that is executed when `request` starts `tool`.
pub fn executable(request: &Request, tool: &OsStr) -> Result<PathBuf> {
    find(tool, &request.cwd, request.var("PATH"))
}
/// The file that is executed when a process in `cwd` with this PATH starts `tool`.
pub fn find(tool: &OsStr, cwd: &Path, path: Option<&OsStr>) -> Result<PathBuf> {
    if tool.as_bytes().contains(&b'/') {
        return Ok(cwd.join(tool));
    }
    env::split_paths(path.unwrap_or_default())
        .map(|d| d.join(tool))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
        .context("compiler not found")
}
/// The host libraries of a toolchain, then those of each installed target.
pub fn library_dirs(sys: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = vec![sys.join("lib")];
    for e in fs::read_dir(sys.join("lib/rustlib"))? {
        dirs.push(e?.path().join("lib"));
    }
    Ok(dirs)
}
/// `tool` may be rustc or anything that starts it, such as a script or a version
/// proxy, so the identity has three parts: the file executed, what it reports as
/// its configuration, and the contents of the toolchain it leads to.
pub fn compiler(digests: &Digests, request: &Request, tool: &OsStr) -> Result<(PathBuf, Blob)> {
    let file = executable(request, tool)?;
    let make = || ask(digests, request, tool, &file);
    let Some((sys, mut found)) = own(&file).and_then(|s| Some((s.clone(), contents(&s).ok()?)))
    else {
        return make();
    };
    found.add(file.clone())?;
    let vars: Vec<_> = request
        .env
        .iter()
        .filter(|(k, _)| k.as_bytes().starts_with(b"RUSTC_") || *k == "SYSROOT")
        .collect();
    let name = ("compiler/4", tool, &sys, &found.stamps, found.sources, vars);
    let known = digests.once(&name, found.settled, make)?;
    // A version proxy is a program too, and can lie next to another toolchain.
    if fs::canonicalize(&known.0)? == sys {
        return Ok(known);
    }
    make()
}
/// Whether `request` starts a program of the toolchain `sys` around rustc, as Cargo does
/// for Clippy. Another wrapper can read files that nobody reports.
pub fn part_of(sys: &Path, request: &Request) -> Result<bool> {
    let home = own(&executable(request, &request.program)?);
    Ok(home.is_some() && home == fs::canonicalize(sys).ok())
}
/// The name of the machine that the compiler `id` runs on.
pub fn host(digests: &Digests, request: &Request, id: &Blob) -> Result<String> {
    digests.once(&("host/1", id), true, || {
        let o = request.compiler().arg("-vV").output()?;
        let text = String::from_utf8(o.stdout)?;
        let host = text.lines().find_map(|l| l.strip_prefix("host: "));
        Ok(host.context("the compiler does not name its host")?.into())
    })
}
/// The files that describe `target`, if it is not one that rustc knows by itself.
pub fn described(
    digests: &Digests,
    request: &Request,
    sys: &Path,
    target: &str,
) -> Result<Vec<Blob>> {
    let mut files = vec![sys.join("lib/rustlib").join(target).join("target.json")];
    if target.ends_with(".json") {
        files.push(request.cwd.join(target));
    } else {
        let dirs = request.split("RUST_TARGET_PATH");
        files.extend(
            dirs.iter()
                .map(|d| request.cwd.join(d).join(format!("{target}.json"))),
        );
    }
    let there = files.iter().filter(|p| p.is_file());
    there.map(|p| digests.of(p)).collect()
}
/// The toolchain that `file` is a compiled program of. That one gives the same answer
/// until a file of the toolchain changes. What a script starts depends on more.
fn own(file: &Path) -> Option<PathBuf> {
    let mut start = [0; 4];
    fs::File::open(file).ok()?.read_exact(&mut start).ok()?;
    let file = fs::canonicalize(file)
        .ok()
        .filter(|_| start == *b"\x7fELF")?;
    Some(file.parent()?.parent()?.to_owned())
}
/// The compiler and the libraries of a toolchain.
struct Contents {
    stamps: BTreeMap<PathBuf, Stamp>,
    settled: bool,
    /// With rust-src installed, library spans point at real files.
    sources: bool,
}
impl Contents {
    fn add(&mut self, p: PathBuf) -> Result<()> {
        let m = fs::metadata(&p)?;
        if m.is_file() {
            self.settled &= settled(&m);
            self.stamps.insert(p, stamp(&m));
        }
        Ok(())
    }
}
fn contents(sys: &Path) -> Result<Contents> {
    let mut found = Contents {
        stamps: BTreeMap::new(),
        settled: true,
        sources: sys.join("lib/rustlib/src/rust/library").is_dir(),
    };
    found.add(sys.join("bin/rustc"))?;
    for d in library_dirs(sys)?.into_iter().filter(|d| d.is_dir()) {
        for e in fs::read_dir(d)? {
            found.add(e?.path())?;
        }
    }
    Ok(found)
}
fn ask(digests: &Digests, request: &Request, tool: &OsStr, file: &Path) -> Result<(PathBuf, Blob)> {
    let front = digests.of(file)?;
    let mut question = request.start(tool);
    if tool == request.program && request.wrapped() {
        question = request.compiler();
    }
    let o = question
        .args(["--crate-name", "___", "--print=sysroot", "--print=cfg"])
        .output()?;
    ensure!(o.status.success(), "cannot query the compiler");
    let end = o.stdout.iter().position(|b| *b == b'\n');
    let (sys, cfg) = o.stdout.split_at(end.context("sysroot")?);
    let sys = PathBuf::from(OsString::from_vec(sys.to_vec()));
    let found = contents(&sys)?;
    let name = ("compiler/1", &found.stamps, found.sources);
    let id = digests.once(&name, found.settled, || {
        let all: Vec<_> = found
            .stamps
            .keys()
            .map(|p| Ok((p, digests.of(p)?)))
            .collect::<Result<_>>()?;
        Blob::of(&("compiler/1", all, found.sources))
    })?;
    let id = key(&("compiler/3", front, cfg, id))?;
    Ok((sys, id))
}
/// CC, HOST_CC, CC_x86_64_unknown_linux_gnu, TARGET_CFLAGS and so on.
pub fn c_tool(k: &str) -> bool {
    let k = k
        .strip_prefix("HOST_")
        .or_else(|| k.strip_prefix("TARGET_"))
        .unwrap_or(k);
    [
        "CC",
        "CXX",
        "CPP",
        "AR",
        "AS",
        "LD",
        "NM",
        "RANLIB",
        "CFLAGS",
        "CXXFLAGS",
        "CPPFLAGS",
        "ASFLAGS",
        "ARFLAGS",
        "LDFLAGS",
        "CMAKE",
        "PKG_CONFIG",
    ]
    .iter()
    .any(|t| {
        k.strip_prefix(t)
            .is_some_and(|r| r.is_empty() || r.starts_with('_'))
    })
}
/// The tools a script is likely to start, as this machine provides them: the usual
/// names on PATH, those named by variables, and the list of installed packages,
/// which stands for headers, libraries and the parts behind a compiler driver.
pub fn tools(digests: &Digests, request: &Request) -> Result<BTreeMap<PathBuf, Blob>> {
    let mut names: BTreeSet<OsString> = [
        "cc",
        "c++",
        "gcc",
        "g++",
        "clang",
        "clang++",
        "as",
        "ld",
        "ar",
        "ranlib",
        "nasm",
        "pkg-config",
        "cmake",
        "make",
        "ninja",
        "perl",
        "python3",
        "protoc",
    ]
    .iter()
    .map(Into::into)
    .collect();
    let mut files: BTreeSet<PathBuf> = [
        "/var/lib/dpkg/status",
        "/lib/apk/db/installed",
        "/var/lib/rpm/rpmdb.sqlite",
        "/usr/lib/sysimage/rpm/rpmdb.sqlite",
    ]
    .iter()
    .map(Into::into)
    .collect();
    for (k, v) in &request.env {
        let Some(k) = k.to_str().filter(|k| c_tool(k)) else {
            continue;
        };
        if k.contains("PKG_CONFIG") && (k.contains("PATH") || k.contains("LIBDIR")) {
            for d in env::split_paths(v) {
                for e in fs::read_dir(d).into_iter().flatten().flatten() {
                    files.insert(e.path());
                }
            }
        } else if !k.contains("FLAGS") {
            names.extend(v.to_string_lossy().split_whitespace().map(Into::into));
        }
    }
    let dirs = request.split("PATH");
    for n in names {
        // A name with a slash ignores the directory it is joined to.
        files.extend(dirs.iter().map(|d| d.join(&n)).find(|p| p.is_file()));
    }
    files
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let b = digests.of(&p)?;
            Ok((p, b))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(cwd: &Path, env: Vec<(OsString, OsString)>) -> Request {
        Request {
            program: "rustc".into(),
            args: vec![],
            cwd: cwd.into(),
            env: env.into_iter().collect(),
            script: false,
            id: String::new(),
            watch: None,
            announced: false,
        }
    }
    #[test]
    fn a_target_is_known_by_its_description() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (digests, at) = (Digests::new(None), dir.path());
        let vars = vec![("RUST_TARGET_PATH".into(), at.into())];
        let (plain, named) = (request(at, vec![]), request(at, vars));
        let ask = |r: &Request, t: &str| described(&digests, r, &at.join("sys"), t);
        assert!(ask(&named, "own")?.is_empty());
        fs::write(at.join("own.json"), "one")?;
        let one = ask(&named, "own")?;
        assert_eq!((one.len(), &one), (1, &ask(&plain, "own.json")?));
        // Without the variable, rustc looks in the directory it runs in.
        assert_eq!(one, ask(&plain, "own")?);
        fs::write(at.join("own.json"), "another")?;
        assert_ne!(one, ask(&named, "own")?);
        Ok(())
    }
}
