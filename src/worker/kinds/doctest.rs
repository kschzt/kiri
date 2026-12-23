//! The compiles of doctests.
//!
//! Cargo starts rustdoc for them itself, and rustdoc starts `bin/rustc` of the toolchain
//! that its own library belongs to. So Kiri takes rustdoc's place, under a link named
//! `rustdoc`, and for doctests starts the same rustdoc from a folder that looks like the
//! toolchain, except that `bin/rustc` is Kiri. rustdoc does everything else, and it
//! decides on the verdicts. See docs/runner-rollout.md.
use crate::{
    worker::{
        depinfo::unreported,
        digest::{key, stamp, Digests},
        executor::Request,
        files::wait_for_writers,
        rustc::{self, Unit},
        services::folder,
        toolchain::{by_default, executable},
    },
    Blob,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::symlink,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

/// The real compiler, beside the link to Kiri.
const REAL: &str = "real";
/// What Cargo finds the link to Kiri in.
const NAMED: [&str; 2] = ["CARGO_BUILD_RUSTDOC", "RUSTDOC"];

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
    let real = instead_of("rustc")?.with_file_name(REAL);
    fs::read_link(real).ok()
}
/// What Cargo runs must not see that Kiri takes rustdoc's place.
pub fn hide(request: &mut Request) {
    // By size, as Cargo recognises rustup: a script's launcher is a copy of Kiri.
    let size = |p: &Path| fs::metadata(p).ok().map(|m| m.len());
    let own = env::current_exe().ok().and_then(|p| size(&p));
    for k in NAMED {
        let ours = |p: &OsStr| {
            Path::new(p).file_name() == Some(OsStr::new("rustdoc"))
                && own.is_some()
                && size(p.as_ref()) == own
        };
        if !request.var(k).is_some_and(ours) {
            continue;
        }
        request.env.remove(OsStr::new(k));
        // Cargo sets this one for build scripts.
        if k == "RUSTDOC" && request.script {
            let stock = by_default(request, "rustdoc").into();
            request.env.insert(k.into(), stock);
        }
    }
}
/// Become rustdoc. Only returns if that fails.
pub fn rustdoc(request: &mut Request, on: bool) -> io::Error {
    request.program = by_default(request, "rustdoc").into();
    let target = |a: &OsString| a.as_encoded_bytes().starts_with(b"--target");
    // Doctests for another target are left to rustdoc.
    if on && request.args.iter().any(|a| a == "--test") && !request.args.iter().any(target) {
        if let Ok(mut rustdoc) = toolchain(request).and_then(|dir| start(request, &dir)) {
            let _ = rustdoc.args(&request.args).exec();
        }
    }
    request.command().exec()
}
/// Start the rustdoc in `dir`. Behind rustup, LD_LIBRARY_PATH leads to the toolchain, and
/// rustdoc would find its library there. The variable must stay, as doctests see it, so
/// the loader is told directly.
fn start(request: &Request, dir: &Path) -> Result<Command> {
    let rustdoc = dir.join("bin/rustdoc");
    let mut paths = vec![dir.join("lib")];
    paths.extend(request.split("LD_LIBRARY_PATH"));
    let mut c = request.start(loader(&rustdoc)?);
    c.arg("--library-path").arg(env::join_paths(paths)?);
    c.arg(rustdoc);
    Ok(c)
}
/// The loader that a 64-bit program names.
fn loader(program: &Path) -> Result<PathBuf> {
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
/// A folder that looks like the toolchain. It is kept.
fn toolchain(request: &Request) -> Result<PathBuf> {
    let o = request
        .start(by_default(request, "rustc"))
        .arg("--print=sysroot")
        .output()?;
    ensure!(o.status.success(), "cannot query the compiler");
    let sys = PathBuf::from(OsString::from_vec(o.stdout.trim_ascii_end().to_vec()));
    let (rustdoc, rustc) = (sys.join("bin/rustdoc"), sys.join("bin/rustc"));
    let stock = executable(request, &request.program)?;
    ensure!(
        stock.canonicalize()? == rustdoc.canonicalize()?,
        "rustdoc is not the toolchain's"
    );
    let library = |n: &OsStr| n.as_encoded_bytes().starts_with(b"librustc_driver");
    let names = |dir: &Path| -> io::Result<BTreeSet<OsString>> {
        fs::read_dir(dir)?.map(|e| Ok(e?.file_name())).collect()
    };
    let parts = names(&sys.join("lib"))?;
    ensure!(parts.iter().any(|n| library(n)), "no compiler library");
    let own = env::current_exe()?;
    let stamps = [
        stamp(&fs::metadata(&rustdoc)?),
        stamp(&fs::metadata(&rustc)?),
    ];
    let id = key(&("kiri/rustdoc/1", &sys, stamps, &own))?;
    let shared = folder().context("no folder")?;
    let dir = shared.join(format!("rustdoc-{}", id.hash));
    // Something may have cleaned up in there.
    let whole = names(&dir.join("lib")).is_ok_and(|n| n == parts)
        && names(&dir.join("bin")).is_ok_and(|n| n.len() == 3);
    if !whole {
        let made = tempfile::tempdir_in(&shared)?;
        let at = |p: &str| made.path().join(p);
        fs::create_dir(at("lib"))?;
        fs::create_dir(at("bin"))?;
        // Both find the toolchain by where they are themselves, so a link will not do.
        let own_copy = |from: &Path, to: &Path| -> io::Result<()> {
            fs::hard_link(from, to).or_else(|_| {
                fs::copy(from, to)?;
                wait_for_writers(to);
                Ok(())
            })
        };
        for n in &parts {
            let (from, to) = (sys.join("lib").join(n), at("lib").join(n));
            if library(n) {
                own_copy(&from.canonicalize()?, &to)?;
            } else {
                symlink(from, to)?;
            }
        }
        own_copy(&rustdoc.canonicalize()?, &at("bin/rustdoc"))?;
        symlink(own, at("bin/rustc"))?;
        symlink(rustc, at("bin").join(REAL))?;
        let _ = fs::remove_dir_all(&dir);
        // Another process may have been faster.
        if fs::rename(made.path(), &dir).is_ok() {
            let _ = made.keep();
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
    ensure!(!unit.split && !unit.incremental, "unknown kind of doctest");
    unit.test = true;
    if only_checked {
        // Nothing is linked, and the metadata of a program is empty.
        (unit.links, unit.bundles) = (false, true);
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
    let text = given.stdin.as_deref().unwrap_or_default();
    ensure!(
        unreported(text.as_bytes())?.is_none(),
        "a doctest with assembler includes"
    );
    for (_, p) in unit.externs.iter().filter(|(_, p)| p.starts_with(&dir)) {
        read.push(digests.of(p)?);
    }
    unit.externs.retain(|(_, p)| !p.starts_with(&dir));
    unit.source = None;
    let folder = dir.to_str().context("an output is not UTF-8")?;
    let same: Vec<_> = run.iter().map(|a| a.replace(folder, "")).collect();
    // file!() and line!() in the doctest.
    let [file, line] = ["PATH", "LINE"].map(|k| given.var(format!("UNSTABLE_RUSTDOC_TEST_{k}")));
    let kind = (only_checked, program.is_some(), given.stdin.is_some());
    let package = given.var("CARGO_MANIFEST_DIR");
    let names = Names {
        group: key(&("kiri/doctests/1", package, file, value("--edition"), kind))?,
        key: key(&("kiri/doctest/1", same, read, text, (file, line)))?,
    };
    unit.temporary = Some(dir);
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
            doctest: true,
            stdin: stdin.map(Into::into),
            id: String::new(),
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
