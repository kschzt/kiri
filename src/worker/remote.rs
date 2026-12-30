//! Runs a command on a REAPI worker, at the service that is also the shared store.
//!
//! The worker gets the files of this machine, at the paths they have here, so the result is
//! what this machine would make. What a command reads is known only when it has run. So
//! `watch` runs it there and tells what it asked for. A file that is here and was not there
//! is sent, and the command runs again. Whatever else the worker did not have, or may have
//! had differently, means that the result does not count and the command runs here.
mod compile;
#[cfg(target_os = "linux")]
pub mod watch;

use super::{
    asked,
    digest::{each, Digests},
    executor::{Request, Run},
    kinds::compile::{package_variable, read_by_rustc},
    linker::VARIABLES,
    pieces,
    pipeline::Action,
    sent::{is_special, shared, Sent},
    services::Services,
    store::Store,
};
use crate::{
    execution::{
        client::{Client, Done},
        pool::Pool,
        tree::Inputs,
    },
    remote::{check, Remote, Unreachable},
    Blob,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
pub use compile::Job;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    future::Future,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const SWITCH: &str = "KIRI_REMOTE";
/// How many seconds one command may take on a worker.
const LIMIT: &str = "KIRI_REMOTE_TIMEOUT";
const USUAL: Duration = Duration::from_secs(600);
const OUT: &str = ".kiri/out";
const ENTER: &str = include_str!("enter.sh");
/// The exit code of ENTER where the worker cannot offer the client's paths.
const NO_START: i32 = 124;
/// The exit code of a run where `watch` left no list: it did not start, or was killed.
const NO_LIST: i32 = 125;
/// Kiri itself, on the worker.
const KIRI: &str = "/.kiri/kiri";
/// The argument that starts this program as `watch`.
const WATCH: &str = "--watch";
/// The argument that starts it to put pieces of the files after it into the output, in place of
/// those that are large. A service takes one stream for each file, which can be slow.
const SPLIT: &str = "--split";
pub fn is_on_worker() -> bool {
    env::args_os()
        .nth(1)
        .is_some_and(|a| a == WATCH || a == SPLIT)
}
/// What this program was started for on a worker.
pub fn on_worker() -> io::Result<i32> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    #[cfg(target_os = "linux")]
    if args[0] == WATCH {
        return watch::run(&args[1..]);
    }
    let split = |f| pieces::split(Path::new(f), &Path::new("/").join(OUT));
    args[1..]
        .iter()
        .try_for_each(split)
        .map_err(io::Error::other)?;
    Ok(0)
}
/// The file that `watch` writes. One for all, because a service stores each file for itself. It
/// has these parts, each with its name first and an empty name at its end: how the command ended,
/// and how many microseconds it took under `watch`;
const SEEN: &str = "seen";
const CODE: &str = "code";
const TOOK: &str = "took";
/// paths looked for; programs started, each before the one that started it; and variables asked
/// for, unless the command could not be heard;
const LOOKED: &str = "looked";
const STARTED: &str = "started";
const ASKED: &str = "asked";
/// paths about the machine that are not there; what it wrote to outside of its own memory; and
/// what it did that `watch` cannot tell more about.
const GONE: &str = "gone";
const CHANGED: &str = "changed";
const STRANGE: &str = "strange";
type Parts = BTreeMap<String, Vec<OsString>>;
fn parts(seen: &[u8]) -> Parts {
    let mut parts = Parts::new();
    let mut names = seen.split(|b| *b == 0);
    while let Some(part) = names.next().filter(|n| !n.is_empty()) {
        let all = names.by_ref().take_while(|n| !n.is_empty());
        let all = all.map(|n| OsStr::from_bytes(n).to_owned()).collect();
        parts.insert(String::from_utf8_lossy(part).into_owned(), all);
    }
    parts
}

