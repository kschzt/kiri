//! What the compiler and the C tools of this machine are, by their contents.
use super::{
    digest::{each, key, settled, stamp, Digests, Stamp},
    executor::{Request, Text},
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
    sync::Mutex,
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
        // An entry can be relative, and an empty one is the folder itself.
        .map(|d| cwd.join(d).join(tool))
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
/// What each compiler was that this process has asked for, and the files that this depends on.
static KNOWN: Mutex<BTreeMap<Question, Known>> = Mutex::new(BTreeMap::new());
type Known = (Contents, (PathBuf, Blob));
/// The tool as it was named, its file, and the variables that count.
type Question = (OsString, PathBuf, Vec<(OsString, OsString)>);
fn question(request: &Request, tool: &OsStr) -> Result<Question> {
    let counts = |k: &OsStr| k.as_bytes().starts_with(b"RUSTC_") || k == "SYSROOT";
    let vars = request.env.iter().filter(|(k, _)| counts(k));
    let vars = vars.map(|(k, v)| (k.clone(), v.clone())).collect();
    Ok((tool.into(), executable(request, tool)?, vars))
}
/// `tool` may be rustc or anything that starts it, such as a script or a version
/// proxy, so the identity has three parts: the file executed, what it reports as
/// its configuration, and the contents of the toolchain it leads to.
pub fn compiler(digests: &Digests, request: &Request, tool: &OsStr) -> Result<(PathBuf, Blob)> {
    let question = question(request, tool)?;
    let file = &question.1;
    let make = || ask(digests, request, tool, file);
    let Some((sys, found)) = around(file) else {
        return make();
    };
    let vars = question.2.iter();
    let vars: Vec<(Text, Text)> = vars.map(|(k, v)| (k.into(), v.into())).collect();
    let name = (
        "compiler/4",
        Text::from(tool),
        &sys,
        &found.stamps,
        found.sources,
        vars,
    );
    let known = digests.once(&name, found.settled, make)?;
    // A version proxy is a program too, and can lie next to another toolchain.
    if fs::canonicalize(&known.0)? != sys {
        return make();
    }
    if found.settled {
        let known = (found, known.clone());
        KNOWN.lock().unwrap().insert(question, known);
    }
    Ok(known)
}
/// The same without looking at its files again, if this process knows it. Every compile of a build
/// has the same one, and waits for the answer. True: ask `is_same_compiler` before it counts.
pub fn known_compiler(
    digests: &Digests,
    request: &Request,
    tool: &OsStr,
) -> Result<((PathBuf, Blob), bool)> {
    let question = question(request, tool)?;
    let known = KNOWN.lock().unwrap().get(&question).map(|k| k.1.clone());
    match known {
        Some(known) => Ok((known, true)),
        None => Ok((compiler(digests, request, tool)?, false)),
    }
}
/// Whether `tool` is still the compiler `id`.
pub fn is_same_compiler(
    digests: &Digests,
    request: &Request,
    tool: &OsStr,
    id: &Blob,
) -> Result<bool> {
    let question = question(request, tool)?;
    let now = around(&question.1).map(|(_, now)| now);
    {
        let mut known = KNOWN.lock().unwrap();
        let then = known.get(&question).filter(|(_, (_, then))| then == id);
        if then.is_some_and(|(then, _)| now.as_ref() == Some(then)) {
            return Ok(true);
        }
        known.remove(&question);
    }
    // A link to one of its files moves a time too, and changes nothing.
    Ok(compiler(digests, request, tool)?.1 == *id)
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
/// The files that describe `target`, if it is not one that rustc knows by itself, and the
/// programs with which it makes import libraries for Windows, as part of a library.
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
    files.retain(|p| p.is_file());
    if target.contains("-windows-gnu") || !files.is_empty() {
        let kinds = [
            "x86_64-w64-mingw32-",
            "i686-w64-mingw32-",
            "aarch64-w64-mingw32-",
            "",
        ];
        let names = kinds
            .iter()
            .flat_map(|k| ["dlltool", "as"].map(|n| format!("{k}{n}")));
        files.extend(names.filter_map(|n| executable(request, n.as_ref()).ok()));
    }
    files.iter().map(|p| digests.of(p)).collect()
}
/// How a compiled program begins: on Linux, and on macOS for one processor or several.
const COMPILED: [[u8; 4]; 3] = [*b"\x7fELF", *b"\xcf\xfa\xed\xfe", *b"\xca\xfe\xba\xbe"];
/// The toolchain that `file` is a compiled program of. That one gives the same answer
/// until a file of the toolchain changes. What a script starts depends on more.
pub fn own(file: &Path) -> Option<PathBuf> {
    let mut start = [0; 4];
    fs::File::open(file).ok()?.read_exact(&mut start).ok()?;
    let file = fs::canonicalize(file)
        .ok()
        .filter(|_| COMPILED.contains(&start))?;
    Some(file.parent()?.parent()?.to_owned())
}
/// The compiler and the libraries of a toolchain.
#[derive(PartialEq)]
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
/// The toolchain that `file` is a program of, and what is in it.
fn around(file: &Path) -> Option<(PathBuf, Contents)> {
    let sys = own(file)?;
    let mut found = contents(&sys).ok()?;
    found.add(file.into()).ok()?;
    Some((sys, found))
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
/// The files of a Rust toolchain that a compile depends on.
pub fn files(sys: &Path) -> Result<Vec<PathBuf>> {
    Ok(contents(sys)?.stamps.into_keys().collect())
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
    let name = ("compiler/2", &found.stamps, found.sources);
    let id = digests.once(&name, found.settled, || {
        let all: Vec<_> = each(found.stamps.keys(), |p| digests.of(p))?
            .into_iter()
            .map(|(p, b)| Ok((p.strip_prefix(&sys)?, b)))
            .collect::<Result<_>>()?;
        Blob::of(&("compiler/2", all, found.sources))
    })?;
    let id = key(&("compiler/4", front, cfg, id))?;
    Ok((sys, id))
}
/// The C compilers, assembler, linker and archiver as this command would find them, also those
/// that its variables choose. True: for C++.
pub fn c_tools(request: &Request) -> BTreeMap<PathBuf, Option<bool>> {
    let usual = [
        ("cc", Some(false)),
        ("gcc", Some(false)),
        ("clang", Some(false)),
        ("c++", Some(true)),
        ("g++", Some(true)),
        ("clang++", Some(true)),
        ("as", None),
        ("ld", None),
        ("ar", None),
        ("ranlib", None),
        ("nasm", None),
    ];
    let mut names: BTreeMap<OsString, _> = usual.map(|(n, c)| (n.into(), c)).into();
    for (k, v) in &request.env {
        let kind = ["CC", "CXX", "AS", "LD", "AR", "RANLIB"]
            .into_iter()
            .find(|t| {
                let targets = ["TARGET", "HOST"].map(|t| request.var(t).unwrap_or_default());
                k.to_str().is_some_and(|k| is_for(k, t, &targets))
            });
        // Options and a launcher such as `ccache` can be in there too.
        let first = v.to_str().and_then(|v| v.split_whitespace().next());
        if let (Some(kind), Some(first)) = (kind, first) {
            let c = ["CC", "CXX"].contains(&kind).then_some(kind == "CXX");
            names.insert(first.into(), c);
        }
    }
    let found = names.into_iter();
    found
        .filter_map(|(n, c)| Some((executable(request, &n).ok().filter(|p| p.is_file())?, c)))
        .collect()
}
/// Whether the variable `k` names a C tool or its options for one of these targets, or for any:
/// CC, HOST_CC, TARGET_CC, CC_x86_64-unknown-linux-gnu or CC_x86_64_unknown_linux_gnu.
pub fn is_for(k: &str, tool: &str, targets: &[&OsStr]) -> bool {
    let any = ["", "HOST_", "TARGET_"];
    any.iter().any(|p| k.strip_prefix(p) == Some(tool))
        || k.strip_prefix(tool)
            .and_then(|r| r.strip_prefix('_'))
            .is_some_and(|r| {
                let targets = targets.iter().filter_map(|t| t.to_str());
                { targets }.any(|t| !t.is_empty() && (r == t || r == t.replace('-', "_")))
            })
}
/// The variables for C tools and their options, each also for one target.
pub const C_TOOLS: [&str; 16] = [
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
];
/// CC, HOST_CC, CC_x86_64_unknown_linux_gnu, TARGET_CFLAGS and so on.
pub fn c_tool(k: &str) -> bool {
    let k = k
        .strip_prefix("HOST_")
        .or_else(|| k.strip_prefix("TARGET_"))
        .unwrap_or(k);
    C_TOOLS.iter().any(|t| {
        k.strip_prefix(t)
            .is_some_and(|r| r.is_empty() || r.starts_with('_'))
    })
}
/// Variables by which `compiler`, `described`, `tools` and `linker::programs` find what they read.
pub fn finds_tools(k: &str) -> bool {
    let named = [
        "PATH",
        "SYSROOT",
        "RUST_TARGET_PATH",
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LIBRARY_PATH",
        "DEVELOPER_DIR",
        "SDKROOT",
        "TOOLCHAINS",
    ];
    // The wrappers are Kiri, and what the user put around it.
    let rustc = k.starts_with("RUSTC_") && !k.ends_with("_WRAPPER");
    named.contains(&k) || rustc || k.starts_with("RUSTUP_") || c_tool(k)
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
        "/opt/local/var/macports/registry/registry.db",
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
                for e in fs::read_dir(request.cwd.join(d))
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    files.insert(e.path());
                }
            }
        } else if !k.contains("FLAGS") {
            names.extend(v.to_string_lossy().split_whitespace().map(Into::into));
        }
    }
    let mut found = BTreeMap::new();
    if cfg!(target_os = "macos") {
        files.extend(xcode(request, &names));
        for d in ["/opt/homebrew/Cellar", "/usr/local/Cellar"] {
            found.insert(d.into(), Blob::of(&homebrew(Path::new(d)))?);
        }
    }
    // A relative one is a folder of the package.
    let dirs = request.split("PATH");
    let dirs: Vec<_> = dirs.iter().map(|d| request.cwd.join(d)).collect();
    for n in names {
        // A name with a slash ignores the directory it is joined to.
        files.extend(dirs.iter().map(|d| d.join(&n)).find(|p| p.is_file()));
    }
    for p in files.into_iter().filter(|p| p.is_file()) {
        let b = digests.of(&p)?;
        found.insert(p, b);
    }
    Ok(found)
}
/// What the programs in /usr/bin start on macOS, and the version of the system libraries.
fn xcode(request: &Request, names: &BTreeSet<OsString>) -> BTreeSet<PathBuf> {
    let dir = developer(request);
    let default = "Toolchains/XcodeDefault.xctoolchain/usr/bin";
    let bins = [dir.join("usr/bin"), dir.join(default)];
    let tools = bins.iter().flat_map(|d| names.iter().map(|n| d.join(n)));
    let sdks = [
        "SDKs/MacOSX.sdk",
        "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
    ];
    let sdks = sdks.map(|d| dir.join(d));
    let sdks = sdks
        .into_iter()
        .chain(request.var("SDKROOT").map(Into::into));
    let version = "System/Library/CoreServices/SystemVersion.plist";
    let about = sdks.flat_map(|d| [d.join("SDKSettings.json"), d.join(version)]);
    // Many of the tools are links to one file.
    tools
        .chain(about)
        .filter_map(|p| p.canonicalize().ok())
        .collect()
}
/// What `xcode-select -p` prints.
pub fn developer(request: &Request) -> PathBuf {
    let inside = |p: PathBuf| {
        let inner = p.join("Contents/Developer");
        if inner.is_dir() {
            inner
        } else {
            p
        }
    };
    if let Some(d) = request.var("DEVELOPER_DIR").filter(|d| !d.is_empty()) {
        return inside(d.into());
    }
    let chosen = fs::read_link("/var/db/xcode_select_link");
    chosen.map(inside).unwrap_or_else(|_| {
        let all = [
            "/Applications/Xcode.app/Contents/Developer",
            "/Library/Developer/CommandLineTools",
        ];
        let all = all.map(PathBuf::from);
        let first = all.iter().find(|d| d.is_dir());
        first.unwrap_or(&all[1]).clone()
    })
}
/// The installed packages with their versions.
fn homebrew(cellar: &Path) -> BTreeSet<PathBuf> {
    let inside = |d: &Path| {
        let all = fs::read_dir(d).into_iter().flatten().flatten();
        all.map(|e| e.path()).collect::<Vec<_>>()
    };
    inside(cellar).iter().flat_map(|p| inside(p)).collect()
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
            ..Request::default()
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
    #[test]
    fn a_tool_is_looked_for_from_the_folder_of_the_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cwd, tool) = (dir.path(), OsStr::new("a-tool-of-this-test"));
        for d in ["", "bin", "other"] {
            fs::create_dir_all(cwd.join(d))?;
            let p = cwd.join(d).join(tool);
            fs::write(&p, "")?;
            fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        }
        let find = |path: &str| find(tool, cwd, Some(path.as_ref()));
        assert_eq!(find("/nowhere:bin:other")?, cwd.join("bin").join(tool));
        assert_eq!(find("/nowhere::bin")?, cwd.join(tool));
        let whole = cwd.join("other");
        assert_eq!(find(whole.to_str().unwrap())?, whole.join(tool));
        assert!(find("/nowhere").is_err());
        Ok(())
    }
    /// Compiles do not all look at its files first, and still their results may not count as
    /// those of a compiler that was replaced meanwhile.
    #[test]
    fn a_compiler_that_is_replaced_is_noticed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sys = dir.path().canonicalize()?;
        let (rustc, library) = (sys.join("bin/rustc"), sys.join("lib/librustc_driver.so"));
        fs::create_dir(sys.join("bin"))?;
        fs::create_dir_all(sys.join("lib/rustlib"))?;
        fs::write(&library, "one")?;
        // Only what a compiled program says is remembered.
        fs::copy("/bin/sh", &rustc)?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (digests, mut request) = (Digests::new(None), request(&sys, vec![]));
        request.program = rustc.clone().into();
        request.args = vec!["-vV".into()];
        let (tool, id) = (&request.program, Blob::bytes(b"one"));
        let known = (around(&rustc).unwrap().1, (sys.clone(), id.clone()));
        let question = question(&request, tool)?;
        KNOWN.lock().unwrap().insert(question, known);
        let ask = || known_compiler(&digests, &request, tool);
        let same = |id| is_same_compiler(&digests, &request, tool, id).unwrap_or(false);
        assert_eq!(ask()?, ((sys, id.clone()), true));
        assert!(same(&id));
        fs::write(&library, "two")?;
        assert!(!same(&id));
        // It asks the program again, and this one is no compiler.
        assert!(ask().is_err());
        Ok(())
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn the_same_developer_directory_as_xcode_select() -> Result<()> {
        let request = request("/".as_ref(), env::vars_os().collect());
        let o = std::process::Command::new("xcode-select")
            .arg("-p")
            .output()?;
        let want = String::from_utf8(o.stdout)?;
        assert_eq!(developer(&request), Path::new(want.trim()));
        Ok(())
    }
}
