//! Reading rustc's command line.
use super::linker::ENDINGS;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::BTreeSet,
    env::consts::DLL_EXTENSION,
    ffi::{OsStr, OsString},
    fs,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

pub fn operand<'a>(a: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
    a.windows(2)
        .find(|v| v[0] == flag)
        .map(|v| v[1].as_os_str())
}
/// Every codegen option as (index, prefix, option).
pub fn codegen(a: &[OsString]) -> Vec<(usize, &'static str, &str)> {
    (0..a.len())
        .filter_map(|i| {
            let v = a[i].to_str()?;
            if i > 0 && (a[i - 1] == "-C" || a[i - 1] == "--codegen") {
                Some((i, "", v))
            } else if let Some(o) = v.strip_prefix("--codegen=") {
                Some((i, "--codegen=", o))
            } else {
                v.strip_prefix("-C")
                    .filter(|o| !o.is_empty())
                    .map(|o| (i, "-C", o))
            }
        })
        .collect()
}
/// The folder in which rustc keeps incremental state, if Cargo asked for that.
pub fn state_root(args: &[OsString], cwd: &Path) -> Option<PathBuf> {
    let options = codegen(args).into_iter();
    let mut named = options.filter_map(|(_, _, o)| o.strip_prefix("incremental="));
    Some(cwd.join(named.next_back()?))
}
/// The values of an option that is written as `--cfg x` or `--cfg=x`.
pub fn values<'a>(a: &'a [OsString], option: &str) -> Vec<&'a OsStr> {
    let next = a.windows(2).filter(|w| w[0] == option).map(|w| &*w[1]);
    let same = a.iter().filter_map(|a| {
        let value = a.as_bytes().strip_prefix(option.as_bytes())?;
        value.strip_prefix(b"=").map(OsStr::from_bytes)
    });
    next.chain(same).collect()
}
/// Whether a compile is incremental changes its result; where the state is does not.
pub fn without_state_folder(raw: &[OsString]) -> Vec<OsString> {
    let mut v = raw.to_vec();
    for (i, prefix, o) in codegen(raw) {
        if o.starts_with("incremental=") {
            v[i] = format!("{prefix}incremental=").into();
        }
    }
    v
}
/// What rustc does with debug info goes by the system that it compiles for.
#[derive(Clone, Copy)]
pub struct Debug {
    /// How the files end in which it leaves what is not linked.
    pub apart: &'static str,
    /// And the file with all of it, which is a directory for Apple's systems.
    whole: &'static str,
    /// Where it leaves debug info if no argument says so.
    usual: &'static str,
}
impl Debug {
    fn of(target: Option<&str>) -> Self {
        if target.map_or(cfg!(target_os = "macos"), |t| t.contains("-apple-")) {
            Self {
                apart: ".rcgu.o",
                whole: ".dSYM",
                usual: "packed",
            }
        } else {
            Self {
                apart: ".dwo",
                whole: ".dwp",
                usual: "off",
            }
        }
    }
}
pub struct Unit {
    pub debug: Debug,
    pub name: String,
    pub source: PathBuf,
    /// The source as the command names it.
    pub given: PathBuf,
    pub cwd: PathBuf,
    pub out: PathBuf,
    pub slots: Vec<String>,
    pub externs: Vec<(String, PathBuf)>,
    pub dependency: Vec<PathBuf>,
    pub search: Vec<(String, PathBuf)>,
    /// A proc macro, a program, a test or a shared library: the linker's inputs belong
    /// in the key too.
    pub links: bool,
    /// A static library, which holds a copy of everything below it.
    pub bundles: bool,
    pub test: bool,
    /// Nothing but this compile uses the folder for its outputs.
    pub alone: bool,
    /// What `--target` names.
    pub target: Option<String>,
    /// A proc macro.
    pub macros: bool,
    /// Where rustc keeps the state of an incremental compile.
    pub incremental: Option<PathBuf>,
    /// See shows_folders().
    pub shows_folders: bool,
    /// Debug info goes to files of its own; see debug_file().
    pub split: bool,
    /// They stay as the compiler wrote them, one for each unit of code.
    unpacked: bool,
}
impl Unit {
    /// What the names of files begin with that rustc writes for single units of code.
    pub fn stem(&self) -> &str {
        let list = &self.slots[0];
        list.strip_suffix('d').unwrap_or(list)
    }
    /// Whether an earlier compile left state here. All crates of a build share the folder,
    /// and rustc keeps each crate's state below it in `NAME-ID`.
    pub fn has_state(&self) -> bool {
        let entries = self.incremental.iter().filter_map(|d| fs::read_dir(d).ok());
        entries.flatten().flatten().any(|e| {
            let name = e.file_name();
            let id = name.to_str().and_then(|n| n.rsplit_once('-'));
            let filled = || fs::read_dir(e.path()).is_ok_and(|mut d| d.next().is_some());
            id.is_some_and(|(n, _)| n == self.name) && filled()
        })
    }
    /// True for a file with debug info that rustc writes beside its outputs, if asked for
    /// split-debuginfo: one .dwo for each unit of code, or one .dwp for what was linked. For
    /// Apple's systems the first are the object files, which the program names.
    pub fn debug_file(&self, name: &str) -> bool {
        let part = name.strip_prefix(self.stem());
        let part = part.and_then(|p| p.strip_suffix(self.debug.apart));
        let whole = name.strip_suffix(self.debug.whole).map(str::to_owned);
        part.is_some_and(|p| !p.contains('/')) || whole.is_some_and(|n| self.slots.contains(&n))
    }
    /// What their names begin with, if a .dwo file for each unit of code stays beside the
    /// outputs, which name them.
    pub fn dwo(&self) -> Option<&str> {
        let code = |n: &String| !n.ends_with(".d") && !n.ends_with(".rmeta");
        let stay = self.unpacked && self.debug.apart == ".dwo" && self.slots.iter().any(code);
        stay.then(|| self.stem())
    }
    /// Where dependencies are. Newer Cargo lists only indirect ones for searching.
    pub fn library_dirs(&self) -> impl Iterator<Item = &Path> {
        let direct = self.externs.iter().filter_map(|(_, p)| p.parent());
        self.dependency.iter().map(PathBuf::as_path).chain(direct)
    }
}
/// Options that neither read files nor add outputs. The full argument list is in
/// the key, so this only has to reject options whose effect is not bound there.
fn known_codegen(o: &str) -> bool {
    let (k, v) = o.split_once('=').unwrap_or((o, ""));
    match k {
        "metadata"
        | "extra-filename"
        | "opt-level"
        | "embed-bitcode"
        // See `known_unstable`.
        | "embed-metadata"
        | "debug-assertions"
        | "overflow-checks"
        | "strip"
        | "debuginfo"
        | "codegen-units"
        | "panic"
        | "force-frame-pointers"
        | "force-unwind-tables"
        | "relocation-model"
        | "code-model"
        | "symbol-mangling-version"
        | "target-feature"
        | "dwarf-version"
        | "instrument-coverage"
        | "inline-threshold"
        | "no-prepopulate-passes"
        | "no-redzone"
        | "no-vectorize-loops"
        | "no-vectorize-slp"
        | "prefer-dynamic"
        | "relro-level"
        | "rpath"
        | "lto"
        | "linker-plugin-lto"
        | "linker-flavor"
        | "linker-features"
        | "link-self-contained"
        | "link-dead-code"
        | "default-linker-libraries"
        | "linker"
        | "link-arg"
        | "link-args"
        // The key leaves out where the state is.
        | "incremental"
        // The key has the processor for "native".
        | "target-cpu" => true,
        // Other values add output files.
        // See Unit::debug_file.
        "split-debuginfo" => matches!(v, "off" | "packed" | "unpacked"),
        _ => false,
    }
}
/// Whether the outputs name every folder they depend on in a form that `places` finds.
/// Only what `tests/controls/two_folders.py` compared between folders is listed. Not
/// listed, for example: `instrument-coverage`, which compresses paths, and `rpath`, which
/// stores how deep the output is. Those results stay where they were made.
fn shows_folders(raw: &[OsString], kinds: &[&str], links: bool) -> bool {
    let kind = |k: &&str| matches!(*k, "lib" | "rlib" | "proc-macro" | "bin" | "test");
    let option = |o: &str| match o.split('=').next().unwrap_or(o) {
        "metadata"
        | "extra-filename"
        | "opt-level"
        | "codegen-units"
        | "debuginfo"
        | "split-debuginfo"
        | "strip"
        | "debug-assertions"
        | "overflow-checks"
        | "panic"
        | "embed-bitcode"
        | "embed-metadata"
        | "lto"
        | "linker-plugin-lto"
        | "prefer-dynamic"
        | "target-cpu"
        | "target-feature"
        | "force-frame-pointers" => true,
        // These only concern a link.
        "linker" | "link-arg" | "link-args" => !links,
        _ => false,
    };
    let mut unstable = raw.iter().enumerate().filter_map(|(i, a)| {
        let o = a.to_str()?.strip_prefix("-Z")?;
        match o.is_empty() {
            true => raw.get(i + 1)?.to_str(),
            false => Some(o),
        }
    });
    // A linker may compress it.
    let debug = raw.iter().any(|a| a == "-g")
        || codegen(raw).iter().any(|(_, _, o)| {
            let level = o.strip_prefix("debuginfo=");
            level.is_some_and(|l| !matches!(l, "0" | "none"))
        });
    kinds.iter().all(kind)
        && codegen(raw).iter().all(|(_, _, o)| option(o))
        && unstable.all(|o| o.starts_with("embed-metadata="))
        && !(links && debug)
}
/// With `embed-metadata=no` the metadata is only in the file beside the library. Cargo
/// then names both files for each dependency, so both are in the key. It was a `-Z`
/// option before it became a `-C` one.
fn known_unstable(o: &str) -> bool {
    o.starts_with("threads=") || o.starts_with("embed-metadata=")
}
/// `--json` values that only choose which messages rustc writes to stderr. Stored
/// results replay stderr, and the whole argument stays in the key. Anything else,
/// such as timings, is left to rustc.
fn json_messages(arg: &str) -> bool {
    arg.strip_prefix("--json=").is_some_and(|v| {
        v.split(',').all(|k| {
            matches!(
                k,
                "diagnostic-short"
                    | "diagnostic-rendered-ansi"
                    | "artifacts"
                    | "future-incompat"
                    | "unused-externs"
                    | "unused-externs-silent"
            )
        })
    })
}
/// Whether a changed native library `-l` names causes a miss. Those in the search
/// directories are keyed if they have the usual endings, which others may lack only
/// if the name is given verbatim.
fn keyed(library: &str) -> bool {
    let name = library.rsplit(['=', ':']).next().unwrap_or(library);
    !library.contains("verbatim")
        || ENDINGS
            .iter()
            .any(|e| name.rsplit_once('.').is_some_and(|n| n.1 == *e))
}
struct SearchOperands {
    dependency: Vec<PathBuf>,
    scopes: Vec<(String, PathBuf)>,
    externs: Vec<(String, PathBuf)>,
}
fn operands(args: &[String]) -> Result<SearchOperands> {
    let mut dirs = vec![];
    let mut scopes = vec![];
    let mut edges = vec![];
    let mut names = BTreeSet::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--extern" || a.starts_with("--extern=") {
            let v = a
                .strip_prefix("--extern=")
                .or_else(|| it.next().map(String::as_str))
                .context("missing extern")?;
            let (name, path) = v.split_once('=').context("unbound extern")?;
            let p = PathBuf::from(path);
            ensure!(
                // A library and its metadata can be two files, each named once.
                ident(name)
                    && names.insert((name, p.extension().map(OsStr::to_owned)))
                    && absolute(&p)
                    && (normal(&p) || p.extension().is_some_and(|e| e == DLL_EXTENSION)),
                "unsupported explicit extern"
            );
            edges.push((name.to_owned(), p));
        } else if let Some(joined) = a.strip_prefix("-L") {
            let v = if joined.is_empty() {
                it.next().context("missing search path")?.as_str()
            } else {
                joined
            };
            let (kind, raw) = ["dependency", "crate", "native", "framework", "all"]
                .iter()
                .find_map(|k| {
                    v.strip_prefix(k)
                        .and_then(|v| v.strip_prefix('='))
                        .map(|raw| (*k, raw))
                })
                .unwrap_or(("all", v));
            ensure!(!raw.is_empty(), "empty compiler search path");
            let p = PathBuf::from(raw);
            scopes.push((kind.to_owned(), p.clone()));
            if kind == "dependency" || kind == "all" {
                dirs.push(p)
            }
        }
    }
    Ok(SearchOperands {
        dependency: dirs,
        scopes,
        externs: edges,
    })
}
fn ident(n: &str) -> bool {
    let mut b = n.bytes();
    b.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}
