//! Runs a compile on a REAPI worker, at the service that is also the shared store.
//! Sends the client's own toolchain, so the result is what this machine would make.
pub mod script;
pub mod watch;

use super::{
    depinfo,
    executor::{Request, Run},
    files::{libraries, wait_for_writers},
    kinds::compile::{clippy_files, Link},
    linker,
    pipeline::Action,
    rustc::Unit,
    sent::{is_shared, mentioned, shared, Sent},
    services::Services,
    store::Store,
    toolchain::{self, executable},
};
use crate::{
    execution::{
        client::Client,
        paths::{quote, Roots},
        tree::Inputs,
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    future::Future,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Instant,
};

const SWITCH: &str = "KIRI_REMOTE";
const OUT: &str = ".kiri/out";
const ENTER: &str = include_str!("enter.sh");
/// An empty output that says the command ran at the paths of this machine.
const SAME_PATHS: &str = "same-paths";
/// Where the linker lists what it read.
const LINKED: &str = "linked";
/// The script's own exit codes: a result that would differ from a local one, and a
/// worker that could not start.
const UNLIKE_LOCAL: i32 = 125;
const NO_START: i32 = 124;

/// What a run on another machine needs.
pub enum Job<'a> {
    Compile(Compile<'a>),
    Script(script::Script<'a>),
}
pub struct Compile<'a> {
    pub request: &'a Request,
    pub unit: &'a Unit,
    pub sys: &'a Path,
    /// The compiler, and the linker if this links.
    pub tools: &'a Blob,
    /// Those that rustc reads.
    pub crates: BTreeSet<PathBuf>,
    pub link: Option<&'a Link>,
}
/// None: run it here. Nothing has been installed then.
pub fn run<A: Action>(
    services: &Services,
    action: &A,
    gone: impl Future<Output = ()>,
) -> Option<Run> {
    let request = action.request();
    if request.var(SWITCH)? != "on" {
        return None;
    }
    let tiers = services.stores.tiers();
    let shared = tiers.iter().find(|t| t.name == "shared")?;
    let done = services.stores.block_on(async {
        let store = shared.open().await?;
        let Store::Remote(store) = &*store else {
            return Ok(None);
        };
        let client = Client::over(store.clone());
        let job = action.elsewhere()?;
        tokio::select! {
            done = async {
                match &job {
                    Job::Compile(job) => compile(&client, services, job).await,
                    Job::Script(job) => script::run(&client, services, job).await,
                }
            } => done.map(Some),
            () = gone => bail!("nobody waits for it any more"),
        }
    });
    let (event, run) = match done {
        Ok(None) => return None,
        Ok(Some((run, facts))) => {
            let mut event = action.event("remote");
            for (k, v) in facts.as_object().into_iter().flatten() {
                event[k] = v.clone();
            }
            (event, Some(run))
        }
        Err(e) => {
            let mut event = action.event("remote_declined");
            event["reason"] = json!(format!("{e:#}"));
            (event, None)
        }
    };
    services.events.note(request, event);
    run
}

async fn compile(client: &Client, services: &Services, job: &Compile<'_>) -> Result<(Run, Value)> {
    let began = Instant::now();
    let (request, u, sys) = (job.request, job.unit, job.sys);
    // It makes this compile quicker, and a worker would start from nothing.
    ensure!(
        !u.has_state(),
        "rustc has state from an earlier compile here"
    );
    let real = executable(request, &request.program)?.canonicalize()?;
    let rustc = sys.join("bin/rustc");
    // Around rustc there is only a program of the same toolchain, Clippy. In rustc's place
    // any other program may add arguments of its own.
    let clippy = request.wrapped().then(|| real.clone());
    ensure!(
        clippy.is_some()
            || real == rustc.canonicalize()?
            || real.file_name() == Some(OsStr::new("rustup")),
        "RUSTC is not the toolchain's own compiler"
    );
    let package = PathBuf::from(
        request
            .var("CARGO_MANIFEST_DIR")
            .context("manifest directory")?,
    );
    let out_dir = request.var("OUT_DIR").map(PathBuf::from);
    let mut tools = vec![rustc];
    tools.extend(clippy.clone());
    tools.extend(job.link.iter().flat_map(|l| l.programs.clone()));
    let mut files = needed(services, request, job.tools, tools)?;
    files.extend(toolchain::files(sys)?);
    if clippy.is_some() {
        files.extend(clippy_files(request)?.into_iter().filter(|p| p.exists()));
    }
    let library = sys.join("lib/rustlib/src/rust/library");
    let mut trees = vec![package.clone(), library];
    trees.extend(out_dir.clone());
    for t in trees.iter().filter(|t| t.is_dir()) {
        package_files(t, &mut files)?;
    }
    files.insert(u.source.clone());
    files.extend(job.crates.iter().cloned());
    let built: Vec<_> = files.iter().filter_map(|p| sources(p, &u.cwd)).collect();
    files.extend(built.into_iter().flatten());
    for (kind, dir) in &u.search {
        files.extend(
            libraries(&services.digests, kind, dir)?
                .into_iter()
                .flatten()
                .map(|(p, _)| p),
        );
        if u.links {
            files.extend(linker::names(dir).iter().map(|n| dir.join(n)));
        }
    }
    let mut sent = Sent::default();
    for p in &files {
        sent.add(p);
    }

    let mut roots = vec![sys.to_owned(), package, u.cwd.clone()];
    roots.extend(out_dir);
    roots.extend(
        u.externs
            .iter()
            .filter_map(|(_, p)| Some(p.parent()?.into())),
    );
    roots.extend(u.dependency.iter().cloned());
    roots.extend(u.search.iter().map(|(_, d)| d.clone()));
    let roots = roots
        .into_iter()
        .map(|p| p.into_os_string().into_string().ok());
    let roots = Roots(roots.collect::<Option<_>>().context("non-UTF-8 path")?);

    let mut vars = environment(request, |k| {
        let known = ["LANG", "SOURCE_DATE_EPOCH", "RUST_BACKTRACE", "OUT_DIR"];
        let sets = ["CARGO_PKG_", "CARGO_MANIFEST_", "LC_"];
        known.contains(&k)
            || sets.iter().any(|p| k.starts_with(p))
            || (clippy.is_some() && k.starts_with("CLIPPY_"))
            || (u.links && linker::VARIABLES.contains(&k))
    })?;
    // Whether variables keep the paths of this machine, for code that embeds them.
    let mut as_here = false;
    loop {
        for (_, dir) in &u.search {
            sent.folder(dir);
        }
        sent.folder(&u.cwd);
        let out = sent.dir(&u.out);
        let (inputs, mut facts) = inputs(services, &sent)?;
        facts["prepared_ms"] = json!(ms(began));
        let tmp = tempfile::tempdir()?;
        let script = command(
            job,
            clippy.as_deref(),
            &roots,
            &vars,
            &sent.links,
            &out,
            as_here,
        )?;
        let done = client.run(&script, inputs, OUT, tmp.path()).await?;
        facts["same_paths"] = json!(done.output(SAME_PATHS).is_ok());
        facts["remote_ms"] = json!(ms(began));
        if done.exit != 0 {
            let text = String::from_utf8_lossy(&done.stderr);
            if done.exit == UNLIKE_LOCAL && !as_here {
                as_here = true;
                continue;
            }
            // rustc ends with 1 after reporting errors.
            ensure!(done.exit == 1, "worker cannot run rustc: {}", text.trim());
            let mut more = named_files(&text, &u.cwd);
            if let Some(link) = job.link {
                more.extend(mentioned(&text, &link.places(u)));
            }
            if text.contains("shared object file") {
                more.extend(shared(
                    &services.digests,
                    request,
                    files.iter().filter(|p| is_shared(p)),
                )?);
            }
            if learn(services, job.tools, &mut sent, more) {
                continue;
            }
            // It may be the lack of an input, which a macro can report in any words.
            bail!("the compile failed there: {}", text.trim());
        }
        let made = tempfile::tempdir_in(&u.out)?;
        let debug = done.names().filter(|n| u.debug_file(n));
        let outputs: Vec<_> = u.slots.iter().map(String::as_str).chain(debug).collect();
        let (mut fetch, mut copies) = (BTreeMap::new(), vec![]);
        for n in outputs.iter().copied().chain(u.links.then_some(LINKED)) {
            let to = made.path().join(n);
            match fetch.entry(done.output(n)?) {
                Entry::Vacant(e) => drop(e.insert(to)),
                Entry::Occupied(e) => copies.push((e.get().clone(), to)),
            }
        }
        client.fetch(fetch).await?;
        for (from, to) in copies {
            fs::copy(from, to)?;
        }
        let read = depinfo::parse(&fs::read(made.path().join(&u.slots[0]))?)?.env;
        let more: Vec<_> = read
            .into_keys()
            .filter(|k| !vars.contains_key(k))
            .filter_map(|k| Some((k.clone(), request.var(k)?.to_str()?.to_owned())))
            .collect();
        if !more.is_empty() {
            vars.extend(more);
            continue;
        }
        if let Some(link) = job.link {
            let list = fs::read_to_string(made.path().join(LINKED))?;
            // The linker took the first that fits of those that it saw.
            let read = linker::consumed(u, sys, &list)?;
            if learn(
                services,
                job.tools,
                &mut sent,
                linker::candidates(&link.dirs, &read),
            ) {
                continue;
            }
            fs::write(&link.list, list)?;
        }
        for n in outputs {
            let p = made.path().join(n);
            let mode = if done.executable(n)? { 0o755 } else { 0o644 };
            fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
            wait_for_writers(&p);
            fs::rename(p, u.out.join(n))?;
        }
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
impl Link {
    /// Where a file may be that the driver or the linker names without its directory.
    fn places(&self, u: &Unit) -> Vec<PathBuf> {
        let programs = self.programs.iter().filter_map(|p| p.parent());
        let search = u.search.iter().map(|(_, d)| d.as_path());
        let libraries = self.dirs.iter().map(PathBuf::as_path);
        programs
            .chain(search)
            .chain(libraries)
            .map(Into::into)
            .collect()
    }
}
/// The action's input tree, and what an event tells about it.
fn inputs(services: &Services, sent: &Sent) -> Result<(Inputs, Value)> {
    let mut inputs = Inputs::default();
    for dir in &sent.folders {
        inputs.dir(dir)?;
    }
    for p in &sent.names {
        inputs.empty(p)?;
    }
    for p in &sent.files {
        let blob = services.digests.of(p)?;
        let mode = fs::metadata(p)?.permissions().mode();
        inputs.put(p, blob.clone(), mode & 0o111 != 0)?;
        inputs.local.insert(blob, p.clone());
    }
    let size: u64 = inputs.local.keys().map(|b| b.size).sum();
    let facts = json!({"inputs":sent.files.len(),"input_bytes":size});
    Ok((inputs, facts))
}
/// `tools` and what they load, and what earlier runs with the same `key` have needed.
fn needed(
    services: &Services,
    request: &Request,
    key: &Blob,
    tools: Vec<PathBuf>,
) -> Result<BTreeSet<PathBuf>> {
    let paths = |known: &BTreeSet<OsString>| known.iter().map(PathBuf::from).collect();
    if let Some(known) = services.needed.lock().unwrap().get(key) {
        return Ok(paths(known));
    }
    let mut all = shared(&services.digests, request, &tools)?;
    all.extend(tools);
    let mut needed = services.needed.lock().unwrap();
    let known = needed.entry(key.clone()).or_default();
    known.extend(all.into_iter().map(PathBuf::into_os_string));
    Ok(paths(known))
}
/// Send `more` too, also with later runs of these tools. False: nothing of it is new.
fn learn(
    services: &Services,
    key: &Blob,
    sent: &mut Sent,
    more: impl IntoIterator<Item = PathBuf>,
) -> bool {
    let new: Vec<_> = more.into_iter().filter(|p| sent.add(p)).collect();
    let mut needed = services.needed.lock().unwrap();
    let known = needed.entry(key.clone()).or_default();
    known.extend(new.iter().map(|p| p.clone().into_os_string()));
    !new.is_empty()
}
fn ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}
/// Everything below `root` that a compile might open, hidden files too.
fn package_files(root: &Path, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    for e in fs::read_dir(root)? {
        let p = e?.path();
        if p.is_file() {
            found.insert(p);
        } else if p.is_dir()
            && p.file_name() != Some(OsStr::new(".git"))
            && !p.join("CACHEDIR.TAG").exists()
        {
            package_files(&p, found)?;
        }
    }
    Ok(())
}
/// The sources of a compiled crate, from the dep-info beside it. rustc reads them again
/// to expand and to quote the macros of that crate.
fn sources(library: &Path, cwd: &Path) -> Option<Vec<PathBuf>> {
    let compiled = ["rmeta", "rlib"].map(OsStr::new);
    library.extension().filter(|x| compiled.contains(x))?;
    let name = library.file_stem()?.to_str()?.strip_prefix("lib")?;
    let list = fs::read(library.with_file_name(format!("{name}.d"))).ok()?;
    let files = depinfo::parse(&list).ok()?.files.into_iter();
    Some(files.map(|p| cwd.join(p)).filter(|p| p.is_file()).collect())
}
/// What Cargo set for this command, and what `known` names. The action is stored where
/// others can read it, so the rest of the user's environment stays here.
fn environment(
    request: &Request,
    known: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, String>> {
    let parent = fs::read(format!("/proc/{}/environ", request.parent))?;
    let parent: BTreeSet<&[u8]> = parent.split(|b| *b == 0).collect();
    let text = |s: &OsString| s.to_str().map(str::to_owned);
    let private = [
        "RUSTC",
        "RUSTC_WRAPPER",
        "PATH",
        "HOME",
        "TMPDIR",
        "CARGO_MAKEFLAGS",
    ];
    let all = request.env.iter();
    let all = all.filter_map(|(k, v)| Some((text(k)?, text(v)?)));
    Ok(all
        .filter(|(k, v)| {
            let inherited = parent.contains(format!("{k}={v}").as_bytes());
            !k.starts_with("KIRI_") && !private.contains(&&**k) && (!inherited || known(k))
        })
        .collect())
}
/// Files here that the messages quote, such as one included from another directory.
fn named_files(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let quoted = text.split(['`', '\'', '"']);
    let files = quoted.map(|p| cwd.join(p)).filter(|p| p.is_file());
    files.collect()
}
/// The client's `/a/b` is `$R/a/b` on the worker, and `$R` is empty where the worker can
/// offer the client's own paths. Messages and dep-info come back in the client's spelling.
fn command(
    job: &Compile,
    clippy: Option<&Path>,
    roots: &Roots,
    vars: &BTreeMap<String, String>,
    links: &BTreeMap<PathBuf, PathBuf>,
    out: &Path,
    as_here: bool,
) -> Result<String> {
    let (sys, u) = (job.sys, job.unit);
    let text = |p: &Path| p.to_str().map(quote).context("non-UTF-8 path");
    // The driver is looked for by name, and so are the linkers it starts.
    let mut path: Vec<_> = job.link.iter().flat_map(|l| &l.programs).collect();
    path.dedup_by_key(|p| p.parent());
    let path = path.iter().filter_map(|p| p.parent());
    let path = path.chain(["/usr/bin", "/bin"].map(Path::new));
    let path = std::env::join_paths(path)?;
    let mut words = vec![
        format!("env -i PATH={}", text(Path::new(&path))?),
        "HOME=\"$R/.kiri/tmp\" TMPDIR=\"$R/.kiri/tmp\"".into(),
    ];
    words.extend(vars.iter().map(|(k, v)| {
        let pair = format!("{k}={v}");
        // Generated code is included through OUT_DIR, so that must lead somewhere.
        if as_here && k != "OUT_DIR" {
            quote(&pair)
        } else {
            roots.word(&pair)
        }
    }));
    words.push("\"$@\"".into());
    let rustc = sys.join("bin/rustc");
    for p in clippy.into_iter().chain([&*rustc]) {
        words.push(format!("\"$R\"{}", text(p)?));
    }
    words.push("${R:+\"--remap-path-prefix=$R/=/\"}".into());
    let list = job.link.map(|l| l.list.to_string_lossy());
    let list = list.unwrap_or_default();
    let mut args = job
        .request
        .args
        .iter()
        .skip(clippy.is_some() as usize)
        .map(|a| a.to_str().unwrap_or_default());
    while let Some(a) = args.next() {
        // The name of the temporary file differs each time.
        if let Some(report) = a.strip_suffix(&*list).filter(|_| u.links) {
            words.push(quote(&format!("{report}/.kiri/{LINKED}")));
            continue;
        }
        words.push(roots.word(a));
        if a == "--out-dir" {
            args.next();
            words.push(format!("\"$R\"{}", text(&u.out)?));
        }
    }
    let made = u.slots.iter().map(|n| quote(n)).collect::<Vec<_>>();
    // See Unit::debug_file(). How many there are is not known before.
    let mut debug = String::new();
    if u.split {
        let unit = quote(u.slots[0].strip_suffix('d').unwrap_or_default());
        debug = format!(
            "for f in \"$made\"/{unit}*.dwo \"$made\"/*.dwp; do [ ! -f \"$f\" ] || mv \"$f\" \"$O\"; done\n"
        );
    }
    let mut enter = ENTER.to_owned();
    for (at, to) in links {
        enter += &format!("link {} {}\n", text(to)?, text(at)?);
    }
    if u.links {
        enter += &format!(
            "[ -z \"$R\" ] || {{ echo 'no namespaces to link in' >&2; exit {NO_START}; }}\n"
        );
    }
    Ok(format!(
        "{enter}\
         O=$K/out; made=\"$ROOT\"{out}\n\
         mkdir -p \"$K/tmp\" \"$O\" \"$made\" || exit {NO_START}\n\
         if [ -z \"$R\" ]; then set -- \"$unshare\" \"--root=$ROOT\" --wd={cwd}\n\
         else set --; cd \"$R\"{cwd} || exit {NO_START}; fi\n\
         {words} >\"$K/stdout\" 2>\"$K/stderr\"; rc=$?\n\
         [ $rc != 0 ] || (cd \"$made\" && mv {made} \"$O\") || exit {NO_START}\n\
         {debug}\
         [ ! -e \"$K/{LINKED}\" ] || mv \"$K/{LINKED}\" \"$O\"\n\
         if [ $rc = 0 ] && grep -sqF -- \"${{R:-/.kiri/}}\" \"$O\"/*.rmeta \"$O\"/*.rlib \"$O\"/*.dwo; then\n\
         echo 'the result contains a path of the worker' >&2; exit {UNLIKE_LOCAL}; fi\n\
         if [ -z \"$R\" ]; then\n\
         : >\"$O/{SAME_PATHS}\"; cat \"$K/stdout\"; cat \"$K/stderr\" >&2; exit $rc; fi\n\
         client() {{ sed -e \"s|$R/|/|g\" \"$1\"; }}\n\
         for f in \"$O\"/*.d; do [ -f \"$f\" ] && client \"$f\" >\"$K/d\" && cat \"$K/d\" >\"$f\"; done\n\
         client \"$K/stdout\"; client \"$K/stderr\" >&2; exit $rc\n",
        cwd = text(&u.cwd)?,
        out = text(out)?,
        made = made.join(" "),
        debug = debug,
        words = words.join(" "),
    ))
}