/// Whether this process is asked to use workers, and there can be some.
pub fn wanted() -> bool {
    let on = env::var_os(SWITCH).is_some_and(|v| v == "on");
    let url = env::var("KIRI_STORE_URL").unwrap_or_default();
    cfg!(target_os = "linux") && on && !url.starts_with("file://") && check(&url).is_ok()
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
    let stores = &services.stores;
    let workers = stores.workers()?;
    if !cfg!(target_os = "linux") {
        let why = "remote building works on Linux only for now, so this build runs here";
        services.events.say(why.into());
        return None;
    }
    let job = action.job()?;
    let began = Instant::now();
    let mut parts = BTreeMap::new();
    let done = stores.block_on(async {
        let store = workers.open().await?;
        let (Store::Remote(service), Some(pool)) = (&*store, &workers.pool) else {
            bail!("a folder has no workers");
        };
        let limit = request.var(LIMIT).and_then(|v| v.to_str()?.parse().ok());
        let limit = limit.map_or(USUAL, Duration::from_secs);
        let client = Client::over(service.clone(), limit, pool.clone());
        let job = job?;
        let done = tokio::select! {
            done = job.run(&client, services) => done,
            () = gone => bail!("nobody waits for it any more"),
        };
        parts = client.took();
        done
    });
    let (mut event, run) = match done {
        Ok((run, facts)) => {
            let mut event = action.event("remote");
            for (k, v) in facts.as_object().into_iter().flatten() {
                event[k] = v.clone();
            }
            (event, Some(run))
        }
        Err(e) => {
            let status = e.downcast_ref::<tonic::Status>();
            let away = status.is_some_and(|s| s.code() == tonic::Code::Unavailable);
            let e = if away { e.context(Unreachable) } else { e };
            stores.failed(workers, &e);
            if e.is::<Unreachable>() {
                let why = e.root_cause();
                let text = format!("building here and not on remote workers: {why}");
                services.events.say(text);
            }
            let mut event = action.event("remote_declined");
            event["reason"] = json!(format!("{e:#}"));
            (event, None)
        }
    };
    event["remote_ms"] = json!(ms(began));
    for (part, ms) in parts {
        event[part] = json!(ms);
    }
    services.events.note(request, event);
    run
}
/// Whether a worker takes an action now and can run commands like those of this machine. It
/// watches Kiri itself, which ends at once without anything to watch.
pub async fn ask(service: Arc<Remote>, pool: &Pool) -> Result<()> {
    // The workers count as lost until this ends well.
    let client = Client::over(service, USUAL, pool.apart().into());
    let (tmp, digests) = (tempfile::tempdir()?, Digests::new(None));
    let request = Request {
        program: env::current_exe()?.into(),
        args: vec![],
        cwd: "/".into(),
        env: env::vars_os().collect(),
        script: false,
        doctest: None,
        id: String::new(),
        watch: None,
        announced: false,
    };
    let mut sent = Sent::default();
    // A static program loads nothing.
    let loaded = loaded(&digests, &request, &[env::current_exe()?]);
    for p in loaded.unwrap_or_default() {
        sent.look(&p)?;
    }
    let order = Order {
        words: vec![KIRI.into(), WATCH.into()],
        out: Path::new("/"),
        expanded: Path::new("/"),
        split: vec![],
        after: "",
    };
    let (inputs, folders) = inputs(&sent, &digests)?;
    let vars = environment(&request, &[]);
    let script = script(&sent, &folders, &vars, &request.cwd, &order)?;
    let done = client.run(&script, inputs, OUT, tmp.path()).await?;
    started(&client.pool, &done)
}
/// An error if the worker did not get as far as to run the command.
fn started(pool: &Pool, done: &Done) -> Result<()> {
    let error = String::from_utf8_lossy(&done.stderr);
    let error = error.trim();
    let none = match done.exit {
        0 => {
            pool.complete();
            return Ok(());
        }
        NO_START => format!("the worker has no namespaces: {error}"),
        // One that was killed says nothing about workers that have done their work before.
        NO_LIST if done.names().next().is_none() && !pool.has_completed() => {
            let last = error.lines().last().unwrap_or_default();
            format!(
                "the workers cannot start programs of this machine ({}): {last}",
                env::consts::ARCH
            )
        }
        _ => bail!("the worker cannot run it: {error}"),
    };
    Err(anyhow!(none).context(Unreachable))
}
/// What these programs need to start.
fn loaded(digests: &Digests, request: &Request, programs: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
    let mut all = shared(digests, request, programs)?;
    // Where the loader looks for libraries first.
    all.insert("/etc/ld.so.cache".into());
    Ok(all)
}
/// The action's input tree: these files, and Kiri. `script` puts the folders where they belong.
fn inputs(sent: &Sent, digests: &Digests) -> Result<(Inputs, Vec<String>)> {
    let mut inputs = Inputs::default();
    for dir in &sent.folders {
        inputs.dir(dir)?;
    }
    for p in &sent.names {
        inputs.empty(p)?;
    }
    for (p, blob) in each(&sent.files, |p| digests.of(p))? {
        let mode = fs::metadata(p)?.permissions().mode();
        inputs.put(p, blob.clone(), mode & 0o111 != 0)?;
        inputs.local.insert(blob, p.into());
    }
    let (mut inputs, folders) = inputs.gathered(".kiri");
    let kiri = env::current_exe()?;
    let digest = digests.of(&kiri)?;
    inputs.put(Path::new(KIRI), digest.clone(), true)?;
    inputs.local.insert(digest, kiri);
    Ok((inputs, folders))
}
/// Everything is in files of the output, as not every service keeps the output of a
/// command that fails.
fn script(
    sent: &Sent,
    folders: &[String],
    vars: &BTreeMap<String, String>,
    cwd: &Path,
    order: &Order,
) -> Result<String> {
    let path = |p: &Path| p.to_str().map(quote).context("non-UTF-8 path");
    // Before anything else is made: what is there already would take a folder into itself.
    let above = folders
        .iter()
        .map(|p| quote(&format!(".{}", &p[..p.rfind('/').unwrap_or(0)])));
    let above: BTreeSet<_> = above.collect();
    let moves = folders.iter().enumerate();
    let moves = moves.map(|(n, p)| format!(" &&\n    mv .kiri/{n} {}", quote(&format!(".{p}"))));
    let above = above.into_iter().collect::<Vec<_>>().join(" ");
    let moves: String = moves.collect();
    let mut enter = format!("place() {{\n    mkdir -p {above}{moves}\n}}\n{ENTER}");
    for (at, to) in &sent.links {
        enter += &format!("link {} {}\n", path(to)?, path(at)?);
    }
    let vars = vars.iter().map(|(k, v)| quote(&format!("{k}={v}")));
    let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
    let vars = vars.collect::<Vec<_>>().join(" ");
    let cwd = path(cwd)?;
    let inside = |vars: &str, args: &str| {
        format!(
            "env -i {vars} \"$unshare\" --map-user={user} --map-group={group} --root=\"$ROOT\" \
             --wd={cwd} {KIRI} {args} </dev/null"
        )
    };
    let trap = asked::WANTED;
    let expanded = path(order.expanded)?;
    let words = order.words.join(" ");
    let run = inside(
        &format!("{trap}=1 {vars}"),
        &format!("{WATCH} /{OUT} {expanded} {words}"),
    );
    // What it cannot split is moved whole.
    let split = match order.split.is_empty() {
        true => String::new(),
        false => inside("", &format!("{SPLIT} {}", order.split.join(" "))) + " 2>/dev/null\n",
    };
    Ok(format!(
        "{enter}\
         O=$K/out; made=$ROOT{out}\n\
         {run}\n\
         [ -e \"$O/{SEEN}\" ] || exit {NO_LIST}\n\
         {split}{after}\nexit 0\n",
        out = path(order.out)?,
        after = order.after,
    ))
}

