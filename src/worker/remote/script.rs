//! A build script on a worker, with the C compiles and other tools it starts.
//!
//! A script that does not find a tool or a header often goes on and builds something else,
//! so a run counts only when the worker had all that the script looked for.
use super::{is_program, quote, tried, Asked, Errand, Order, KIRI};
use crate::{
    execution::client::Client,
    worker::{
        asked,
        executor::{Request, Run},
        kinds::script_run::{declared, relevant, unrelated},
        linker::VARIABLES,
        sent::shared,
        services::Services,
        stage::Stage,
        toolchain::{self, c_compilers, executable},
    },
    Blob,
};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};

type Install<'a> = Box<dyn Fn(&Path) -> Result<()> + 'a>;
pub struct Script<'a> {
    pub request: &'a Request,
    pub sys: &'a Path,
    /// The compiler's identity.
    pub tools: &'a str,
    /// OUT_DIR.
    pub out: &'a Path,
    /// The package, and what other scripts made for this one.
    pub trees: Vec<PathBuf>,
    /// Takes the file ARCHIVE of a directory as OUT_DIR.
    pub archive: &'static str,
    /// Where to list the variables that the script asks for.
    pub asked: Option<PathBuf>,
    pub install: Install<'a>,
}

impl Script<'_> {
    pub async fn run(&self, client: &Client, services: &Services) -> Result<(Run, Value)> {
        let (request, sys) = (self.request, self.sys);
        let key = Blob::of(&("tools of a build script", self.tools, sys))?;
        let program = PathBuf::from(&request.program);
        // Most scripts start rustc.
        let tools = vec![sys.join("bin/rustc")];
        let mut errand = Errand::new(client, services, request, sys, key, tools, BTreeSet::new)?;
        // Other scripts have packages of their own.
        let own = self.trees.iter().cloned().chain([self.out.to_owned()]);
        errand.belongs(own.collect());
        let mut files: BTreeSet<_> = toolchain::files(sys)?.into_iter().collect();
        files.extend(shared(&services.digests, request, [&program])?);
        files.insert(program);
        for t in &self.trees {
            errand.sent.tree(t)?;
        }
        for p in files {
            errand.sent.look(p)?;
        }
        errand.vars = environment(request);
        errand.vars.extend(compiler(request, sys)?);
        errand.writes.push(self.out.join(""));

        let text = |p: &OsString| p.to_str().map(quote).context("non-UTF-8 argument");
        let words = [&request.program]
            .into_iter()
            .chain(&request.args)
            .map(text);
        let order = Order {
            words: words.collect::<Result<_>>()?,
            out: self.out,
            archive: self.archive,
            expanded: Path::new(""),
            after: "",
        };
        let with = |missing| around(services, request, sys, missing);
        let (done, mut asked) = errand.run(&order, with).await?;
        if let (Some(list), Some(names)) = (&self.asked, &asked.names) {
            let names = names.iter().filter(|n| *n != asked::SET);
            fs::write(list, names.map(|n| format!("{n}\0")).collect::<String>())?;
        }
        if let Some(names) = &mut asked.names {
            names.extend(declared(&done.stdout).env);
        }
        let mut compilers = c_compilers(request);
        compilers.extend(sys.join("bin/rustc").canonicalize());
        heard(&errand, &compilers, &asked)?;
        let stage = Stage::beside(self.out)?;
        let archive = (done.output(self.archive)?, stage.join(self.archive));
        client.fetch([archive].into()).await?;
        (self.install)(stage.dir())?;
        Ok((done.finished(), errand.facts))
    }
}
/// What RUSTC is on the worker.
fn compiler(request: &Request, sys: &Path) -> Result<[(String, String); 1]> {
    let given = request.var("RUSTC").context("no RUSTC")?;
    let real = executable(request, given)?.canonicalize()?;
    let rustc = match real.file_name() == Some(OsStr::new("rustup")) {
        // It would look for the user's settings to start this one.
        true => sys.join("bin/rustc").into_os_string(),
        false => given.to_owned(),
    };
    let rustc = rustc.into_string().ok().context("non-UTF-8 path")?;
    Ok([("RUSTC".into(), rustc)])
}