fn absolute(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}
fn normal(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|v| v.to_str()),
        Some("rlib" | "rmeta")
    )
}
/// What a compile makes, or why its result cannot be stored.
pub fn parse(raw: &[OsString], cwd: &Path) -> Result<Unit> {
    let a: Vec<String> = raw
        .iter()
        .map(|v| v.to_str().map(str::to_owned))
        .collect::<Option<_>>()
        .context("an argument is not UTF-8")?;
    let (mut name, mut out, mut source, mut suffix) = (None, None, None, None);
    let (mut kinds, mut emit, mut checked, mut target) = (vec![], None, false, None);
    let mut it = a.iter().map(String::as_str);
    while let Some(w) = it.next() {
        let mut value = || it.next().with_context(|| format!("no value for {w}"));
        match w {
            "--crate-name" if name.is_none() => name = Some(value()?.to_owned()),
            "--out-dir" if out.is_none() => out = Some(cwd.join(value()?)),
            "--crate-type" => kinds.push(value()?),
            "--test" if kinds.is_empty() => kinds.push("test"),
            "--target" if target.is_none() => target = Some(value()?.to_owned()),
            "--emit=dep-info,metadata" => (emit, checked) = (Some(true), true),
            "--emit=dep-info,metadata,link" => emit = Some(true),
            "--emit=dep-info,link" => emit = Some(false),
            "-l" => {
                let library = value()?;
                ensure!(keyed(library), "argument -l {library}");
            }
            "--check-cfg"
            | "--cfg"
            | "--extern"
            | "-L"
            | "--cap-lints"
            | "--allow"
            | "--warn"
            | "--deny"
            | "--forbid"
            | "--force-warn"
            | "-A"
            | "-W"
            | "-D"
            | "-F"
            | "--remap-path-prefix" => {
                value()?;
            }
            "-C" => {
                let o = value()?;
                ensure!(known_codegen(o), "argument -C {o}");
                if let Some(s) = o.strip_prefix("extra-filename=") {
                    suffix = Some(s.to_owned());
                }
            }
            "-g" | "-O" => {}
            "-Z" => {
                let o = value()?;
                ensure!(known_unstable(o), "argument -Z {o}");
            }
            w if w.starts_with("-Z") && known_unstable(&w[2..]) => {}
            w if w.starts_with("-l") && keyed(&w[2..]) => {}
            w if json_messages(w) => {}
            w if w.starts_with("-C") && known_codegen(&w[2..]) => {}
            w if [
                "--edition=",
                "--error-format=",
                "--diagnostic-width=",
                "--cap-lints=",
                "--allow=",
                "--warn=",
                "--deny=",
                "--forbid=",
                "--force-warn=",
                "--remap-path-prefix=",
                "--remap-path-scope=",
                "--cfg=",
                "--check-cfg=",
                "--extern=",
                "-L",
                "-A",
                "-W",
                "-D",
                "-F",
            ]
            .iter()
            .any(|p| w.starts_with(p)) => {}
            w if source.is_none() && !w.starts_with('-') && w.ends_with(".rs") => {
                source = Some(PathBuf::from(w))
            }
            _ => bail!("argument {w}"),
        }
    }
    let mut a = a.clone();
    // The toolchain's own crate, named without a path.
    if let Some(i) = a.windows(2).position(|v| v == ["--extern", "proc_macro"]) {
        a.drain(i..i + 2);
    }
    let ops = operands(&a)?;
    // Newer Cargo gives every build script its own directory and no suffix.
    let name = name.context("no crate name")?;
    let suffix = suffix.unwrap_or_default();
    let stem = format!("{name}{suffix}");
    let mut slots = vec![format!("{stem}.d")];
    if emit.context("no dep-info or no linked output")? {
        slots.push(format!("lib{stem}.rmeta"));
    }
    if kinds.is_empty() {
        // What rustc builds then. Cargo leaves it out for `harness = false`. A source
        // that names another type gives other files, and is not stored.
        kinds.push("bin");
    }
    let mut linked = 0;
    // `cargo check` and Clippy: whatever the crate type, only metadata is left.
    for k in kinds.iter().filter(|_| !checked) {
        let (file, by_linker) = match *k {
            "lib" | "rlib" => (format!("lib{stem}.rlib"), 0),
            "staticlib" => (format!("lib{stem}.a"), 0),
            "proc-macro" | "dylib" | "cdylib" => (format!("lib{stem}.{DLL_EXTENSION}"), 1),
            "bin" | "test" => (stem.clone(), 1),
            k => bail!("crate type {k}"),
        };
        slots.push(file);
        linked += by_linker;
    }
    // The linker's list tells what one link read.
    ensure!(linked <= 1, "links more than one file");
    let given = source.context("no source file")?;
    let debug = Debug::of(target.as_deref());
    let options = codegen(raw);
    let mut last = options.iter().rev();
    let split = last.find_map(|(_, _, o)| o.strip_prefix("split-debuginfo="));
    let split = split.unwrap_or(debug.usual);
    Ok(Unit {
        debug,
        source: cwd.join(&given),
        given,
        out: out.context("no output directory")?,
        slots,
        links: linked == 1,
        bundles: !checked && kinds.contains(&"staticlib"),
        target,
        shows_folders: shows_folders(raw, &kinds, linked == 1),
        test: kinds.contains(&"test"),
        alone: false,
        macros: !checked && kinds == ["proc-macro"],
        incremental: codegen(raw)
            .iter()
            .find_map(|(_, _, o)| Some(cwd.join(o.strip_prefix("incremental=")?))),
        split: split != "off",
        unpacked: split == "unpacked",
        externs: ops.externs,
        dependency: ops.dependency.into_iter().map(|p| cwd.join(p)).collect(),
        search: ops
            .scopes
            .into_iter()
            .filter(|(k, _)| k != "dependency")
            .map(|(k, p)| (k, cwd.join(p)))
            .collect(),
        name,
        cwd: cwd.into(),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn of(s: &str) -> Result<Unit> {
        let args: Vec<_> = s.split_whitespace().map(Into::into).collect();
        parse(&args, Path::new("/w"))
    }
    #[test]
    fn only_compared_options_show_folders() -> Result<()> {
        let base = "--crate-name a src/lib.rs --emit=dep-info,link --out-dir /t --crate-type";
        let shows = |s: &str| of(&format!("{base} {s}")).map(|u| u.shows_folders);
        for s in [
            "lib",
            "bin -C opt-level=3",
            "lib -Clink-arg=-fuse-ld=lld -Ctarget-cpu=native",
        ] {
            assert!(shows(s)?, "{s}");
        }
        for s in [
            "cdylib",
            "bin -Clink-arg=-s",
            "lib -C instrument-coverage",
            "bin -Crpath",
            "lib -Zthreads=2",
            "lib -Z threads=2",
            "proc-macro -C debuginfo=1",
            "lib -C incremental=/i",
        ] {
            assert!(!shows(s)?, "{s}");
        }
        Ok(())
    }
    #[test]
    fn only_ordinary_libraries_are_storable() {
        let base = "--crate-name a --edition=2021 src/lib.rs --crate-type lib --emit=dep-info,metadata,link -C extra-filename=-1 --out-dir /t";
        assert_eq!(
            of(base).unwrap().slots,
            ["a-1.d", "liba-1.rmeta", "liba-1.rlib"]
        );
        for extra in [
            "--test",
            "@args",
            "-C profile-use=/x",
            "-Zunstable",
            "-l static:+verbatim=x.bin",
        ] {
            assert!(of(&format!("{base} {extra}")).is_err(), "{extra}");
        }
        assert!(of(&format!("{base} -l static:+verbatim=x.a")).is_ok());
        for linker in ["-Clinker-features=-lld", "-C linker-features=-lld"] {
            assert!(of(&format!("{base} {linker}")).is_ok(), "{linker}");
        }
        let elsewhere = of(&format!("{base} --target x86_64-unknown-linux-musl"));
        assert_eq!(
            elsewhere.unwrap().target.unwrap(),
            "x86_64-unknown-linux-musl"
        );
        for option in ["-Z", "-C"] {
            let both = "--extern b=/t/libb.rlib --extern b=/t/libb.rmeta";
            let u = of(&format!("{base} {option} embed-metadata=no {both}")).unwrap();
            assert_eq!(u.externs.len(), 2);
        }
        assert!(of(&format!("{base} --extern b=/t/b.rlib --extern b=/u/b.rlib")).is_err());
        // It changes what a library can load, in ways that nobody here knows.
        for option in ["priv", "noprelude", "new"] {
            let with = format!("{base} --extern {option}:b=/t/libb.rlib");
            assert!(of(&with).is_err(), "{option}");
        }
        let link = base.replace(",metadata", "");
        let kind = |k| of(&link.replace("type lib", k));
        assert_eq!(kind("type bin").unwrap().slots, ["a-1.d", "a-1"]);
        let m = kind("type proc-macro --extern proc_macro");
        assert_eq!(
            m.unwrap().slots,
            ["a-1.d", &*format!("liba-1.{DLL_EXTENSION}")]
        );
        let several = "type lib --crate-type cdylib --crate-type staticlib";
        let u = kind(several).unwrap();
        assert_eq!(
            u.slots,
            [
                "a-1.d",
                "liba-1.rlib",
                &*format!("liba-1.{DLL_EXTENSION}"),
                "liba-1.a"
            ]
        );
        assert!(u.links && u.bundles);
        assert!(kind("type dylib --crate-type cdylib").is_err());
    }
    #[test]
    fn state_counts_but_not_its_place() {
        let words = |s: &str| -> Vec<OsString> { s.split(' ').map(Into::into).collect() };
        for spelling in ["-C ", "-C", "--codegen="] {
            let of = |dir| format!("--test {spelling}incremental={dir} -C metadata=1");
            let kept = without_state_folder(&words(&of("/x")));
            assert_eq!(kept, words(&of("")));
        }
    }
    #[test]
    fn json_values_must_be_understood() {
        assert!(json_messages(
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat"
        ));
        assert!(json_messages(
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent"
        ));
        for v in [
            "--json=",
            "--json=artifacts,timings",
            "--json=artifacts,",
            "--json",
        ] {
            assert!(!json_messages(v), "{v}");
        }
    }
    #[test]
    fn debug_files_go_by_the_name_of_an_output() -> Result<()> {
        let a = "--crate-name a --crate-type lib --crate-type cdylib --emit=dep-info,link -C extra-filename=-1 --out-dir /t src/lib.rs -C split-debuginfo=";
        let of = |way: &str| {
            let raw: Vec<_> = format!("{a}{way}").split(' ').map(Into::into).collect();
            parse(&raw, Path::new("/w"))
        };
        assert!(!of("off")?.split);
        assert!(!of("packed -Csplit-debuginfo=off")?.split);
        assert!(of("off -C split-debuginfo=unpacked")?.split);
        let u = of("packed")?;
        assert!(u.split);
        let Debug { apart, whole, .. } = u.debug;
        for (name, ours) in [
            (&*format!("a-1.x.0-cgu.0{apart}"), true),
            (&*format!("liba-1.{DLL_EXTENSION}{whole}"), true),
            (&*format!("a-12.x.0-cgu.0{apart}"), false),
            (&*format!("a-1.x/../../y{apart}"), false),
            ("a-1.d", false),
            ("b.dwp", false),
        ] {
            assert_eq!(u.debug_file(name), ours, "{name}");
        }
        let to = |t: &str| of(&format!("unpacked --target {t}"));
        assert!(to("aarch64-apple-darwin")?.debug_file("a-1.x.0-cgu.0.rcgu.o"));
        assert!(to("x86_64-unknown-linux-gnu")?.debug_file("a-1.x.0-cgu.0.dwo"));
        Ok(())
    }
    #[test]
    fn kinds_and_order() -> Result<()> {
        let mut a = vec![];
        for k in ["dependency", "crate", "native", "framework", "all", ""] {
            let x = if k.is_empty() {
                "relative".into()
            } else {
                format!("{k}=relative")
            };
            a.extend(["-L".into(), x.clone(), format!("-L{x}")]);
        }
        let r = operands(&a)?;
        assert_eq!(
            r.scopes.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            [
                "dependency",
                "dependency",
                "crate",
                "crate",
                "native",
                "native",
                "framework",
                "framework",
                "all",
                "all",
                "all",
                "all"
            ]
        );
        assert_eq!(r.dependency.len(), 6);
        ensure!(operands(&["-L".into()]).is_err());
        Ok(())
    }
}
