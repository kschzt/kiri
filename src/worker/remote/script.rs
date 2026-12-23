//! Runs a build script on a worker, with the C compiles and other tools it starts.
//!
//! What a script reads is known only when it has run. `watch` lists every path it looks
//! for; while one of them is a file of this machine that the worker did not have, the
//! run does not count, and the script runs again with that file.
use super::{environment, inputs, ms, needed, package_files, watch, ENTER, NO_START, OUT};
use crate::{
    execution::{
        client::{Client, Done},
        paths::quote,
    },
    worker::{
        executor::{Request, Run},
        kinds::script_run::{declared, relevant, unrelated},
        sent::{shared, Sent},
        services::Services,
        stage::Stage,
        toolchain::{self, executable},
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Instant,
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
/// Each run finds what the one before could not get to, and costs a whole run.
const ROUNDS: u32 = 3;
/// Kiri itself, on the worker.
const KIRI: &str = "/.kiri/kiri";
/// Files of the output: paths looked for, the exit code, variables asked for, and files
/// made elsewhere.
const LOOKED: &str = "looked";
const CODE: &str = "code";
const ASKED: &str = "asked";
const STRAY: &str = "stray";

pub(super) async fn run(
    client: &Client,
    services: &Services,
    job: &Script<'_>,
) -> Result<(Run, Value)> {
    let began = Instant::now();
    let request = job.request;
    let key = Blob::of(&("tools of a build script", job.tools))?;
    let program = PathBuf::from(&request.program);
    let kiri = env::current_exe()?;
    let mut sent = Sent::default();
    let mut files: BTreeSet<_> = toolchain::files(job.sys)?.into_iter().collect();
    // Most scripts start rustc.
    let tools = vec![kiri.clone(), job.sys.join("bin/rustc")];
    needed(services, request, &key, tools)?;
    files.extend(shared(&services.digests, request, [&program])?);
    files.insert(program);
    for t in &job.trees {
        package_files(t, &mut files)?;
        sent.folder(t);
    }
    for p in &files {
        sent.add(p);
    }
    sent.folder(&request.cwd);
    let out = sent.dir(job.out);
    sent.folder(&out);
    let mut vars = environment(request, relevant)?;
    vars.extend(chosen(request, job.sys)?);
    let (mut round, mut lacked) = (0, vec![]);
    loop {
        round += 1;
        // Also what other scripts have found meanwhile.
        for p in services
            .needed
            .lock()
            .unwrap()
            .get(&key)
            .into_iter()
            .flatten()
        {
            sent.look(p);
        }
        let (mut inputs, mut facts) = inputs(services, &sent)?;
        let own = services.digests.of(&kiri)?;
        inputs.put(Path::new(KIRI), own.clone(), true)?;
        inputs.local.insert(own, kiri.clone());
        facts["prepared_ms"] = json!(ms(began));
        let tmp = tempfile::tempdir()?;
        let command = command(job, &vars, &sent.links, &out)?;
        let done = client.run(&command, inputs, OUT, tmp.path()).await?;
        facts["remote_ms"] = json!(ms(began));
        facts["rounds"] = json!(round);
        facts["lacked"] = json!(lacked);
        let error = || String::from_utf8_lossy(&done.stderr).trim().to_owned();
        ensure!(done.exit == 0, "the worker cannot run it: {}", error());
        let looked = read(client, &done, LOOKED, tmp.path()).await?;
        let looked = looked.split(|b| *b == 0).filter(|p| !p.is_empty());
        let looked: Vec<_> = looked.map(OsStr::from_bytes).collect();
        let before = sent.len();
        let more = missing(&mut sent, &looked, job.out)?;
        let mut more = around(services, request, more)?;
        let tools: Vec<_> = more.iter().map(PathBuf::from).collect();
        let tools: Vec<_> = tools.into_iter().filter(|p| program_file(p)).collect();
        if !tools.is_empty() {
            // Best effort. It saves a round: the loader looks for them one by one.
            let libraries = shared(&services.digests, request, &tools).unwrap_or_default();
            more.extend(libraries.into_iter().map(PathBuf::into_os_string));
        }
        more.extend(
            looked
                .iter()
                .filter(|p| known(Path::new(p)))
                .map(Into::into),
        );
        let new: Vec<_> = more.into_iter().filter(|p| sent.look(p)).collect();
        // Other scripts have packages of their own.
        let own = |p: &&OsString| job.trees.iter().any(|t| Path::new(p).starts_with(t));
        let shared = new
            .iter()
            .filter(|p| !own(p) && !Path::new(p).starts_with(&out));
        {
            let mut needed = services.needed.lock().unwrap();
            needed
                .entry(key.clone())
                .or_default()
                .extend(shared.cloned());
        }
        if !new.is_empty() || sent.len() > before {
            let few = new.iter().take(5).map(|p| p.to_string_lossy().into_owned());
            let few: Vec<_> = few.collect();
            ensure!(
                round < ROUNDS,
                "it lacked files in run {round} too: {few:?}"
            );
            lacked.push(few);
            continue;
        }
        let code = read(client, &done, CODE, tmp.path()).await?;
        // The network, for one, may only be here.
        ensure!(code == b"0\n", "the script failed there: {}", error());
        let stray = read(client, &done, STRAY, tmp.path()).await?;
        let stray = String::from_utf8_lossy(&stray);
        ensure!(
            stray.is_empty(),
            "it writes outside OUT_DIR: {}",
            stray.trim()
        );
        let asked = read(client, &done, ASKED, tmp.path()).await?;
        let text = |n: &[u8]| String::from_utf8_lossy(n).into_owned();
        let mut names = declared(&done.stdout).env;
        names.extend(asked.split(|b| *b == 0).filter(|n| !n.is_empty()).map(text));
        // Any may be a token, and others can read the action.
        let known = |k: &str| vars.contains_key(k) || unrelated(k);
        let unsent = names.iter().find(|k| !known(k) && request.var(k).is_some());
        if let Some(k) = unsent {
            bail!("it reads a variable of the user: {k}");
        }
        if let Some(list) = &job.asked {
            fs::write(list, asked)?;
        }
        let stage = Stage::beside(job.out)?;
        let archive = (done.output(job.archive)?, stage.join(job.archive));
        client.fetch([archive].into()).await?;
        (job.install)(stage.dir())?;
        let run = Run {
            status: ExitStatus::from_raw(0),
            stdout: done.stdout,
            stderr: done.stderr,
            printed: false,
            cost: None,
        };
        return Ok((run, facts));
    }
}
async fn read(client: &Client, done: &Done, name: &str, tmp: &Path) -> Result<Vec<u8>> {
    let blob = done.output(name)?;
    if blob.size == 0 {
        return Ok(vec![]);
    }
    let mut found = client.read([blob.clone()].into(), tmp).await?;
    found.remove(&blob).context("an output is missing")
}
/// What the worker's variables of these names are: its tools are those of this machine.
fn chosen(request: &Request, sys: &Path) -> Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for k in ["PATH", "RUSTC"] {
        let Some(v) = request.var(k) else { continue };
        vars.insert(k.into(), v.to_str().context("non-UTF-8 variable")?.into());
    }
    let rustc = executable(request, request.var("RUSTC").context("no RUSTC")?)?;
    if rustc.canonicalize()?.file_name() == Some(OsStr::new("rustup")) {
        // It would look for the user's settings to start this one.
        let real = sys.join("bin/rustc").into_os_string().into_string();
        vars.insert("RUSTC".into(), real.ok().context("non-UTF-8 path")?);
    }
    Ok(vars)
}
/// Not the worker's own, which are there.
fn known(p: &Path) -> bool {
    let own = ["/.kiri", "/proc", "/dev", "/sys"];
    p.is_absolute() && !own.iter().any(|d| p.starts_with(d))
}
/// Files of this machine that the script looked for and did not find on the worker.
fn missing(sent: &mut Sent, looked: &[&OsStr], out: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    for p in looked.iter().map(Path::new) {
        if !known(p) || p.starts_with(out) || !p.is_file() || sent.has(p) {
            continue;
        }
        ensure!(!secret(p), "it may hold a credential: {}", p.display());
        found.insert(p.into());
    }
    Ok(found)
}
/// Others can read the store, so a script that looks for one of these runs here instead.
fn secret(p: &Path) -> bool {
    // Such as `~/.netrc` and Cargo's credentials.
    let own = fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 == 0);
    // `.git/config` can hold the token of a checkout.
    own || p.components().any(|c| c.as_os_str() == ".git")
}
fn program_file(p: &Path) -> bool {
    use std::io::Read;
    let mut start = [0; 4];
    let read = fs::File::open(p).and_then(|mut f| f.read_exact(&mut start));
    read.is_ok() && start == *b"\x7fELF"
}

