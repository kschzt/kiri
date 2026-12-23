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
    process::Stdio,
};

/// The file that is executed when `request` starts `tool`.
pub fn executable(request: &Request, tool: &OsStr) -> Result<PathBuf> {
    if tool.as_bytes().contains(&b'/') {
        return Ok(request.cwd.join(tool));
    }
    request
        .split("PATH")
        .into_iter()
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
pub fn compiler(digests: &Digests, request: &Request, tools: &[&OsStr]) -> Result<(PathBuf, Blob)> {
    let files = tools
        .iter()
        .map(|t| executable(request, t))
        .collect::<Result<Vec<_>>>()?;
    let make = || ask(digests, request, tools, &files);
    let Some((sys, mut found)) = own(&files).and_then(|s| Some((s.clone(), contents(&s).ok()?)))
    else {
        return make();
    };
    for f in &files {
        found.add(f.clone())?;
    }
    let vars: Vec<_> = request
        .env
        .iter()
        .filter(|(k, _)| k.as_bytes().starts_with(b"RUSTC_") || *k == "SYSROOT")
        .collect();
    let name = (
        "compiler/4",
        tools,
        &sys,
        &found.stamps,
        found.sources,
        vars,
    );
    let known = digests.once(&name, found.settled, make)?;
    // A proxy may be a program too, and can lie next to another toolchain.
    if fs::canonicalize(&known.0)? == sys {
        return Ok(known);
    }
    make()
}
/// The toolchain that all of `files` are compiled programs of. They give the same answer
/// until one of its files changes. What a proxy or a script starts depends on more.
fn own(files: &[PathBuf]) -> Option<PathBuf> {
    let home = |f: &PathBuf| {
        let mut start = [0; 4];
        fs::File::open(f).ok()?.read_exact(&mut start).ok()?;
        let f = fs::canonicalize(f).ok().filter(|_| start == *b"\x7fELF")?;
        let bin = f.parent().filter(|d| d.join("rustc").is_file())?;
        Some(bin.parent()?.to_owned())
    };
    let first = home(files.first()?)?;
    let same = files.iter().all(|f| home(f).as_ref() == Some(&first));
    same.then_some(first)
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
fn ask(
    digests: &Digests,
    request: &Request,
    tools: &[&OsStr],
    files: &[PathBuf],
) -> Result<(PathBuf, Blob)> {
    let front = files
        .iter()
        .map(|f| digests.of(f))
        .collect::<Result<Vec<_>>>()?;
    let o = request
        .start(tools[0])
        .args(&tools[1..])
        .args(["--crate-name", "___", "--print=sysroot", "--print=cfg"])
        .stdin(Stdio::null())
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