/// What goes with files and folders that were missing, as a tool stops at the first that it
/// cannot go on without: the rest of their folder, what is in those folders, and all of the
/// C toolchain with one of its programs.
fn around(
    services: &Services,
    request: &Request,
    sys: &Path,
    missing: BTreeSet<PathBuf>,
) -> Result<BTreeSet<OsString>> {
    let mut more: BTreeSet<_> = missing.into_iter().map(PathBuf::into_os_string).collect();
    let tools = toolchain::tools(&services.digests, request)?;
    // `/bin` and `/usr/bin` may be the same folder.
    let real = |p: &Path| p.canonicalize().ok();
    let programs: BTreeSet<_> = tools.keys().filter_map(|p| real(p)).collect();
    if more
        .iter()
        .any(|p| real(Path::new(p)).is_some_and(|p| programs.contains(&p)))
    {
        for p in tools.into_keys() {
            for (name, source) in C {
                if p.ends_with(name) {
                    more.extend(compiled(request, &p, source)?);
                }
            }
            // The list of packages is no program.
            if is_program(&p) {
                more.insert(p.into());
            }
        }
    }
    let folders: BTreeSet<PathBuf> = more
        .iter()
        .map(Path::new)
        // What packages install. Settings and the user's own files go one by one.
        .filter(|p| p.starts_with(sys) || ["/usr", "/lib", "/opt"].iter().any(|d| p.starts_with(d)))
        .filter_map(|p| if p.is_dir() { Some(p) } else { p.parent() })
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    for f in folders {
        let mut all = Vec::new();
        if small(&f, &mut all, &mut 0) {
            more.extend(all.into_iter().map(PathBuf::into_os_string));
        }
    }
    Ok(more)
}
/// Compiler drivers, and a source for each.
const C: [(&str, &str); 6] = [
    ("cc", "main.c"),
    ("gcc", "main.c"),
    ("clang", "main.c"),
    ("c++", "main.cc"),
    ("g++", "main.cc"),
    ("clang++", "main.cc"),
];
/// What a compiler looks for that makes a small program here. Not every compiler has
/// what the source includes.
fn compiled(request: &Request, driver: &Path, source: &str) -> Result<BTreeSet<OsString>> {
    let cc = source.ends_with("cc");
    let include = if cc { "string" } else { "stdio.h" };
    let text = format!("#include <{include}>\nint main(void) {{ return 0; }}\n");
    let steps = "\"$0\" -c \"$1\" -o main.o && ar crs main.a main.o && \"$0\" main.o -o main";
    let shell = ["/bin/sh", "-c", steps].map(OsStr::new);
    let command = [&shell[..], &[driver.as_os_str(), source.as_ref()]].concat();
    tried(request, source, &text, &command)
}
/// The files below `dir` that this user can read, unless they are too many to send for
/// the sake of one of them.
fn small(dir: &Path, found: &mut Vec<PathBuf>, size: &mut u64) -> bool {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            // A link could lead anywhere.
            if !p.is_symlink() && !small(&p, found, size) {
                return false;
            }
        } else if fs::File::open(&p).is_ok() {
            *size += fs::metadata(&p).map_or(0, |m| m.len());
            found.push(p);
        }
        if found.len() > 10_000 || *size > 200_000_000 {
            return false;
        }
    }
    true
}
/// Those that are set here and that the worker does not get.
fn unsent<'a>(errand: &'a Errand) -> BTreeSet<Cow<'a, str>> {
    let names = errand.request.env.keys().map(|k| k.to_string_lossy());
    let unsent = |k: &str| !errand.vars.contains_key(k) && !unrelated(k) && k != "LD_PRELOAD";
    names.filter(|k| unsent(k)).collect()
}
/// An error if it can have read a variable that is set here and was not sent. Only names
/// are told: the value may be a token, and others can read the store.
fn heard(errand: &Errand, compilers: &BTreeSet<PathBuf>, asked: &Asked) -> Result<()> {
    let unsent = unsent(errand);
    if unsent.is_empty() {
        return Ok(());
    }
    let few: Vec<_> = unsent.iter().take(5).collect();
    // Without the trap nobody can tell whether it read all at once.
    let names = asked.names.as_ref();
    let Some(names) = names.filter(|n| n.iter().any(|n| n == asked::SET)) else {
        bail!("nobody hears which variables it reads, and it did not get {few:?}");
    };
    if let Some(k) = names.iter().find(|k| unsent.contains(k.as_str())) {
        bail!("it reads a variable that stays here: {k}");
    }
    let real = |p: &Path| p.canonicalize().unwrap_or_default();
    let (sys, program) = (real(errand.sys), real(Path::new(&errand.request.program)));
    // It may run a macro, which can start anything.
    let rustc = |p: &Path| p.starts_with(sys.join("bin"));
    let compiler = |p: &Path| compilers.contains(p) || p.starts_with(sys.join("lib"));
    // What a compiler starts is a part of it.
    let mut parts = BTreeSet::new();
    loop {
        let before = parts.len();
        let of = |by| !rustc(by) && (compiler(by) || parts.contains(by));
        let more: Vec<_> = asked.started.iter().filter(|(_, by)| of(by)).collect();
        parts.extend(more.into_iter().map(|(p, _)| p.clone()));
        if parts.len() == before {
            break;
        }
    }
    for (p, by) in &asked.started {
        // This one was heard.
        let first = *p == program && by == Path::new(KIRI);
        if !first && !compiler(p) && (rustc(by) || !(compiler(by) || parts.contains(by))) {
            let p = p.display();
            bail!("nobody hears which variables {p} reads, and it did not get {few:?}");
        }
    }
    Ok(())
}
/// The variables that a worker gets: those named below. The action is stored where others can read it, so all others stay
/// here, whoever set them; see `Errand::heard`.
fn environment(request: &Request) -> BTreeMap<String, String> {
    let text = |s: &OsString| s.to_str().map(str::to_owned);
    let all = request.env.iter();
    let all = all.filter_map(|(k, v)| Some((text(k)?, text(v)?)));
    all.filter(|(k, _)| !unrelated(k) && ordinary(k)).collect()
}
/// What Cargo sets itself, what compilers and linkers read, and what describes a session or
/// a build of any user.
fn ordinary(k: &str) -> bool {
    let names = [
        "CARGO",
        "CARGO_CRATE_NAME",
        "CARGO_HOME",
        "CARGO_INCREMENTAL",
        "CARGO_PRIMARY_PACKAGE",
        "CI",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLORTERM",
        "DBUS_SESSION_BUS_ADDRESS",
        "DISPLAY",
        "EDITOR",
        "HOME",
        "HOSTNAME",
        "LANG",
        "LANGUAGE",
        "LD_LIBRARY_PATH",
        "LESSCLOSE",
        "LESSOPEN",
        "LOGNAME",
        "LS_COLORS",
        "MAIL",
        "NO_COLOR",
        "OLDPWD",
        "PAGER",
        "PATH",
        "PWD",
        "RUSTDOC",
        "RUSTDOCFLAGS",
        "RUSTFLAGS",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUST_BACKTRACE",
        "RUST_RECURSION_COUNT",
        "SHELL",
        "SHLVL",
        "SSH_AGENT_PID",
        "SSH_AUTH_SOCK",
        "SSH_CLIENT",
        "SSH_CONNECTION",
        "SSH_TTY",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
        "TERM",
        "TZ",
        "USER",
        "_",
    ];
    let sets = [
        "CARGO_BIN_",
        "CARGO_BUILD_",
        "CARGO_CFG_",
        "CARGO_ENCODED_",
        "CARGO_FEATURE_",
        "CARGO_MANIFEST_",
        "CARGO_PKG_",
        "CARGO_PROFILE_",
        "CARGO_RUSTC_",
        "CARGO_TARGET_",
        "CARGO_TERM_",
        "CARGO_TRIM_PATHS_",
        "CLIPPY_",
        "LC_",
        "XDG_",
    ];
    names.contains(&k)
        || sets.iter().any(|p| k.starts_with(p))
        || VARIABLES.contains(&k)
        // Of Cargo's own, only those above: a user may name anything like that.
        || (relevant(k) && !k.starts_with("CARGO_"))
}