/// What goes with files that were missing, as a tool stops at the first that it cannot go
/// on without: the rest of their folder, and all of the C toolchain with one of its
/// programs.
fn around(
    services: &Services,
    request: &Request,
    missing: BTreeSet<PathBuf>,
) -> Result<BTreeSet<OsString>> {
    let mut more: BTreeSet<_> = missing.into_iter().map(PathBuf::into_os_string).collect();
    let tools = toolchain::tools(&services.digests, request)?;
    if more.iter().any(|p| tools.contains_key(Path::new(p))) {
        for p in tools.into_keys() {
            for (name, source) in C {
                if p.ends_with(name) {
                    more.extend(tried(request, &p, source)?);
                }
            }
            // The list of packages is no program.
            if program_file(&p) {
                more.insert(p.into());
            }
        }
    }
    let folders: BTreeSet<PathBuf> = more
        .iter()
        .map(Path::new)
        // What packages install. Settings and the user's own files go one by one.
        .filter(|p| ["/usr", "/lib", "/opt"].iter().any(|d| p.starts_with(d)))
        .filter(|p| p.is_file())
        .filter_map(|p| p.parent()?.canonicalize().ok())
        .collect();
    for f in folders {
        let mut all = Vec::new();
        if small(&f, &mut all, &mut 0) {
            let all = all.into_iter().filter(|p| !secret(p));
            more.extend(all.map(PathBuf::into_os_string));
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
fn tried(request: &Request, driver: &Path, source: &str) -> Result<BTreeSet<OsString>> {
    let dir = tempfile::tempdir()?;
    let at = |name: &str| dir.path().join(name);
    let include = if source.ends_with("cc") {
        "string"
    } else {
        "stdio.h"
    };
    let text = format!("#include <{include}>\nint main(void) {{ return 0; }}\n");
    fs::write(at(source), text)?;
    let steps = "\"$0\" -c \"$1\" -o main.o && ar crs main.a main.o && \"$0\" main.o -o main";
    request
        .start(env::current_exe()?)
        .args([
            OsStr::new(watch::FLAG),
            at("archive").as_ref(),
            at(LOOKED).as_ref(),
        ])
        .arg(at(ASKED))
        .args(["/bin/sh", "-c", steps])
        .args([driver.as_os_str(), OsStr::new(source)])
        .env("OUT_DIR", dir.path().join("none"))
        .current_dir(dir.path())
        .output()?;
    // Where a process may not be watched, the runs find these one by one.
    let looked = fs::read(at(LOOKED)).unwrap_or_default();
    let looked = looked.split(|b| *b == 0).map(OsStr::from_bytes);
    Ok(looked
        .filter(|p| {
            let p = Path::new(p);
            known(p) && p.exists() && !p.starts_with(dir.path()) && !secret(p)
        })
        .map(Into::into)
        .collect())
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

/// Everything is in files of the output, as not every service keeps the output of a
/// command that fails.
fn command(
    job: &Script,
    vars: &BTreeMap<String, String>,
    links: &BTreeMap<PathBuf, PathBuf>,
    out: &Path,
) -> Result<String> {
    let text = |p: &OsString| p.to_str().map(quote).context("non-UTF-8 argument");
    let path = |p: &Path| p.to_str().map(quote).context("non-UTF-8 path");
    let mut enter = ENTER.to_owned();
    for (at, to) in links {
        enter += &format!("link {} {}\n", path(to)?, path(at)?);
    }
    let vars = vars.iter().map(|(k, v)| quote(&format!("{k}={v}")));
    let args = job.request.args.iter().map(text);
    Ok(format!(
        "{enter}\
         [ -z \"$R\" ] || {{ echo 'no namespaces' >&2; exit {NO_START}; }}\n\
         O=$K/out; mkdir -p \"$K/tmp\" \"$O\" \"$ROOT\"{out} || exit {NO_START}\n\
         : >\"$K/start\"; sleep 0.02\n\
         env -i HOME=/.kiri/tmp TMPDIR=/.kiri/tmp {vars} \
         \"$unshare\" --root=\"$ROOT\" --wd={cwd} {KIRI} {flag} /{OUT}/{archive} /{OUT}/{LOOKED} /{OUT}/{ASKED} \
         {program} {args}\n\
         echo $? >\"$O/{CODE}\"; [ -e \"$O/{LOOKED}\" ] || exit {NO_START}\n\
         cd \"$ROOT\" && find . -xdev \\( -path ./.kiri -o -path ./proc -o -path ./dev -o -path .{out} \\) -prune \
         -o -newer .kiri/start ! -path . -print >\"$O/{STRAY}\"; exit 0\n",
        out = path(out)?,
        vars = vars.collect::<Vec<_>>().join(" "),
        cwd = path(&job.request.cwd)?,
        flag = watch::FLAG,
        archive = job.archive,
        program = path(Path::new(&job.request.program))?,
        args = args.collect::<Result<Vec<_>>>()?.join(" "),
    ))
}