/// Each run finds what the one before could not get to, and costs a whole run. After one
/// repeat this machine is quicker. What was found is there when the next build needs it.
const ROUNDS: u32 = 2;
const NEEDED: &str = "remote-needed/1";
/// In the place of the tools: sources of dependencies that a message quoted.
fn messages() -> Result<Blob> {
    Blob::of(&"quoted sources")
}
/// The paths of `Services::needed` for this key, at first those of earlier builds.
fn needed(services: &Services, key: &Blob) -> Option<BTreeSet<OsString>> {
    if let Some(known) = services.needed.lock().unwrap().get(key) {
        return Some(known.clone());
    }
    let before = services.digests.recall(&(NEEDED, key))?;
    let mut all = services.needed.lock().unwrap();
    Some(all.entry(key.clone()).or_insert(before).clone())
}

/// One command on its way to a worker.
struct Errand<'a> {
    client: &'a Client,
    services: &'a Services,
    request: &'a Request,
    sys: &'a Path,
    /// Commands with the same tools tell each other what those look for.
    tools: Blob,
    sent: Sent,
    /// Sources of dependencies that were left out.
    left: BTreeSet<PathBuf>,
    vars: BTreeMap<String, String>,
    /// What only this command knows of: its package, and the like.
    own: Vec<PathBuf>,
    /// The beginnings of paths that it writes and that are brought here. What is there now
    /// says nothing.
    writes: Vec<PathBuf>,
    /// It lists these for what it was sent. What else is there does not belong to it.
    listed: Vec<PathBuf>,
    began: Instant,
    facts: Value,
    lacked: Vec<Vec<String>>,
    tmp: TempDir,
}
/// How to start the command, and shell commands after it.
struct Order<'a> {
    words: Vec<String>,
    /// Where it writes.
    out: &'a Path,
    /// The file that rustc opens after it has run all macros.
    expanded: &'a Path,
    /// What it may put into the output in pieces.
    split: Vec<String>,
    after: &'a str,
}
/// What a run asked for that the worker may have had otherwise.
struct Asked {
    /// Variables, as often as it asked for each. None: nobody could hear it.
    names: Option<Vec<String>>,
    /// Programs in the order of their start, with who started each.
    started: Vec<(PathBuf, PathBuf)>,
}
impl<'a> Errand<'a> {
    /// `tools` start on the worker, and `more` says what else they look for.
    fn new(
        client: &'a Client,
        services: &'a Services,
        request: &'a Request,
        sys: &'a Path,
        key: Blob,
        mut tools: Vec<PathBuf>,
        more: impl FnOnce() -> BTreeSet<OsString>,
    ) -> Result<Self> {
        let errand = Self {
            client,
            services,
            request,
            sys,
            tools: key,
            sent: Sent::default(),
            left: BTreeSet::new(),
            vars: BTreeMap::new(),
            own: vec![],
            writes: vec![],
            listed: vec![],
            began: Instant::now(),
            facts: json!({}),
            lacked: vec![],
            tmp: tempfile::tempdir()?,
        };
        if needed(services, &errand.tools).is_none() {
            tools.push(env::current_exe()?);
            let mut all = more();
            let libraries = loaded(&services.digests, request, &tools)?;
            all.extend(libraries.into_iter().chain(tools).map(Into::into));
            errand.learn(&errand.tools, all);
        }
        Ok(errand)
    }
    /// The folders of this command. Before anything is sent.
    fn belongs(&mut self, folders: Vec<PathBuf>) {
        self.sent = Sent::new(folders.iter().cloned().chain([self.sys.to_owned()]));
        self.own = folders;
    }
    /// Whether other commands may send it too, also those of other projects: a part of the
    /// system that this user can read.
    fn is_shared(&self, p: &Path) -> bool {
        let system = ["/usr", "/lib", "/lib64", "/opt", "/etc"].map(Path::new);
        let system = system.iter().chain([&self.sys]).any(|d| p.starts_with(d));
        let own = self.own.iter().any(|d| p.starts_with(d));
        system && !own && fs::File::open(p).is_ok()
    }
    /// Commands with the same key send these too, also in later builds.
    fn learn(&self, key: &Blob, paths: impl IntoIterator<Item = OsString>) {
        let mut needed = self.services.needed.lock().unwrap();
        let known = needed.entry(key.clone()).or_default();
        let before = known.len();
        known.extend(paths);
        if known.len() > before {
            let digests = &self.services.digests;
            digests.remember(&(NEEDED, key), known);
        }
    }
    /// Run it until the worker had all files that it looked for. An error if it failed.
    async fn run(&mut self, order: &Order<'_>) -> Result<(Done, Asked)> {
        let digests = &self.services.digests;
        let mut since = self.began;
        loop {
            // Also what others have found meanwhile.
            let needed = needed(self.services, &self.tools);
            for p in needed.into_iter().flatten() {
                // Others needed it. What this one asks for is checked afterwards.
                let _ = self.sent.look(&p);
            }
            self.sent.look(&self.request.cwd)?;
            self.sent.look(order.out)?;
            let (inputs, folders) = inputs(&self.sent, digests)?;
            let size: u64 = inputs.local.keys().map(|b| b.size).sum();
            self.facts = json!({"inputs":self.sent.files.len(),"input_bytes":size,
                "rounds":self.lacked.len() + 1,"lacked":self.lacked});
            let script = script(&self.sent, &folders, &self.vars, &self.request.cwd, order)?;
            self.client.add("find", since.elapsed());
            let done = self.client.run(&script, inputs, OUT, self.tmp.path());
            let done = done.await?;
            self.facts["output_bytes"] = json!(done.size());
            started(&self.client.pool, &done)?;
            since = Instant::now();
            let mut seen = parts(&self.read(&done, [SEEN]).await?[SEEN]);
            self.client.add("fetch", since.elapsed());
            since = Instant::now();
            let mut part = |name| seen.remove(name);
            let number = |part: Option<Vec<OsString>>| -> Result<u64> {
                let part = part.context("the list is not whole")?;
                let number = part.first().context("the list is not whole")?;
                Ok(number.to_string_lossy().parse()?)
            };
            let took = number(part(TOOK))?;
            self.client.add("command", Duration::from_micros(took));
            let looked = part(LOOKED).context("the list is not whole")?;
            let new = self.lacks(&looked)?;
            let failed = number(part(CODE))? != 0;
            // It fails with a source that its message quotes too. Any other file of a dependency
            // it can only include itself.
            let quoted = |p: &Path| self.left.contains(p) && p.extension() == Some("rs".as_ref());
            let vain = failed && new.iter().all(|p| quoted(Path::new(p)));
            if !new.is_empty() && !vain {
                let lacked = &self.lacked;
                let rounds = lacked.len() as u32;
                ensure!(
                    rounds < ROUNDS,
                    "it lacked files in {rounds} runs: {lacked:?}"
                );
                continue;
            }
            if let Some(what) = part(STRANGE).unwrap_or_default().first() {
                bail!("{}", what.display());
            }
            // It may be the lack of something, which a program can report in any words.
            let error = String::from_utf8_lossy(&done.stderr);
            ensure!(!failed, "it failed there: {}", error.trim());
            let gone = part(GONE).unwrap_or_default();
            for p in &looked {
                let at = self.sent.real(Path::new(p));
                let same = || gone.contains(p) && fs::symlink_metadata(&at).is_err();
                let listed = p.as_bytes().ends_with(b"/");
                let asks = is_special(&at);
                if asks && differs(&at, listed) && !same() {
                    bail!("it asks about the machine: {}", at.display());
                }
            }
            // A linker asks whether it may write there. What it makes in it is gone again.
            let temporary = self.request.var("TMPDIR").unwrap_or("/tmp".as_ref());
            for p in part(CHANGED)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p != temporary)
            {
                let at = self.sent.real(Path::new(&p));
                let fine = match is_special(&at) {
                    true => !differs(&at, false),
                    false => self.is_written(&p) || self.is_written(at.as_os_str()),
                };
                ensure!(fine, "it writes to {}, which would stay there", p.display());
            }
            let started = part(STARTED).unwrap_or_default();
            let started = started.chunks(2).filter_map(|c| match c {
                [program, by] => Some((program.into(), by.into())),
                _ => None,
            });
            let text = |n: OsString| n.to_string_lossy().into_owned();
            let asked = Asked {
                names: part(ASKED).map(|n| n.into_iter().map(text).collect()),
                started: started.collect(),
            };
            return Ok((done, asked));
        }
    }
    /// What the worker lacked and is here. The next run has it.
    fn lacks(&mut self, looked: &[OsString]) -> Result<Vec<OsString>> {
        // The kernel names a listed directory by where it really is.
        let own: BTreeSet<_> = self.listed.iter().map(|d| self.sent.real(d)).collect();
        let listed = |p: &OsString| p.as_bytes().ends_with(b"/") && own.contains(Path::new(p));
        let looked = looked.iter().filter(|p| !listed(p));
        let looked: Vec<_> = looked.filter(|p| !self.is_written(p)).cloned().collect();
        let mut new = vec![];
        for p in looked {
            // First, as the other one adds the links on the way too.
            if self.sent.look(&p)? || !self.sent.whole(Path::new(&p)) {
                let at = Path::new(&p);
                ensure!(
                    self.sent.whole(at),
                    "it may hold a credential: {}",
                    at.display()
                );
                // Best effort, to save a run.
                let _ = self.sent.open(at);
                new.push(p);
            }
        }
        if new.is_empty() {
            return Ok(new);
        }
        let few = new.iter().take(5).map(|p| p.to_string_lossy().into_owned());
        self.lacked.push(few.collect());
        let (left, more) = new
            .iter()
            .cloned()
            .partition::<Vec<_>, _>(|p| self.left.contains(Path::new(p)));
        self.learn(&messages()?, left);
        // The loader stops at the first library that it misses, and each would cost a run.
        let mut more = more;
        let libraries: Vec<_> = more
            .iter()
            .map(PathBuf::from)
            .filter(|p| is_elf(p))
            .collect();
        if !libraries.is_empty() {
            let loaded = shared(&self.services.digests, self.request, &libraries);
            for p in loaded.unwrap_or_default() {
                let _ = self.sent.look(&p);
                more.push(p.into());
            }
        }
        let shared = more.into_iter().filter(|p| self.is_shared(Path::new(p)));
        self.learn(&self.tools, shared);
        Ok(new)
    }
    /// Whether this path is one of those that it writes to, or only the worker's.
    fn is_written(&self, p: &OsStr) -> bool {
        let begins = |w: &PathBuf| p.as_bytes().starts_with(w.as_os_str().as_bytes());
        is_special(Path::new(p)) || self.writes.iter().any(begins)
    }
    /// An error if a variable that is set here can have been read, and the worker did not get
    /// it; or a program ran that is no part of rustc. Only names are told: the value may be a
    /// token, and others can read the store.
    fn heard(&self, asked: &Asked, compiler: &Path, linkers: &[PathBuf]) -> Result<()> {
        let names = asked.names.as_ref();
        // Without the trap nobody can tell whether it read all at once.
        let names = names.filter(|n| n.iter().any(|n| n == asked::SET));
        let names = names.context("nobody hears which variables it reads")?;
        let mut once = BTreeSet::from(JOBS);
        for k in names {
            let stays = self.request.var(k).is_some() && !self.vars.contains_key(k);
            // The first time it is rustc.
            if stays && !once.remove(k.as_str()) {
                bail!("it reads a variable that stays here: {k}");
            }
        }
        // rustc starts the linker, and that starts its parts. Any other program can only come
        // from a macro, and nobody knows what it reads.
        let real = |p: &PathBuf| p.canonicalize().ok();
        let linkers: BTreeSet<_> = linkers.iter().filter_map(real).collect();
        let mut parts = BTreeSet::new();
        for (p, by) in &asked.started {
            let known = match p == compiler {
                true => by == Path::new(KIRI),
                false => parts.contains(by) || by == compiler && linkers.contains(p),
            };
            ensure!(known, "a macro starts {}", p.display());
            parts.extend((p != compiler).then_some(p));
        }
        Ok(())
    }
    /// The contents of these files of the output.
    async fn read<'n>(
        &self,
        done: &Done,
        names: impl IntoIterator<Item = &'n str>,
    ) -> Result<BTreeMap<&'n str, Vec<u8>>> {
        let blobs = names.into_iter().map(|n| Ok((n, done.output(n)?)));
        let blobs: BTreeMap<_, _> = blobs.collect::<Result<_>>()?;
        let full = blobs.values().filter(|b| b.size > 0).cloned().collect();
        let found = self.client.read(full, self.tmp.path()).await?;
        let read = |b| found.get(&b).cloned().unwrap_or_default();
        Ok(blobs.into_iter().map(|(n, b)| (n, read(b))).collect())
    }
}
impl Done {
    fn finished(self) -> Run {
        Run {
            status: ExitStatus::from_raw(0),
            stdout: self.stdout,
            stderr: self.stderr,
            printed: false,
            cost: None,
        }
    }
}
/// Whether it is a program or a library.
fn is_elf(p: &Path) -> bool {
    let mut magic = [0; 4];
    let read = fs::File::open(p).and_then(|mut f| f.read_exact(&mut magic));
    read.is_ok() && magic == *b"\x7fELF"
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
/// Whether the answer here may be another one. rustc and linkers look at themselves, and at
/// how much memory and how many processors they may use.
fn differs(p: &Path, listed: bool) -> bool {
    let whole = [
        "/proc",
        "/sys",
        "/dev",
        "/dev/null",
        "/dev/random",
        "/dev/tty",
        "/dev/urandom",
        "/proc/self/auxv",
        "/proc/self/cgroup",
        "/proc/self/exe",
        "/proc/self/fd",
        "/proc/self/maps",
        "/proc/self/statm",
    ];
    let below = [
        // Made for this command.
        "/.kiri",
        "/proc/sys/vm",
        "/sys/devices/system/cpu",
        "/sys/fs/cgroup",
        "/sys/kernel/mm",
    ];
    // What it has open, but nothing below an open folder.
    let number = |n: &OsStr| n.as_bytes().iter().all(u8::is_ascii_digit);
    let open = p.parent() == Some(Path::new("/proc/self/fd")) && p.file_name().is_some_and(number);
    let known = !listed && (open || whole.iter().any(|d| p == Path::new(d)));
    !known && !below.iter().any(|d| p.starts_with(d))
}
/// What `command` looks for here, run beside a file `source` that holds `text`.
fn tried(
    request: &Request,
    source: &str,
    text: &str,
    command: &[&OsStr],
) -> Result<BTreeSet<OsString>> {
    let dir = tempfile::tempdir()?;
    let at = |name: &str| dir.path().join(name);
    fs::write(at(source), text)?;
    request
        .start(env::current_exe()?)
        .args([OsStr::new(WATCH), dir.path().as_ref()])
        .arg("")
        .args(command)
        .current_dir(dir.path())
        .output()?;
    // Where a process may not be watched, the runs find these one by one.
    let looked = parts(&fs::read(at(SEEN)).unwrap_or_default()).remove(LOOKED);
    let here = |p: &OsString| {
        let p = Path::new(p);
        p.is_absolute() && !is_special(p) && p.exists() && !p.starts_with(dir.path())
    };
    Ok(looked.into_iter().flatten().filter(here).collect())
}
fn ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}
/// rustc asks for these once, to share the processors with other jobs, and goes on without.
/// They name what is open on this machine.
const JOBS: [&str; 3] = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];
/// The variables that a worker gets: those named below, and those that the package's build
/// script set, `made`. The action is stored where others can read it, so all others stay
/// here, whoever set them; see `Errand::heard`.
fn environment(request: &Request, made: &[&str]) -> BTreeMap<String, String> {
    let text = |s: &OsString| s.to_str().map(str::to_owned);
    let all = request.env.iter();
    let all = all.filter_map(|(k, v)| Some((text(k)?, text(v)?)));
    all.filter(|(k, v)| ordinary(k) || made.contains(&&*format!("{k}={v}")))
        .collect()
}
/// What Cargo sets for a compile, and what rustc and linkers read.
fn ordinary(k: &str) -> bool {
    let names = [
        "CARGO",
        "CARGO_BIN_NAME",
        "CARGO_PRIMARY_PACKAGE",
        "CARGO_RUSTC_CURRENT_DIR",
        "CARGO_TARGET_TMPDIR",
        "CI",
        "HOME",
        "LANG",
        "LANGUAGE",
        "LD_LIBRARY_PATH",
        "PATH",
        "RUST_BACKTRACE",
        "RUST_MIN_STACK",
        "SYSROOT",
        "TMPDIR",
    ];
    let sets = ["CARGO_BIN_EXE_", "CLIPPY_", "LC_"];
    names.contains(&k)
        || sets.iter().any(|p| k.starts_with(p))
        || VARIABLES.contains(&k)
        || package_variable(k)
        || read_by_rustc(OsStr::new(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_killed_run_says_nothing_about_workers_that_did_their_work() {
        let pool = Pool::new(USUAL, "");
        let ended = |exit| {
            let done = Done {
                exit,
                stdout: vec![],
                stderr: b"first\nExec format error\n".into(),
                tree: Default::default(),
            };
            started(&pool, &done).map_err(|e| (e.is::<Unreachable>(), e.root_cause().to_string()))
        };
        let arch = env::consts::ARCH;
        let why = format!(
            "the workers cannot start programs of this machine ({arch}): Exec format error"
        );
        assert_eq!(ended(NO_LIST), Err((true, why)));
        assert_eq!(ended(0), Ok(()));
        assert!(matches!(ended(NO_LIST), Err((false, _))));
    }
}
