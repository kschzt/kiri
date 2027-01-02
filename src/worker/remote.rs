//! Runs a command on a REAPI worker, at the service that is also the shared store.
//!
//! The worker gets the files of this machine, at the paths they have here, so the result is
//! what this machine would make. What a command reads is known only when it has run. So
//! `watch` runs it there and tells what it asked for. A file that is here and was not there
//! is sent, and the command runs again. Whatever else the worker did not have, or may have
//! had differently, means that the result does not count and the command runs here.
mod compile;
mod past;
mod script;
mod settings;
#[cfg(target_os = "linux")]
pub mod watch;

use super::{
    asked,
    digest::{each, Digests},
    executor::{Request, Run},
    files::{modified, writable},
    kinds::compile::place_debug_files,
    kinds::compile::{package_variable, read_by_rustc},
    linker::VARIABLES,
    pieces,
    pipeline::Action,
    sent::{is_special, shared, Sent},
    services::Services,
    state,
    store::Store,
};
use crate::{
    execution::{
        client::{Client, Done},
        pool::Pool,
        tree::{Inputs, Moves},
    },
    remote::{check, Remote, Unreachable},
    Blob,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
pub use compile::Compile;
use past::Past;
pub use past::{is_on, ran_here};
pub use script::Script;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{CString, OsStr, OsString},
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
/// The argument that starts it to give files the modes and times that they have on the client.
const OWN: &str = "--own";
/// The argument that starts it to let nobody change the others.
const HOLD: &str = "--hold";
/// Those that start it to put rustc's state into its folder before a compile, and to put new state
/// into the output after one.
const FILL: &str = "--fill";
const PACK: &str = "--pack";
pub fn is_on_worker() -> bool {
    let mine = [WATCH, SPLIT, OWN, HOLD, FILL, PACK];
    env::args_os()
        .nth(1)
        .is_some_and(|a| mine.iter().any(|m| a == *m))
}
/// What this program was started for on a worker.
pub fn on_worker() -> io::Result<i32> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    #[cfg(target_os = "linux")]
    if args[0] == WATCH {
        return watch::run(&args[1..]);
    }
    #[cfg(target_os = "linux")]
    if args[0] == HOLD {
        return hold(&fs::read(&args[1])?).map(|()| 0);
    }
    if args[0] == OWN {
        return own(&fs::read(&args[1])?)
            .map(|()| 0)
            .map_err(io::Error::other);
    }
    let to = Path::new("/").join(OUT);
    let done = match args[0].to_str() {
        Some(FILL) => fill(&args[1..]),
        Some(PACK) => pack(&args[1..], &to),
        _ => args[1..]
            .iter()
            .try_for_each(|f| pieces::split(Path::new(f), &to)),
    };
    done.map_err(io::Error::other)?;
    Ok(0)
}
/// `args` are rustc's folder, those of the state in it, the digests of its pieces, and what
/// `place_debug_files` needs, if it is needed.
fn fill(args: &[OsString]) -> Result<()> {
    let [root, names @ ..] = args else {
        bail!("no folder")
    };
    let names: Vec<_> = names.iter().filter_map(|a| a.to_str()).collect();
    let [folder, session, pieces, ref debug @ ..] = names[..] else {
        bail!("no state")
    };
    let pieces: Vec<Blob> = serde_json::from_str(pieces)?;
    let at = |n| Path::new(STATE).join(state::piece(n));
    let pieces = pieces.into_iter().enumerate().map(|(n, b)| (at(n), b));
    let complete = |session: &Path| match debug {
        [out, stem] => place_debug_files(session, Path::new(out), stem),
        _ => Ok(()),
    };
    state::fill(Path::new(root), folder, session, pieces, complete)
}
/// `args` are rustc's folder and `Plan::limits`.
fn pack(args: &[OsString], to: &Path) -> Result<()> {
    let [root, limits @ ..] = args else {
        bail!("no folder")
    };
    let limits = limits.iter().filter_map(|a| a.to_str()?.parse().ok());
    let limits: Vec<u64> = limits.collect();
    let limits = limits.try_into().ok().context("no limits")?;
    let told = Told::new(&fs::read(to.join(SEEN))?)?;
    ensure!(told.code == 0, "it failed");
    state::pack(Path::new(root), to, told.took.as_millis() as u64, limits)
}
/// `list` has a mode, a time and a path for each, folders after what is in them. A service gives
/// all files the same mode, and may share them with other actions. So each of these becomes one
/// of its own.
fn own(list: &[u8]) -> Result<()> {
    let all = list.split(|b| *b == 0).filter(|l| !l.is_empty());
    let all: Vec<_> = all.map(Own::new).collect::<Result<_>>()?;
    // A folder gets its time when nothing in it changes any more.
    let (folders, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|o| o.kind.is_dir());
    each(0..others.len(), |n| others[n].make())?;
    folders.iter().try_for_each(Own::make)
}
struct Own<'a> {
    path: &'a Path,
    kind: fs::FileType,
    mode: u32,
    time: libc::timespec,
}
impl<'a> Own<'a> {
    fn new(line: &'a [u8]) -> Result<Self> {
        let parts = Vec::from_iter(line.splitn(4, |b| *b == b' '));
        let [mode, s, ns, path] = parts[..] else {
            bail!("the list of files is not whole");
        };
        let path = Path::new(OsStr::from_bytes(path));
        Ok(Self {
            path,
            kind: fs::symlink_metadata(path)?.file_type(),
            mode: u32::from_str_radix(std::str::from_utf8(mode)?, 8)?,
            time: libc::timespec {
                tv_sec: std::str::from_utf8(s)?.parse()?,
                tv_nsec: std::str::from_utf8(ns)?.parse()?,
            },
        })
    }
    fn make(&self) -> Result<()> {
        if self.kind.is_file() {
            let mut from = fs::File::open(self.path)?;
            // Not renamed over the old one: ext4 then writes the new one to the disk at once.
            fs::remove_file(self.path)?;
            // Not `fs::copy`, which takes the mode along.
            io::copy(&mut from, &mut fs::File::create_new(self.path)?)?;
        }
        if !self.kind.is_symlink() {
            fs::set_permissions(self.path, fs::Permissions::from_mode(self.mode))?;
        }
        let name = CString::new(self.path.as_os_str().as_bytes())?;
        let (at, link) = (libc::AT_FDCWD, libc::AT_SYMLINK_NOFOLLOW);
        // Safety: the name ends with a zero, and there are two times.
        if unsafe { libc::utimensat(at, name.as_ptr(), [self.time; 2].as_ptr(), link) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}
/// A service may share a file with other actions, and the user that has it here can change its mode
/// and then the file, for all of them. So each of these, and of those for Kiri itself, becomes one
/// that nobody can change. Not their folders: what a compile makes there is moved, which is quick
/// only without mounts.
#[cfg(target_os = "linux")]
fn hold(list: &[u8]) -> io::Result<()> {
    use std::os::unix::ffi::OsStringExt;
    let mut all: Vec<_> = list.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
    let mut folders = vec![PathBuf::from("/.kiri")];
    while let Some(dir) = folders.pop() {
        for entry in fs::read_dir(dir)? {
            let (entry, out) = (entry?, Path::new("/").join(OUT));
            match entry.file_type()? {
                t if t.is_dir() && entry.path() != out => folders.push(entry.path()),
                t if t.is_file() => all.push(entry.path().into_os_string().into_vec()),
                _ => {}
            }
        }
    }
    for path in all.into_iter().filter(|p| !p.is_empty()) {
        let path = CString::new(path)?;
        let mount = |flags| {
            let (at, none) = (path.as_ptr(), std::ptr::null());
            // Safety: the path ends with a zero, and nothing else is read with these flags.
            match unsafe { libc::mount(at, at, none, flags, none.cast()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        };
        mount(libc::MS_BIND)?;
        // Safety: it is only numbers, and written by the call.
        let mut at: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut at) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // What the worker's own mount forbids has to stay forbidden. These have the same numbers.
        let kept = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOATIME;
        let kept = (kept | libc::MS_NODIRATIME) & at.f_flag;
        let times = match at.f_flag & libc::ST_RELATIME {
            0 => 0,
            _ => libc::MS_RELATIME,
        };
        mount(libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | kept | times)?;
    }
    Ok(())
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
/// Also: all that it tried to change, with `writable` there; each program with a path about the
/// machine that it looked for, or with a folder that it listed and the names in it;
const TRIED: &str = "tried";
const ASKS: &str = "asks";
const LISTED: &str = "listed";
/// what the programs asked for that it started, those of them that nobody hears, and those that
/// loaded a library which can take all variables; whether it read all variables at once; and whether
/// it was ended, as it had looked for something that is only on the user's machine.
const HEARD: &str = "heard";
const MADE: &str = "made";
const TAKES: &str = "takes";
const UNHEARD: &str = "unheard";
const ALL: &str = "all";
const ENDED: &str = "ended";
/// The list for `own`.
const FILES: &str = "/.kiri/files";
/// The list for `hold`.
const HELD: &str = "/.kiri/held";
/// The names in folders in their order here, for `watch`.
const ORDER: &str = "/.kiri/order";
/// The names that are here in folders that the command has looked into, likewise.
const THERE: &str = "/.kiri/there";
/// The pieces of the state for `fill`.
const STATE: &str = "/.kiri/state";
/// What `uname` says here, for `watch`.
const MACHINE: &str = "/.kiri/machine";
/// The numbers of the user's groups, for `watch`.
const GROUPS: &str = "/.kiri/groups";
/// What `statfs` says of OUT_DIR, for `watch`.
const DISK: &str = "/.kiri/disk";
/// Names the library that every program on the worker loads, if that is wanted.
#[cfg(target_os = "linux")]
const PRELOAD: &str = "/.kiri/preload";
/// The option in CARGO_MAKEFLAGS with the numbers of the open pipe.
const JOBSERVER: &str = "--jobserver-auth=";
/// The names of a folder in one word, which is not empty.
fn listing(names: impl IntoIterator<Item = OsString>) -> OsString {
    let mut all = OsString::from("/");
    for n in names {
        all.push(n);
        all.push("/");
    }
    all
}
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

/// What a run on another machine needs.
pub enum Job<'a> {
    Compile(Compile<'a>),
    Script(Script<'a>),
}
impl Job<'_> {
    async fn run(&self, client: &Client, services: &Services, past: Past) -> Result<(Run, Value)> {
        match self {
            Self::Compile(c) => c.run(client, services, past).await,
            Self::Script(s) => s.run(client, services, past).await,
        }
    }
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
            done = job.run(&client, services, Past::of(services, action)) => done,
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
        cargo: None,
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
        archive: "",
        expanded: Path::new("/"),
        split: vec![],
        after: "",
        hears: true,
        any: false,
        foreign: false,
        ends: false,
        state: None,
        dwo: None,
    };
    let (inputs, moves) = inputs(&sent, &digests)?;
    let vars = request.env.iter();
    let vars = vars.filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())));
    let vars = vars.filter(|(k, _)| ordinary(k)).collect();
    let script = script(&sent, &moves, &vars, &request.cwd, &order)?;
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
fn inputs(sent: &Sent, digests: &Digests) -> Result<(Inputs, Moves)> {
    let mut inputs = Inputs::default();
    for dir in &sent.folders {
        inputs.dir(dir)?;
    }
    for p in &sent.names {
        inputs.empty(p)?;
    }
    for (at, to) in sent.links.iter().filter(|(_, to)| to.is_relative()) {
        inputs.link(at, to)?;
    }
    for (p, blob) in each(&sent.files, |p| digests.of(p))? {
        let mode = fs::metadata(p)?.permissions().mode();
        inputs.put(p, blob.clone(), mode & 0o111 != 0)?;
        inputs.local.insert(blob, p.into());
    }
    let (mut inputs, moves) = inputs.gathered(".kiri");
    let kiri = env::current_exe()?;
    let digest = digests.of(&kiri)?;
    inputs.put(Path::new(KIRI), digest.clone(), true)?;
    inputs.local.insert(digest, kiri);
    Ok((inputs, moves))
}
/// Everything is in files of the output, as not every service keeps the output of a
/// command that fails.
fn script(
    sent: &Sent,
    moves: &Moves,
    vars: &BTreeMap<String, String>,
    cwd: &Path,
    order: &Order,
) -> Result<String> {
    let path = |p: &Path| p.to_str().map(quote).context("non-UTF-8 path");
    // Before anything else is made: what is there already would take a folder into itself.
    let above = moves
        .folders
        .iter()
        .map(|p| quote(&format!(".{}", &p[..p.rfind('/').unwrap_or(0)])));
    let above: BTreeSet<_> = above.collect();
    let moved = moves.folders.iter().enumerate();
    let moved = moved.map(|(n, p)| format!(" &&\n    mv .kiri/{n} {}", quote(&format!(".{p}"))));
    let above = above.into_iter().collect::<Vec<_>>().join(" ");
    let moved: String = moved.collect();
    let mut enter = format!("place() {{\n    mkdir -p {above}{moved}\n}}\n{ENTER}");
    for [at, to] in &moves.links {
        enter += &format!("link {} {}\n", quote(to), quote(at));
    }
    for (at, to) in sent.links.iter().filter(|(_, to)| to.is_absolute()) {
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
    if order.any {
        let own = inside("", &format!("{OWN} {FILES}"));
        enter += &format!("{own} || exit 1\n");
        if order.hears {
            enter += "link /.kiri/preload /etc/ld.so.preload\n";
        }
    }
    // What it makes comes home with its modes in an archive, as OUT_DIR and rustc's state do.
    enter += &format!("umask {:o}\n", umask()?);
    // What a compile makes is moved from its folder, which is quick only without mounts. So only
    // others are closed, for what a macro starts.
    if order.any {
        let tops = tops(sent, order.out);
        let (what, folders) = match order.archive.is_empty() {
            true => ("close", closed(sent, &tops)),
            false => ("shut /.kiri", tops),
        };
        let folders = folders.iter().map(|p| path(p));
        let folders = folders.collect::<Result<Vec<_>>>()?;
        if !folders.iter().any(|p| p == "'/'") {
            enter += &format!("{what} {}\n", folders.join(" "));
        }
    }
    if order.foreign {
        // After the folders, which would hide it.
        enter += &format!("\"$unshare\" --root=\"$ROOT\" {KIRI} {HOLD} {HELD} || exit 1\n");
    }
    let trap = match order.hears {
        true => format!("{}=1", asked::WANTED),
        false => String::new(),
    };
    let archive = quote(order.archive);
    let expanded = path(order.expanded)?;
    let words = order.words.join(" ");
    let run = inside(
        &format!("{trap} {vars}"),
        &format!("{WATCH} /{OUT} {archive} {expanded} {words}"),
    );
    let mut around = [String::new(), String::new()];
    if let Some((root, plan)) = &order.state {
        let root = path(root)?;
        if let Some(names) = plan.place() {
            let names = names.map(quote).join(" ");
            let pieces = quote(&serde_json::to_string(plan.pieces())?);
            let mut fill = format!("{FILL} {root} {names} {pieces}");
            if let Some(stem) = order.dwo {
                fill += &format!(" {} {}", path(order.out)?, quote(stem));
            }
            around[0] = inside("", &fill) + " 2>/dev/null\n";
        }
        if let Some([least, ms]) = plan.limits() {
            around[1] = inside("", &format!("{PACK} {root} {least} {ms}")) + " 2>/dev/null\n";
        }
    }
    let [fill, pack] = around;
    // What it cannot split is moved whole.
    let split = match order.split.is_empty() {
        true => String::new(),
        false => inside("", &format!("{SPLIT} {}", order.split.join(" "))) + " 2>/dev/null\n",
    };
    Ok(format!(
        "{enter}\
         O=$K/out; made=$ROOT{out}\n\
         {fill}{run}\n\
         [ -e \"$O/{SEEN}\" ] || exit {NO_LIST}\n\
         {pack}{split}{after}\nexit 0\n",
        out = path(order.out)?,
        after = order.after,
    ))
}

/// The topmost folders on the way to these files that this user may write to.
fn tops(sent: &Sent, out: &Path) -> BTreeSet<PathBuf> {
    let paths = sent
        .files
        .iter()
        .chain(&sent.names)
        .chain(sent.links.keys());
    let folders: BTreeSet<_> = paths.filter_map(|p| p.parent()).collect();
    let folders = folders
        .into_iter()
        .chain(sent.folders.iter().map(PathBuf::as_path));
    let mut known = BTreeMap::new();
    let mut may = |p: &Path| *known.entry(p.to_owned()).or_insert_with(|| writable(p).0);
    let folders = folders.chain([out, Path::new("/tmp")]);
    let first = folders.filter_map(|dir| {
        let mut above: Vec<_> = dir.ancestors().collect();
        above.reverse();
        above.into_iter().find(|p| may(p)).map(Path::to_owned)
    });
    first.collect()
}
/// The topmost folders in which this user may write to nothing that was sent.
fn closed(sent: &Sent, tops: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let all = sent.all().into_iter();
    let all = all.filter(|p| !tops.iter().any(|t| p.starts_with(t)));
    let first = all.filter_map(|p| {
        let mut above: Vec<_> = p.ancestors().collect();
        above.reverse();
        let has_none = |d: &&Path| !tops.iter().any(|t| t.starts_with(d));
        above.into_iter().skip(1).find(has_none).map(Path::to_owned)
    });
    let first: BTreeSet<_> = first.filter(|d| !sent.links.contains_key(d)).collect();
    first.into_iter().filter(|d| d.is_dir()).collect()
}
/// The mode bits that new files do not get. A program can only ask for them by changing them.
fn umask() -> Result<u32> {
    let status = fs::read_to_string("/proc/self/status")?;
    let mask = status.lines().find_map(|l| l.strip_prefix("Umask:"));
    Ok(u32::from_str_radix(mask.context("no umask")?.trim(), 8)?)
}

/// Each run finds what the one before could not get to. One that lacks something mostly ends
/// early, and a script or a macro can start tools one after the other of which none is known.
/// What was found is there when the next build needs it.
const ROUNDS: u32 = 10;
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
    /// The crates that rustc reads.
    libraries: BTreeSet<PathBuf>,
    /// What the tools are, without the package.
    kind: Blob,
    /// Commands with the same tools, and scripts of the same package, tell each other what those
    /// look for.
    tools: Blob,
    past: Past,
    /// Whether the last error is about what the command did there.
    judged: bool,
    sent: Sent,
    /// Sources of dependencies that were left out.
    left: BTreeSet<PathBuf>,
    vars: BTreeMap<String, String>,
    /// Those that it gets once it asks for them.
    later: BTreeMap<String, String>,
    /// The program that Cargo started.
    first: PathBuf,
    /// Programs that only hand on the variables which they do not ask for.
    compilers: BTreeSet<PathBuf>,
    /// What only this command knows of: its package, and the like.
    own: Vec<PathBuf>,
    /// The beginnings of real paths that it writes and that are brought here. What is there now
    /// says nothing.
    writes: Vec<PathBuf>,
    /// It lists these for what it was sent. What else is there does not belong to it.
    listed: Vec<PathBuf>,
    /// The worker lists these in the order that they have here.
    ordered: BTreeSet<PathBuf>,
    /// Files of this machine that the worker has at another path.
    extra: BTreeMap<PathBuf, PathBuf>,
    began: Instant,
    facts: Value,
    lacked: Vec<Vec<String>>,
    /// Folders of the system that it has looked into.
    into: BTreeSet<PathBuf>,
    tmp: TempDir,
}
/// How to start the command, and shell commands after it.
struct Order<'a> {
    words: Vec<String>,
    /// Where it writes.
    out: &'a Path,
    /// The name in the output for all that is in OUT_DIR, if it is wanted.
    archive: &'a str,
    /// The file that rustc opens after it has run all macros.
    expanded: &'a Path,
    /// What it may put into the output in pieces.
    split: Vec<String>,
    after: &'a str,
    /// Whether a variable stays here, so that somebody has to hear what it asks for.
    hears: bool,
    /// Whether it can start anything. Then files have their own modes and times, and it finds the
    /// system closed, as far as this user may not write to it here.
    any: bool,
    /// Whether it starts a program that is no part of the system or the toolchain, as it does if it
    /// can start anything. That may write to what it was only meant to read.
    foreign: bool,
    /// Whether to end a run once it has looked for what is only here.
    ends: bool,
    /// The folder for rustc's state, and what to do with it.
    state: Option<(&'a Path, state::Plan)>,
    /// `Unit::dwo`.
    dwo: Option<&'a str>,
}
impl Order<'_> {
    /// Let it begin without state. False: it did.
    fn afresh(&mut self) -> bool {
        self.state.as_mut().is_some_and(|(_, plan)| plan.afresh())
    }
}
/// What `watch` told about a run.
#[derive(Default)]
struct Told {
    /// Of the command. A signal is more than 128.
    code: i32,
    took: Duration,
    looked: Vec<OsString>,
    gone: BTreeSet<OsString>,
    changed: Vec<OsString>,
    tried: Vec<[OsString; 2]>,
    strange: Vec<OsString>,
    made: BTreeSet<OsString>,
    asks: Vec<[OsString; 2]>,
    listed: Vec<[OsString; 3]>,
    /// Programs in the order of their start, with who started each.
    started: Vec<[PathBuf; 2]>,
    /// Variables, as often as it asked for each. None: nobody could hear it.
    asked: Option<Vec<String>>,
    heard: Vec<String>,
    unheard: Vec<OsString>,
    takes: BTreeSet<OsString>,
    all: bool,
    /// Then nothing that it did counts, whatever its code is.
    ended: bool,
}
impl Told {
    fn new(seen: &[u8]) -> Result<Self> {
        /// Names that belong together.
        fn groups<T: From<OsString>, const N: usize>(all: Vec<OsString>) -> Vec<[T; N]> {
            let (groups, _) = all.as_chunks::<N>();
            groups.iter().map(|g| g.clone().map(T::from)).collect()
        }
        let mut parts = parts(seen);
        let mut part = |name| parts.remove(name).context("the list is not whole");
        let text = |n: OsString| n.to_string_lossy().into_owned();
        let texts = |all: Vec<_>| all.into_iter().map(text).collect();
        let number = |part: Vec<OsString>| -> Result<u64> {
            let number = part.first().context("the list is not whole")?;
            Ok(number.to_string_lossy().parse()?)
        };
        Ok(Self {
            code: number(part(CODE)?)? as i32,
            took: Duration::from_micros(number(part(TOOK)?)?),
            looked: part(LOOKED)?,
            gone: part(GONE)?.into_iter().collect(),
            changed: part(CHANGED)?,
            tried: groups(part(TRIED)?),
            strange: part(STRANGE)?,
            made: part(MADE)?.into_iter().collect(),
            asks: groups(part(ASKS)?),
            listed: groups(part(LISTED)?),
            started: groups(part(STARTED)?),
            asked: part(ASKED).ok().map(texts),
            heard: part(HEARD).map(texts).unwrap_or_default(),
            unheard: part(UNHEARD).unwrap_or_default(),
            takes: part(TAKES)?.into_iter().collect(),
            all: part(ALL).is_ok(),
            ended: part(ENDED).is_ok(),
        })
    }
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
            kind: key.clone(),
            tools: key,
            past: Past::default(),
            judged: false,
            sent: Sent::default(),
            libraries: BTreeSet::new(),
            left: BTreeSet::new(),
            vars: BTreeMap::new(),
            later: BTreeMap::new(),
            first: PathBuf::new(),
            compilers: BTreeSet::new(),
            own: vec![],
            writes: vec![],
            listed: vec![],
            ordered: BTreeSet::new(),
            extra: BTreeMap::new(),
            began: Instant::now(),
            facts: json!({}),
            lacked: vec![],
            into: BTreeSet::new(),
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
    /// The folders of this command, and the files that it names itself: with a umask of 077 only
    /// this user can read what was built here. Before anything is sent.
    fn belongs(&mut self, folders: Vec<PathBuf>, files: impl IntoIterator<Item = PathBuf>) {
        // Sources that Cargo has fetched go to the service whenever they are compiled.
        let fetched = settings::fetched(self.request);
        let own = folders.iter().cloned().chain(fetched);
        let own = own.chain([self.sys.to_owned()]).chain(files);
        self.sent = Sent::new(own, settings::private(self.request));
        self.own = folders;
    }
    /// Whether other commands may send it too, also those of other projects: a part of the
    /// system that this user can read. A project can be in `/opt` too.
    fn is_shared(&self, p: &Path) -> bool {
        let in_package = |p: &Path| p.ancestors().any(|d| d.join("Cargo.toml").exists());
        let other = p.starts_with(self.sys) || !in_package(p);
        self.is_system(p) && fs::File::open(p).is_ok() && other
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
    /// Run it until the worker had all files that it looked for, and keep what is known then. An
    /// error if it failed.
    async fn run(&mut self, order: &mut Order<'_>) -> Result<(Done, Told)> {
        let done = self.rounds(order).await;
        match &done {
            Ok(_) => self.past.worked(),
            Err(e) if self.judged => {
                let stay = self.stay();
                self.past
                    .failed(format!("{e:#}"), self.began.elapsed(), stay);
            }
            Err(_) => {}
        }
        self.past.keep(self.services);
        done
    }
    /// The next run has these, and what probably goes with them, which is returned.
    fn bring(&mut self, new: &BTreeSet<OsString>) -> BTreeSet<OsString> {
        for p in new.iter().map(Path::new).filter(|p| p.is_absolute()) {
            // Best effort, to save a run.
            let _ = self.sent.look(p);
            let _ = self.sent.open(p);
        }
        let more = self.around(new);
        for p in &more {
            let _ = self.sent.look(p);
        }
        more
    }
    async fn rounds(&mut self, order: &mut Order<'_>) -> Result<(Done, Told)> {
        let digests = &self.services.digests;
        let (mut since, mut rounds, mut ended) = (self.began, 0, 0);
        self.bring(&self.past.needs.clone());
        loop {
            self.judged = false;
            // Also what others have found meanwhile.
            let needed = needed(self.services, &self.tools);
            for p in needed.into_iter().flatten() {
                // Others needed it. What this one asks for is checked afterwards.
                let _ = self.sent.look(&p);
            }
            self.sent.look(&self.request.cwd)?;
            self.sent.look(order.out)?;
            let (mut inputs, moves) = inputs(&self.sent, digests)?;
            if order.any {
                self.ordered = self.sent.listed.clone();
                self.tell(ORDER, script::order(&self.ordered))?;
                self.tell(FILES, self.modes()?)?;
            }
            if order.ends {
                // Of another folder the worker has nothing, and cannot tell what is missing there.
                let all = self.sent.all();
                let into = self.into.iter().filter(|d| all.contains(d.as_path()));
                let list = script::order(&into.cloned().collect());
                self.tell(THERE, list)?;
            } else {
                self.extra.remove(Path::new(THERE));
            }
            if order.foreign {
                self.tell(HELD, self.held(order.any))?;
            }
            for (at, from) in &self.extra {
                let digest = digests.of(from)?;
                inputs.put(at, digest.clone(), false)?;
                inputs.local.insert(digest, from.clone());
            }
            for (n, piece) in order.state.iter().flat_map(|(_, p)| p.pieces()).enumerate() {
                let at = Path::new(STATE).join(state::piece(n));
                inputs.put(&at, piece.clone(), false)?;
            }
            let size: u64 = inputs.local.keys().map(|b| b.size).sum();
            self.facts = json!({"inputs":self.sent.files.len(),"input_bytes":size,
                "rounds":rounds + 1,"ended":ended,"lacked":self.lacked});
            order.hears = !self.unsent().is_empty();
            let script = script(&self.sent, &moves, &self.vars, &self.request.cwd, order)?;
            self.client.add("find", since.elapsed());
            let done = self.client.run(&script, inputs, OUT, self.tmp.path());
            let done = done.await?;
            self.facts["output_bytes"] = json!(done.size());
            started(&self.client.pool, &done)?;
            since = Instant::now();
            let told = Told::new(&self.read(&done, [SEEN]).await?[SEEN])?;
            self.client.add("fetch", since.elapsed());
            since = Instant::now();
            self.client.add("command", told.took);
            ended += u32::from(told.ended);
            // After errors in the source rustc ends with 1. What came from the store can make it crash.
            if told.code > 1 && order.afresh() {
                continue;
            }
            self.judged = true;
            let mut new = self.lacks(&told.looked)?;
            let any = order.any;
            if any {
                new.extend(self.lists_alike(&told, new.is_empty() && !told.ended)?);
                self.looked_into(&told.looked);
            }
            let finished = told.strange.is_empty() && new.is_empty() && !told.ended;
            new.extend(self.wants(&told, any, finished)?);
            if told.ended && new.is_empty() {
                // What it looked for has gone since. This time it goes on to its end.
                order.ends = false;
                rounds += 1;
                self.judged = false;
                continue;
            }
            // It fails with a source that its message quotes too. Any other file of a dependency
            // it can only include itself.
            let quoted = |p: &Path| self.left.contains(p) && p.extension() == Some("rs".as_ref());
            let vain = told.code != 0 && new.iter().all(|p| quoted(Path::new(p)));
            if !new.is_empty() && !vain {
                // The loader stops at the first library that it misses, and each would cost a run.
                let libraries = self.loaded_by(&new);
                // rustc quotes one source, and does not walk the workspace.
                let walked = new.iter().filter(|p| !self.left.contains(Path::new(p)));
                let walked: Vec<_> = walked.flat_map(|p| script::in_other_members(p)).collect();
                let new: BTreeSet<_> = new.into_iter().chain(libraries).chain(walked).collect();
                self.past.needs.extend(new.iter().cloned());
                let more = self.bring(&new);
                // With all commands of a compiler the whole folder of some macro's tool would go.
                let compile = self.only_hands_on(&self.first);
                let learned = if compile { new } else { more };
                let learned = learned.into_iter();
                let learned = learned.filter(|p| self.is_shared(Path::new(p)));
                self.learn(&self.tools, learned);
                rounds += 1;
                // The next build goes on from here.
                self.judged = false;
                let quicker = self.past.is_quicker(self.began.elapsed());
                let lacked = &self.lacked;
                ensure!(
                    rounds < ROUNDS && !quicker,
                    "it lacked files in {rounds} runs: {lacked:?}"
                );
                continue;
            }
            if let Some(what) = told.strange.first() {
                bail!("{}", what.display());
            }
            // It may be the lack of something, which a program can report in any words.
            let error = String::from_utf8_lossy(&done.stderr);
            ensure!(told.code == 0, "it failed there: {}", error.trim());
            if !self.others(&told).is_empty() {
                script::loads_nothing_more(self.request)?;
            }
            for p in &told.looked {
                let at = self.sent.real(Path::new(p));
                let same = || told.gone.contains(p) && fs::symlink_metadata(&at).is_err();
                let listed = p.as_bytes().ends_with(b"/");
                let given = script::SHOWN.iter().any(|p| at == Path::new(p));
                let given = given && self.extra.contains_key(&shown(&at));
                if is_special(&at) && differs(&at, listed) && !given && !same() {
                    bail!("it asks about the machine: {}", at.display());
                }
            }
            if any {
                self.asks_alike(&told)?;
            }
            // It found the modes of this machine only if it can start anything. What it only asked
            // for is no change, which would be noticed below.
            for [p, may] in &told.tried {
                let here = writable(Path::new(p));
                let asked = *may == *format!("{:?}", here.0);
                let same = asked || *may == *format!("{here:?}");
                ensure!(
                    same || self.is_written(p) || !any && may.as_bytes().starts_with(b"("),
                    "it tries to change {}, and not the same users may do that there",
                    p.display()
                );
            }
            // What a linker makes in it is gone again.
            let temporary = self.request.var("TMPDIR").unwrap_or("/tmp".as_ref());
            let temporary = self.sent.real(Path::new(temporary));
            // Then it was refused there too.
            let refused = |p: &OsString| any && writable(Path::new(p)) == (false, false);
            let changed = told
                .changed
                .iter()
                .filter(|p| **p != *temporary && !refused(p));
            for p in changed {
                let at = self.sent.real(Path::new(p));
                let fine = match is_special(&at) {
                    true => !differs(&at, false),
                    false => self.is_written(p),
                };
                ensure!(fine, "it writes to {}, which would stay there", p.display());
            }
            return Ok((done, told));
        }
    }
    /// What the worker lacked and is here. The next run has it.
    fn lacks(&mut self, looked: &[OsString]) -> Result<Vec<OsString>> {
        // The kernel names a listed directory by where it really is.
        let own: BTreeSet<_> = self.listed.iter().map(|d| self.sent.real(d)).collect();
        let listed = |p: &OsString| p.as_bytes().ends_with(b"/") && own.contains(Path::new(p));
        let looked = looked.iter().filter(|p| !listed(p));
        let looked: Vec<_> = looked.cloned().collect();
        let mut new = vec![];
        for p in looked {
            // Each of these adds the links on the way.
            let before = self.sent.count;
            let written = self.is_written(&p);
            if written && self.sent.count == before {
                continue;
            }
            ensure!(
                !is_closed(Path::new(&p)),
                "this user may not look there: {}",
                Path::new(&p).display()
            );
            if !written {
                self.sent.look(&p)?;
            }
            let whole = written || self.sent.whole(Path::new(&p));
            if self.sent.count > before || !whole {
                let at = Path::new(&p);
                ensure!(
                    self.sent.whole(at),
                    "it may hold a credential: {}",
                    at.display()
                );
                new.push(p);
            }
        }
        if new.is_empty() {
            return Ok(new);
        }
        let few = new.iter().take(5).map(|p| p.to_string_lossy().into_owned());
        self.lacked.push(few.collect());
        let left = new.iter().filter(|p| self.left.contains(Path::new(p)));
        self.learn(&messages()?, left.cloned());
        Ok(new)
    }
    /// Only what packages install: names in other folders can say something about the user.
    fn looked_into(&mut self, looked: &[OsString]) {
        let folders = looked
            .iter()
            .map(Path::new)
            .filter_map(|p| match p.is_dir() {
                true => Some(p),
                false => p.parent(),
            });
        let folders = folders.filter_map(|d| d.canonicalize().ok());
        let installed = |d: &PathBuf| ["/usr", "/lib"].iter().any(|i| d.starts_with(i));
        let folders = folders.filter(|d| installed(d) && self.is_system(d));
        let folders: Vec<_> = folders.collect();
        self.into.extend(folders);
    }
    /// What these load. Each alone, as `ldd` fails for one that is not for this machine.
    fn loaded_by(&self, files: &[OsString]) -> BTreeSet<OsString> {
        let files = files.iter().map(PathBuf::from).filter(|p| is_elf(p));
        let loaded = files.filter_map(|p| shared(&self.services.digests, self.request, [&p]).ok());
        loaded.flatten().map(Into::into).collect()
    }
    /// Whether this path leads to one that it writes to, or that is only the worker's.
    fn is_written(&mut self, p: &OsStr) -> bool {
        let mut at = self.sent.real(Path::new(p));
        if p.as_bytes().ends_with(b"/") {
            at.push("");
        }
        let at = at.as_os_str().as_bytes();
        let begins = |w: &PathBuf| at.starts_with(w.as_os_str().as_bytes());
        is_special(Path::new(OsStr::from_bytes(at))) || self.writes.iter().any(begins)
    }
    /// The worker has this file with this text.
    fn tell(&mut self, at: &str, text: Vec<u8>) -> Result<()> {
        let from = self.tmp.path().join(at.replace('/', "."));
        fs::write(&from, text)?;
        self.extra.insert(at.into(), from);
        Ok(())
    }
    /// For `own`: how all is here that was sent, but for what stays the service's. Files of which
    /// only the name was sent can be too many for `hold`, wherever they are.
    fn modes(&self) -> Result<Vec<u8>> {
        let mut list = vec![];
        let empty = |p: &Path| self.sent.names.contains(p);
        let all = self.sent.all().into_iter();
        let all = all.filter(|p| empty(p) || !self.stays(p));
        // Each before the folder that it is in.
        for p in all.rev() {
            // Whoever asks for one of these runs again with all of it.
            let (mode, (s, ns)) = match empty(p) {
                true => (0o644, (0, 0)),
                false => {
                    let m = fs::symlink_metadata(p)?;
                    (m.permissions().mode() & 0o7777, modified(&m))
                }
            };
            list.extend(format!("{mode:o} {s} {ns} ").bytes());
            list.extend(p.as_os_str().as_bytes());
            list.push(0);
        }
        Ok(list)
    }
    /// For `hold`: the rest. That is all if the command cannot start `any` program, because then
    /// `own` does nothing.
    fn held(&self, any: bool) -> Vec<u8> {
        let all = match any {
            true => self.sent.files.iter().filter(|p| self.stays(p)).collect(),
            false => Vec::from_iter(self.sent.files.iter().chain(&self.sent.names)),
        };
        let all = all.into_iter();
        let all = all.map(|p| p.as_os_str().as_bytes());
        all.collect::<Vec<_>>().join(&0)
    }
    /// Whether a command that can start anything gets it as the service has it, with a mode and a
    /// time of the worker: parts of the system, and libraries for rustc, which asks for neither.
    /// Each would be copied there.
    fn stays(&self, p: &Path) -> bool {
        self.is_system(p) || self.libraries.contains(p)
    }
    /// Whether it belongs to what is installed here for all, and not only this command knows of it.
    fn is_system(&self, p: &Path) -> bool {
        self.is_installed(p) && !self.own.iter().any(|d| p.starts_with(d))
    }
    /// Whether it is a part of the system or of the toolchain.
    fn is_installed(&self, p: &Path) -> bool {
        let system = ["/usr", "/lib", "/lib64", "/opt", "/etc"].map(Path::new);
        system
            .into_iter()
            .chain([self.sys])
            .any(|d| p.starts_with(d))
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
            left: None,
            pieces: BTreeMap::new(),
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
/// Whether this user cannot list or enter a folder here, or not get as far as this path. There
/// all folders are the user's.
fn is_closed(p: &Path) -> bool {
    let denied = |e: io::Error| e.kind() == io::ErrorKind::PermissionDenied;
    match fs::metadata(p) {
        Ok(m) if m.is_dir() => {
            fs::read_dir(p).is_err_and(denied) || fs::metadata(p.join(".")).is_err_and(denied)
        }
        Ok(_) => false,
        Err(e) => denied(e),
    }
}
/// Where the worker has the file at this path as it is here.
fn shown(p: &Path) -> PathBuf {
    PathBuf::from(format!("/.kiri{}", p.display()))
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
        // The same for every Linux.
        "/proc/sys/kernel/ngroups_max",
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
    let folders = ["/dev/fd", "/proc/self/fd"].map(|d| Some(Path::new(d)));
    let open = folders.contains(&p.parent()) && p.file_name().is_some_and(number);
    let known = !listed && (open || whole.iter().any(|d| p == Path::new(d)));
    !known && !below.iter().any(|d| p.starts_with(d))
}
/// What is there of all that `command` looks for here.
fn tried(
    request: &Request,
    source: &str,
    text: &str,
    command: &[&OsStr],
) -> Result<BTreeSet<OsString>> {
    let looked = looked_for(request, source, text, command)?;
    Ok(looked
        .into_iter()
        .filter(|p| Path::new(p).exists())
        .collect())
}
/// What `command` looks for here, run beside a file `source` that holds `text`.
fn looked_for(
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
        .args(["", ""])
        .args(command)
        .current_dir(dir.path())
        .output()?;
    // Where a process may not be watched, the runs find these one by one.
    let looked = parts(&fs::read(at(SEEN)).unwrap_or_default()).remove(LOOKED);
    let here = |p: &OsString| {
        let p = Path::new(p);
        p.is_absolute() && !is_special(p) && !p.starts_with(dir.path())
    };
    Ok(looked.into_iter().flatten().filter(here).collect())
}
fn ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}
/// rustc asks for these once, to share the processors with other jobs, and goes on without.
/// They name what is open on this machine.
const JOBS: [&str; 3] = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];
/// The variables that a worker gets at once: what Cargo sets for a compile, and what rustc and
/// linkers read. The action is stored where others can read it; see `Errand::wants`.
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
    fn a_folder_that_may_be_written_to_leaves_those_beside_it_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        for d in ["usr/lib/python", "usr/local/bin", "usr/local/share", "etc"] {
            fs::create_dir_all(top.join(d)).unwrap();
            fs::write(top.join(d).join("x"), "").unwrap();
        }
        let mut sent = Sent::new([top.clone()], BTreeSet::new());
        sent.tree(&top).unwrap();
        let all = |names: &[&str]| names.iter().map(|n| top.join(n)).collect::<BTreeSet<_>>();
        let tops = all(&["usr/local/bin"]);
        let expected = all(&["etc", "usr/lib", "usr/local/share"]);
        assert_eq!(closed(&sent, &tops), expected);
        assert_eq!(closed(&sent, &[top.clone()].into()), BTreeSet::new());
    }
    #[test]
    fn each_file_that_a_command_may_change_becomes_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let (shared, dir) = (top.join("shared"), top.join("dir"));
        fs::write(&shared, "same").unwrap();
        fs::create_dir(&dir).unwrap();
        // Two files of an action that the service has once.
        let files = [dir.join("a"), dir.join("b")];
        for f in &files {
            fs::hard_link(&shared, f).unwrap();
        }
        let links = [dir.join("file"), top.join("link")];
        std::os::unix::fs::symlink("a", &links[0]).unwrap();
        std::os::unix::fs::symlink("dir", &links[1]).unwrap();
        let line = |mode, s, p: &Path| format!("{mode:o} {s} 7 {}\0", p.display());
        let list = [
            line(0o777, 4, &links[1]),
            line(0o777, 3, &links[0]),
            line(0o640, 2, &files[1]),
            line(0o755, 1, &files[0]),
            line(0o750, 5, &dir),
        ];
        own(list.concat().as_bytes()).unwrap();
        let is = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap();
            (m.permissions().mode() & 0o7777, modified(&m))
        };
        assert_eq!(is(&files[0]), (0o755, (1, 7)));
        assert_eq!(is(&files[1]), (0o640, (2, 7)));
        assert_eq!(is(&dir), (0o750, (5, 7)));
        assert_eq!((is(&links[0]).1, is(&links[1]).1), ((3, 7), (4, 7)));
        assert_eq!(fs::read_link(&links[0]).unwrap(), Path::new("a"));
        fs::write(&files[0], "other").unwrap();
        let all = [&shared, &files[0], &files[1]].map(|p| fs::read_to_string(p).unwrap());
        assert_eq!(all, ["same", "other", "same"]);
        // Nothing starts with a part of them.
        assert!(own(line(0o644, 1, &dir.join("gone")).as_bytes()).is_err());
    }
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
