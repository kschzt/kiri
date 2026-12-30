//! The compiles of doctests.
//!
//! Cargo starts rustdoc for them, and rustdoc starts `bin/rustc` of the toolchain that its own
//! library belongs to. So Kiri takes rustdoc's place, under a link named `rustdoc`, and for
//! doctests starts the same rustdoc from a folder that looks like the toolchain, except that
//! `bin/rustc` is Kiri. rustdoc does everything else, and it decides on the verdicts.
use crate::{
    worker::{
        depinfo::unreported,
        digest::{key, stamp, Digests},
        executor::{Request, Text},
        limit,
        rustc::{self, codegen, Unit},
        rustup,
        toolchain::{by_default, executable, own},
    },
    Blob,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::symlink, process::CommandExt},
    },
    path::{Path, PathBuf},
};

/// The real compiler, beside the link to Kiri.
const REAL: &str = "real";

/// The link through which this process was started, if it is in the place of `tool`.
fn instead_of(tool: &str) -> Option<PathBuf> {
    let link = PathBuf::from(env::args_os().next()?);
    (link.file_name()? == tool).then_some(link)
}
pub fn is_rustdoc() -> bool {
    instead_of("rustdoc").is_some()
}
/// The compiler, if rustdoc started this process in its place.
pub fn compiler() -> Option<PathBuf> {
    fs::read_link(instead_of("rustc")?.with_file_name(REAL)).ok()
}
/// What the compiler would read from stdin. It can still read that.
pub fn source(args: &[OsString]) -> io::Result<String> {
    if !args.iter().any(|a| a == "-") {
        return Ok(String::new());
    }
    let text = io::read_to_string(io::stdin())?;
    let mut again = tempfile::tempfile()?;
    again.write_all(text.as_bytes())?;
    again.rewind()?;
    match unsafe { libc::dup2(again.as_raw_fd(), 0) } {
        0 => Ok(text),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Where the links to Kiri are. On the same disk as the toolchains of most users.
fn folder() -> Result<PathBuf> {
    Ok(limit::folder().context("no cache folder")?.join("rustdoc"))
}
/// The link that Cargo starts as rustdoc. It stays: a test can start Cargo with it later.
pub fn link() -> Result<PathBuf> {
    let own = env::current_exe()?;
    let dir = folder()?.join(&Blob::of(&own)?.hash[..16]);
    let link = dir.join("rustdoc");
    let there = || fs::read_link(&link).is_ok_and(|to| to == own);
    if !there() {
        fs::create_dir_all(&dir)?;
        let made = symlink(&own, &link);
        ensure!(there(), "no link to Kiri: {made:?}");
    }
    Ok(link)
}
/// What Cargo runs must not see that Kiri takes rustdoc's place.
pub fn hide(request: &mut Request) {
    let Ok(folder) = folder() else { return };
    for k in ["CARGO_BUILD_RUSTDOC", "RUSTDOC"] {
        if !request
            .var(k)
            .is_some_and(|p| Path::new(p).starts_with(&folder))
        {
            continue;
        }
        request.env.remove(OsStr::new(k));
        // Cargo sets this one for build scripts.
        if k == "RUSTDOC" {
            let usual = by_default(request, "rustdoc").into();
            request.env.insert(k.into(), usual);
        }
    }
}
/// Only returns if that fails.
pub fn become_rustdoc(mut request: Request) -> io::Error {
    request.program = by_default(&request, "rustdoc").into();
    if request.args.iter().any(|a| a == "--test") {
        if let Some(ours) = crate::session::rustdoc(&request) {
            let _ = ours.command().exec();
        }
    }
    request.command().exec()
}
/// The name of the library that `request` compiles, without its ending.
pub fn library(request: &Request) -> Option<String> {
    let name = request.operand("--crate-name")?.to_str()?;
    let options = codegen(&request.args);
    let mut options = options.iter();
    let id = options.find_map(|(_, _, o)| o.strip_prefix("extra-filename="));
    Some(format!("lib{name}{}", id.unwrap_or_default()))
}
/// How to start this rustdoc so that Kiri sees what it compiles. An error says why not.
pub fn ours(request: &Request, compiled: &BTreeSet<String>) -> Result<Request> {
    // The next edit would change these again, and storing them takes longer than rustdoc alone.
    let new = request.args.iter().find_map(|a| {
        let library = Path::new(a.to_str()?.split_once('=')?.1).file_stem()?;
        compiled.get(library.to_str()?)
    });
    ensure!(new.is_none(), "a library was compiled in this build");
    let target = |a: &OsString| a.as_encoded_bytes().starts_with(b"--target");
    ensure!(!request.args.iter().any(target), "argument --target");
    // Cargo does not see through Homebrew's script for it.
    let rustdoc = rustup::started(request, &request.program, "rustdoc");
    let rustdoc = rustdoc.map_or_else(|| executable(request, &request.program), Ok)?;
    let sys = own(&rustdoc).context("rustdoc is a script")?;
    let mut ours = request.clone();
    start(&mut ours, &alike(&sys)?)?;
    Ok(ours)
}
/// Start the rustdoc in `dir`. Behind rustup, LD_LIBRARY_PATH leads to the toolchain, and
/// rustdoc would find its library there. The variable must stay, as doctests see it, so the
/// loader is told directly.
#[cfg(not(target_os = "macos"))]
fn start(request: &mut Request, dir: &Path) -> Result<()> {
    let rustdoc = dir.join("bin/rustdoc");
    let mut paths = vec![dir.join("lib")];
    paths.extend(request.split("LD_LIBRARY_PATH"));
    let first = ["--library-path".into(), env::join_paths(paths)?];
    request.program = loader(&rustdoc)?.into();
    request
        .args
        .splice(0..0, first.into_iter().chain([rustdoc.into()]));
    Ok(())
}
#[cfg(target_os = "macos")]
fn start(request: &mut Request, dir: &Path) -> Result<()> {
    request.program = dir.join("bin/rustdoc").into();
    Ok(())
}
/// The loader that a 64-bit program names.
#[cfg(not(target_os = "macos"))]
fn loader(program: &Path) -> Result<PathBuf> {
    use std::{io::Read, os::unix::ffi::OsStrExt};
    let mut head = vec![];
    fs::File::open(program)?
        .take(1 << 16)
        .read_to_end(&mut head)?;
    let number = |at: usize, len: usize| -> Option<usize> {
        let bytes = head.get(at..at + len)?.iter().rev();
        Some(bytes.fold(0, |n, b| n << 8 | *b as usize))
    };
    let find = || {
        let (table, size, count) = (number(0x20, 8)?, number(0x36, 2)?, number(0x38, 2)?);
        let mut entries = (0..count).map(|i| table + i * size);
        let named = entries.find(|at| number(*at, 4) == Some(3))?;
        let (from, len) = (number(named + 8, 8)?, number(named + 32, 8)?);
        let name = head.get(from..from + len)?.strip_suffix(&[0])?;
        Some(PathBuf::from(OsStr::from_bytes(name)))
    };
    ensure!(head.starts_with(b"\x7fELF\x02\x01"), "not a 64-bit program");
    find().context("no loader")
}
/// The same file under another name: rustdoc goes by where its library is.
#[cfg(not(target_os = "macos"))]
fn again(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}
#[cfg(target_os = "macos")]
fn again(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let [from, to] = [from, to].map(|p| CString::new(p.as_os_str().as_bytes()));
    match unsafe { libc::clonefile(from?.as_ptr(), to?.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
/// A folder that looks like the toolchain `sys`. It is kept.
fn alike(sys: &Path) -> Result<PathBuf> {
    let (rustdoc, rustc) = (sys.join("bin/rustdoc"), sys.join("bin/rustc"));
    let library = |n: &OsStr| n.as_encoded_bytes().starts_with(b"librustc_driver");
    let names = |dir: &Path| -> io::Result<BTreeSet<OsString>> {
        fs::read_dir(dir)?.map(|e| Ok(e?.file_name())).collect()
    };
    let parts = names(&sys.join("lib"))?;
    ensure!(parts.iter().any(|n| library(n)), "no compiler library");
    let own = env::current_exe()?;
    // Without the change time: a new link to the file moves it.
    let of = |p: &Path| -> io::Result<_> {
        let s = stamp(&fs::metadata(p)?);
        Ok((s.0, s.1, s.2, s.3, s.6, s.7))
    };
    let id = key(&("kiri/rustdoc/2", sys, of(&rustdoc)?, of(&rustc)?, &own))?;
    let all = folder()?;
    let dir = all.join(&id.hash);
    // Something may have cleaned up in there.
    let whole = || {
        names(&dir.join("lib")).is_ok_and(|n| n == parts)
            && names(&dir.join("bin")).is_ok_and(|n| n.len() == 3)
    };
    if whole() {
        return Ok(dir);
    }
    fs::create_dir_all(&all)?;
    let made = tempfile::tempdir_in(&all)?;
    let at = |p: &str| made.path().join(p);
    fs::create_dir(at("lib"))?;
    fs::create_dir(at("bin"))?;
    let linked = |from: &Path, to: &Path| {
        let from = from.canonicalize()?;
        again(&from, to).with_context(|| format!("no other name for {}", from.display()))
    };
    for n in &parts {
        let (from, to) = (sys.join("lib").join(n), at("lib").join(n));
        match library(n) {
            true => linked(&from, &to)?,
            false => symlink(from, to)?,
        }
    }
    linked(&rustdoc, &at("bin/rustdoc"))?;
    symlink(own, at("bin/rustc"))?;
    symlink(&rustc, at("bin").join(REAL))?;
    // The library of a toolchain that is gone, or was replaced, would stay on the disk.
    for e in fs::read_dir(&all)?.flatten() {
        let gone = || -> io::Result<bool> {
            let real = fs::read_link(e.path().join("bin").join(REAL))?;
            let there = real.with_file_name("../lib");
            let own = names(&e.path().join("lib"))?;
            Ok(own.iter().any(|n| library(n) && !there.join(n).exists()))
        };
        if gone().unwrap_or(false) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    // Another process may have been faster.
    if !whole() {
        let _ = fs::remove_dir_all(&dir);
        match fs::rename(made.path(), &dir) {
            Ok(()) => drop(made.keep()),
            Err(e) => ensure!(whole(), "{e}"),
        }
    }
    Ok(dir)
}

/// One compile that rustdoc asked for, in the form of one that Cargo asks for.
pub struct Doctest {
    pub request: Request,
    pub unit: Unit,
    pub names: Names,
}
pub struct Names {
    /// The command without the names of rustdoc's folder, and what it reads from there.
    pub key: Blob,
    /// The doctests of one file. rustdoc tells the line of each, but an edit moves it.
    pub group: Blob,
}
/// rustdoc keeps all files of a compile in a folder with a random name, and deletes it
/// after the tests. A program's source comes through stdin.
pub fn parse(digests: &Digests, given: &Request) -> Result<Doctest> {
    let mut args = vec![];
    for a in &given.args {
        let a = a.to_str().context("an argument is not UTF-8")?;
        match a.strip_prefix('@') {
            Some(file) => args.extend(fs::read_to_string(file)?.lines().map(str::to_owned)),
            None => args.push(a.to_owned()),
        }
    }
    let value = |flag: &str| {
        let i = args.iter().position(|a| a == flag);
        i.and_then(|i| args.get(i + 1)).map(PathBuf::from)
    };
    let (program, dir) = (value("-o"), value("--out-dir"));
    let dir = match &program {
        Some(p) => p.parent().map(Into::into),
        None => dir,
    };
    let dir = given.cwd.join(dir.context("no output")?);
    let only_checked = args.iter().any(|a| a == "--emit=metadata");
    let sources: Vec<_> = args.iter().filter(|a| a.ends_with(".rs")).collect();
    // What rustc is started with, and the same as Cargo would write it.
    let (mut run, mut plain) = (vec![], vec![]);
    let name = match &program {
        Some(p) => {
            let name = p.file_name().and_then(OsStr::to_str).context("name")?;
            let what = if only_checked { "metadata" } else { "link" };
            let (d, p) = (dir.join(format!("{name}.d")), p.display());
            run.push(format!("--emit=dep-info={},{what}={p}", d.display()));
            // rustc's object files go there too, not into the current folder.
            let to = ["--out-dir".into(), dir.display().to_string()];
            run.extend(to.clone());
            plain.extend(to);
            name
        }
        None => {
            run.push("--emit=dep-info,link".into());
            let source = sources.first().context("no source")?;
            let stem = Path::new(source).file_stem().and_then(OsStr::to_str);
            stem.context("name")?
        }
    };
    plain.extend(["--crate-name", name, "--emit=dep-info,link"].map(Into::into));
    let mut it = args.iter().cloned();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" => {
                it.next();
            }
            "--emit=metadata" => {}
            // rustdoc names the host here.
            "--edition" | "--target" | "--color" => {
                run.push(a);
                run.extend(it.next());
            }
            "-" => {
                plain.push("stdin.rs".into());
                run.push(a);
            }
            _ => {
                match a.strip_prefix("--crate-type=") {
                    Some(t) => plain.extend(["--crate-type".into(), t.into()]),
                    None => plain.push(a.clone()),
                }
                run.push(a);
            }
        }
    }
    let plain: Vec<_> = plain.into_iter().map(Into::into).collect();
    let mut unit = rustc::parse(&plain, &given.cwd)?;
    ensure!(unit.incremental.is_none(), "an incremental doctest");
    // Where macros look for files, and nothing is read before the build has ended.
    (unit.test, unit.alone) = (true, true);
    unit.shows_folders = false;
    if only_checked {
        // Nothing is linked, and the metadata of a program is empty.
        unit.links = false;
    }
    let mut read = vec![];
    for s in sources {
        let text = fs::read(s)?;
        ensure!(
            unreported(&text)?.is_none(),
            "a doctest with assembler includes"
        );
        read.push(Blob::bytes(&text));
    }
    let text = given.doctest.as_deref().unwrap_or_default();
    ensure!(
        unreported(text.as_bytes())?.is_none(),
        "a doctest with assembler includes"
    );
    for (_, p) in unit.externs.iter().filter(|(_, p)| p.starts_with(&dir)) {
        read.push(digests.of(p)?);
    }
    unit.externs.retain(|(_, p)| !p.starts_with(&dir));
    let folder = dir.to_str().context("an output is not UTF-8")?;
    let same: Vec<_> = run.iter().map(|a| a.replace(folder, "")).collect();
    // file!() and line!() in the doctest.
    let [file, line] = ["PATH", "LINE"].map(|k| {
        given
            .var(format!("UNSTABLE_RUSTDOC_TEST_{k}"))
            .map(Text::from)
    });
    let kind = (
        only_checked,
        program.is_some(),
        args.iter().any(|a| a == "-"),
    );
    let package = given.var("CARGO_MANIFEST_DIR").map(Text::from);
    let names = Names {
        group: key(&("kiri/doctests/1", package, &file, value("--edition"), kind))?,
        key: key(&("kiri/doctest/1", same, read, text, (&file, line)))?,
    };
    let args = run.into_iter().map(Into::into).collect();
    let request = Request {
        args,
        ..given.clone()
    };
    Ok(Doctest {
        request,
        unit,
        names,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn of(dir: &Path, args: &str, stdin: Option<&str>) -> Result<Doctest> {
        let args = args.replace("T/", &format!("{}/", dir.display()));
        let request = Request {
            program: "/sdk/bin/rustc".into(),
            args: args.split(' ').map(Into::into).collect(),
            cwd: "/w".into(),
            env: Default::default(),
            script: false,
            doctest: Some(stdin.unwrap_or_default().into()),
            id: String::new(),
            watch: None,
            announced: false,
            part: false,
        };
        parse(&Digests::new(None), &request)
    }
    #[test]
    fn the_random_folder_is_not_in_the_key() -> Result<()> {
        let folders = [tempfile::tempdir()?, tempfile::tempdir()?];
        let [a, b] = folders.each_ref().map(|t| t.path());
        for d in [a, b] {
            fs::write(d.join("cfgs"), "--cfg=x\n--extern=l=/t/libl.rlib\n")?;
            fs::write(d.join("libm.rlib"), "m")?;
            fs::write(d.join("r.rs"), "fn main() {}")?;
        }
        let one =
            "@T/cfgs --edition 2021 --target h --color never --crate-type=bin -o T/rust_out -";
        let of_one = |d| of(d, one, Some("fn main() {}"));
        let first = of_one(a)?;
        assert_eq!(first.names.key, of_one(b)?.names.key);
        assert_ne!(
            first.names.key,
            of(a, one, Some("fn main() { }"))?.names.key
        );
        assert_eq!(first.unit.slots, ["rust_out.d", "rust_out"]);
        assert!(first.unit.links && first.unit.externs.len() == 1);
        let checked = of(
            a,
            &one.replace("-o", "--emit=metadata -o"),
            Some("fn main() {}"),
        )?;
        assert!(!checked.unit.links && checked.names.key != first.names.key);

        let runner =
            "--crate-type=bin -o T/rust_out --extern=m=T/libm.rlib T/r.rs --error-format=short";
        let first = of(a, runner, None)?;
        assert_eq!(first.names.key, of(b, runner, None)?.names.key);
        assert!(first.unit.externs.is_empty());
        fs::write(b.join("libm.rlib"), "n")?;
        assert_ne!(first.names.key, of(b, runner, None)?.names.key);

        let bundle = of(a, "--crate-type=lib --out-dir T/ T/r.rs", None)?;
        assert_eq!(bundle.unit.slots, ["r.d", "libr.rlib"]);
        assert!(of(a, "--crate-type=bin -o T/x --unknown -", Some("")).is_err());
        Ok(())
    }
}
