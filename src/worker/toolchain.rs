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
/// What Cargo starts as `tool` if nobody chose another: behind rustup, the toolchain's own.
pub fn by_default(request: &Request, tool: &str) -> PathBuf {
    let behind_rustup = || -> Option<PathBuf> {
        let toolchain = request.var("RUSTUP_TOOLCHAIN")?;
        let size = |t: &str| Some(executable(request, t.as_ref()).ok()?.metadata().ok()?.len());
        if size(tool)? != size("rustup")? {
            return None;
        }
        let home = request.var("RUSTUP_HOME").map(PathBuf::from);
        let home = home.or_else(|| Some(Path::new(request.var("HOME")?).join(".rustup")))?;
        let bin = home.join("toolchains").join(toolchain).join("bin");
        Some(bin.join(tool)).filter(|p| p.exists())
    };
    behind_rustup().unwrap_or_else(|| tool.into())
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
