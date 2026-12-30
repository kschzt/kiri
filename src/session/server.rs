//! One session for each build. Every compile that Cargo starts asks it, so what is slow to
//! set up is set up once: the store connection, digests, the compiler's identity.
//!
//! It belongs to a process: to the `kiri` command, which starts it, or, if something else
//! started Cargo, to that Cargo, and then the first compile starts it. It is a process of its
//! own, because uploads may go on after the build has ended.
use super::{
    attach::How,
    turns::{self, Turn, Turns},
    wire::{recv, send, Ask, Reply, Told, ENDPOINT},
};
use crate::{
    process::{briefly, close_others, Given, Process},
    worker::{
        doctest,
        events::{take_left, Events},
        executor::{when_idle, Request, Run},
        limit,
        queue::{self, Pace},
        remote, serve,
        services::{at, ci, folder, Services},
        state::ask_for_states,
        toolchain::compiler,
        whole, Host, Streams, Wanted,
    },
};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::FileTypeExt,
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{id, ExitStatus},
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::io::{unix::AsyncFd, Interest};

/// Where the session of `owner` listens.
fn endpoint(owner: &Process) -> io::Result<PathBuf> {
    Ok(folder()?.join(format!("{}-{}", owner.pid, owner.started)))
}
/// Where the session of this `kiri` command will listen.
pub(super) fn own() -> io::Result<PathBuf> {
    endpoint(&Process::read(id()).ok_or(io::ErrorKind::NotFound)?)
}
/// The owner of the session for this process, and where that listens.
fn place() -> Option<(Process, PathBuf)> {
    let named = || {
        let path = PathBuf::from(env::var_os(ENDPOINT)?);
        let (pid, started) = path.file_name()?.to_str()?.split_once('-')?;
        let owner = Process::read(pid.parse().ok()?)?;
        (owner.started == started).then_some((owner, path))
    };
    named().or_else(|| {
        let cargo = cargo()?;
        let path = endpoint(&cargo).ok()?;
        Some((cargo, path))
    })
}
/// The Cargo process that started this one. Another wrapper, or a build script, may stand
/// between them. None if it was killed: then the system has given this process to another
/// parent, which can run for as long as the machine.
fn cargo() -> Option<Process> {
    let cargo = env::var_os("CARGO").and_then(|p| fs::canonicalize(p).ok());
    let found = above().find(|p| cargo.is_some() && p.program() == cargo);
    let group = |pid| unsafe { libc::getpgid(pid) };
    let parent = above().next();
    found.or_else(|| parent.filter(|p| group(p.pid as i32) == group(0)))
}
/// The processes that this one runs below, the nearest first.
fn above() -> impl Iterator<Item = Process> {
    let parent = Process::read(std::os::unix::process::parent_id());
    std::iter::successors(parent, |p| Process::read(p.parent))
}

/// The session for this process, which starts it if nobody has. Only one thread may exist,
/// as this forks.
pub(super) fn reach() -> Option<UnixStream> {
    let (owner, path) = place()?;
    connect(&path)
        .or_else(|_| {
            // Whether the owner is a `kiri` command, which can tell the user something at its
            // end, and which Cargo it runs.
            let command = env::var_os(ENDPOINT).is_some_and(|p| *p == *path);
            let cargo = above().find(|p| command && p.parent == owner.pid);
            start(owner, &path, cargo)
        })
        .ok()
}
/// That of the `kiri` command above this process, if it runs.
pub(super) fn named() -> Option<UnixStream> {
    connect(Path::new(&env::var_os(ENDPOINT)?)).ok()
}
/// The session for this `kiri` command, which runs `cargo` and has bound its socket.
pub(super) fn start_for(
    cargo: u32,
    path: &Path,
    listener: &UnixListener,
    how: How,
    whole: Option<Wanted>,
) -> io::Result<()> {
    let owner = Process::read(id()).ok_or(io::ErrorKind::NotFound)?;
    run(owner, path, Process::read(cargo), listener, how, whole)
}
fn connect(path: &Path) -> io::Result<UnixStream> {
    shortly(path, |p| UnixStream::connect(p))
}
fn start(owner: Process, path: &Path, cargo: Option<Process>) -> io::Result<UnixStream> {
    let (listener, session) = bind(path)?;
    if let Some(listener) = listener {
        run(owner, path, cargo, &listener, How::default(), None)?;
    }
    Ok(session)
}
/// Connect to the session that listens at `path`. If there is none, also the socket for a new
/// one. Whoever connects before that runs waits for it.
pub(super) fn bind(path: &Path) -> io::Result<(Option<UnixListener>, UnixStream)> {
    // Whoever cleans up temporary files may have removed it.
    path.parent().map_or(Ok(()), fs::create_dir_all)?;
    let turn = path.with_file_name("starting");
    let turn = File::create(&turn).map_err(|e| at(&turn, e))?;
    turn.lock()?;
    // Someone else may have been quicker.
    if let Ok(session) = connect(path) {
        return Ok((None, session));
    }
    let _ = fs::remove_file(path); // Of a session that was killed.
    let listener = shortly(path, |p| UnixListener::bind(p))?;
    Ok((Some(listener), connect(path)?))
}
fn run(
    owner: Process,
    path: &Path,
    cargo: Option<Process>,
    listener: &UnixListener,
    how: How,
    whole: Option<Wanted>,
) -> io::Result<()> {
    match unsafe { libc::fork() } {
        -1 => {
            let _ = fs::remove_file(path);
            Err(io::Error::last_os_error())
        }
        0 => {
            detach(listener.as_raw_fd());
            queue::many_files();
            match Services::new() {
                Ok(mut s) => {
                    if how.explain {
                        s.events.explain();
                    }
                    let s = Box::leak(Box::new(s));
                    listen(s, listener, &owner, cargo, path, how, whole)
                }
                // Everybody sees that the session is gone. The first to connect is the `kiri`
                // command, and that reads why at the end.
                Err(e) => {
                    let _ = fs::remove_file(path);
                    let _ = listener.set_nonblocking(true);
                    if let Ok((mut first, _)) = listener.accept() {
                        let _ = send(&mut first, &First::Err(e.to_string()));
                    }
                }
            }
            unsafe { libc::_exit(0) }
        }
        _ => Ok(()),
    }
}
fn shortly<T>(path: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let (folder, name) = path
        .parent()
        .zip(path.file_name())
        .ok_or(io::ErrorKind::NotFound)?;
    briefly(folder, |short| f(&short.join(name)))
}

/// Whether the user waits with `kiri finish`, and not at the end of each build.
fn later() -> bool {
    env::var_os("KIRI_SAVE").is_some_and(|v| v == "later")
}
/// Cargo has ended, so tell its session. A machine that runs CI may be gone in a moment, so
/// wait there until the store has everything, also from earlier builds. Elsewhere, and if the
/// user waits later, the sessions go on alone.
pub(super) fn finish(path: Option<&Path>, started: Result<UnixStream, String>) {
    let end = |mut session: UnixStream| -> Result<(), String> {
        // One that could not start is gone, and has told why.
        let _ = send(&mut session, &Ask::End);
        let first = recv::<First>(&mut session);
        let (said, left, asking) = first.map_err(|_| "the session ended early")??;
        said.iter().for_each(|s| tell(s));
        if ci() {
            // Questions about what is there already save nothing.
            let left = left - asking;
            let s = if left == 1 { "" } else { "s" };
            let how = if later() {
                "; `kiri finish` waits for that"
            } else {
                ""
            };
            if left > 0 {
                tell(&format!("saving {left} result{s} to the store{how}"));
            }
            // Something may be lost already, though nothing is left to save.
            if !later() {
                let last = recv::<Vec<String>>(&mut session);
                let last = last.unwrap_or_else(|_| vec![DIED.into()]);
                last.iter().for_each(|s| tell(s));
            }
        }
        Ok(())
    };
    // The same one, except if its name was gone and a compile started another. Then the second
    // time nobody answers.
    let named = path.and_then(|p| connect(p).ok()).map(end);
    let started = started.and_then(end);
    if let Err(why) = named.unwrap_or(Err(String::new())).or(started) {
        tell(&format!("this build ran without the cache: {why}"));
    }
    if path.is_some() && ci() && !later() {
        finish_all(path);
    }
}
const DIED: &str = "the session ended before everything was saved";
/// Wait until the sessions of all builds that have ended, except the one at `own`, have stored
/// everything, and tell what was lost. The answer is how many builds still run.
pub(super) fn finish_all(own: Option<&Path>) -> usize {
    let all = folder().and_then(fs::read_dir).into_iter().flatten();
    let all = all.flatten().map(|e| e.path());
    let is_socket = |p: &PathBuf| {
        p.symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
    };
    let asked = all.filter(|p| is_socket(p) && own != Some(p));
    // All of them first, so that they hurry at the same time.
    let asked = asked.map(|path| {
        let session = connect(&path).and_then(|mut s| send(&mut s, &Ask::Finish).map(|()| s));
        (path, session)
    });
    let mut running = 0;
    for (path, session) in asked.collect::<Vec<_>>() {
        match session.and_then(|mut s| recv::<Option<Vec<String>>>(&mut s)) {
            Ok(None) => running += 1,
            Ok(Some(last)) => last.iter().for_each(|s| tell(s)),
            // One that ends as it should takes its name away first.
            Err(_) if fs::remove_file(&path).is_ok() => tell(DIED),
            Err(_) => {}
        }
    }
    // Of those that ended before anyone asked.
    tell(&take_left().unwrap_or_default());
    running
}
/// What a session answers at the end of its `kiri`, or why it could not start.
type First = Result<(Vec<String>, usize, usize), String>;
pub(super) fn tell(text: &str) {
    text.lines().for_each(|l| eprintln!("kiri: {l}"));
}

/// Keep nothing of the caller's: a pipe, a lock or a directory it waits for.
fn detach(keep: RawFd) {
    unsafe {
        libc::setsid();
    }
    let _ = env::set_current_dir("/");
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
        for fd in 0..3 {
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
    close_others(&[0, 1, 2, keep]);
}

#[derive(Default)]
struct State {
    served: u32,
    restored: u32,
    active: usize,
    /// The libraries that were compiled in this build, and not restored.
    compiled: BTreeSet<String>,
    /// Of those that are active, whose command has ended.
    ending: usize,
    ended: bool,
    /// The target folder is being restored, and Cargo must not look into it.
    restoring: bool,
    /// Cargo has asked for the version of the compiler.
    asked: bool,
    /// The Cargo that asked for the first command, if that is the user's.
    cargo: Option<Option<Asks>>,
    /// The `kiri` command, once its Cargo has ended.
    command: Option<UnixStream>,
    /// Somebody waits until everything is stored.
    hurry: bool,
    /// `kiri finish`, or later builds in CI, that wait for that.
    waiting: Vec<UnixStream>,
}
/// How often to look whether the owner still runs.
const LOOK: Duration = Duration::from_millis(100);
/// So long after the last compile of its own build, a session waits for those of others.
const LONG: Duration = Duration::from_secs(10);

/// Ends the process when its owner has ended and all uploads are done.
/// `cargo`: the one that a `kiri` command runs.
fn listen(
    services: &'static Services,
    listener: &UnixListener,
    owner: &Process,
    cargo: Option<Process>,
    path: &Path,
    how: How,
    whole: Option<Wanted>,
) {
    let state = State {
        active: whole.is_some().into(),
        restoring: whole.is_some(),
        ..State::default()
    };
    let (state, changed) = (&Mutex::new(state), &Condvar::new());
    let (command, queue) = (cargo.is_some(), &services.queue);
    let turns = remote::wanted()
        .then(|| Turns::new(how.more_jobs))
        .and_then(Result::ok);
    let turns = turns.as_ref();
    queue.start();
    // Only `kiri` can wait at the end, and what is done by then need not be waited for.
    state.lock().unwrap().hurry = ci();
    thread::scope(|scope| {
        if let Some(whole) = whole {
            scope.spawn(move || {
                restore(services, whole, (state, changed));
                changed.notify_all();
            });
        }
        scope.spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                scope.spawn(move || {
                    answer(services, conn, (state, changed), command, owner, turns);
                    changed.notify_all();
                });
            }
        });
        // Whether somebody compiled when it was asked last. One look can fall between two
        // compiles of a build.
        let mut busy = true;
        let mut used = Instant::now();
        let mut room = Instant::now();
        let mut look = |s: &State| {
            // Every command wakes this up, and all files that wait are looked at.
            if room.elapsed() >= LOOK {
                queue.make_room();
                room = Instant::now();
            }
            if s.active > 0 {
                used = Instant::now();
            }
            let was = std::mem::replace(&mut busy, !queue::nobody_compiles());
            queue.pace(match (busy || was, used.elapsed() > LONG) {
                _ if s.hurry => Pace::Full,
                (false, _) => Pace::Full,
                (true, true) => Pace::Slow,
                (true, false) => Pace::Wait,
            });
        };
        let mut s = state.lock().unwrap();
        while s.command.is_none() && owner.runs() {
            look(&s);
            s = changed.wait_timeout(s, LOOK).unwrap().0;
        }
        let mut command = s.command.take();
        // Before the user can do anything else with the folder.
        services.whole.over();
        if let (None, Some(cargo)) = (&command, cargo) {
            // `kiri` was killed. Linux has ended its Cargo then, macOS has not.
            cargo.signal(libc::SIGKILL);
        }
        if command.is_some() {
            // The last commands get their keys meanwhile.
            drop(s);
            services.whole.ended();
            s = state.lock().unwrap();
        } else {
            // Nobody knows whether it had built everything.
            services.whole.give_up(&anyhow::anyhow!("Cargo was ended"));
        }
        if let Some(command) = &mut command {
            // Cargo did not wait until the last ones have their keys and reasons. That does not
            // take until they are stored. In CI the next step may change an input, and then a
            // result without a key would be lost.
            while (ci() || services.events.explains()) && s.ending > 0 {
                look(&s);
                s = changed.wait_timeout(s, LOOK).unwrap().0;
            }
            let mut said = services.events.take_whys();
            said.push(services.events.take_said());
            ask_for_states(services);
            // In this order: a round may end meanwhile.
            let asking = services.used.asking();
            let left = (s.active + queue.left()).max(asking);
            let first = First::Ok((said, left, asking));
            let _ = send(command, &first);
        }
        // It keeps its name meanwhile: somebody may ask it to finish.
        loop {
            look(&s);
            if s.active > 0 {
                s = changed.wait_timeout(s, LOOK).unwrap().0;
                continue;
            }
            drop(s);
            ask_for_states(services);
            services.whole.look(services);
            let done = queue.wait(LOOK);
            s = state.lock().unwrap();
            if done && s.active == 0 {
                break;
            }
        }
        if s.served > 0 {
            let (used, whole) = services.used.count();
            let event = serde_json::json!({"phase":"session","pid":id(),"served":s.served,"restored":s.restored,"states_asked":used,"states_whole":whole});
            services.events.note_session(event);
        }
        let last = services.events.take_last();
        let mut heard = false;
        if let Some(mut command) = command.filter(|_| !later()) {
            heard = send(&mut command, &last).is_ok();
        }
        for mut asked in std::mem::take(&mut s.waiting) {
            // One of them tells it.
            let last = Some(if heard { Vec::new() } else { last.clone() });
            heard |= send(&mut asked, &last).is_ok();
        }
        if !heard && !last.is_empty() {
            services.events.leave(&last, later());
        }
        // Before anyone else can ask, who would wait until all is tidy.
        let _ = fs::remove_file(path);
        let served = s.served;
        drop(s);
        // Otherwise everything was fresh.
        if served > 0 {
            services.space.end();
            when_idle(limit::keep);
        }
        // The listener still waits. Whoever connects now finds no session.
        unsafe { libc::_exit(0) }
    });
}

fn answer(
    services: &'static Services,
    mut conn: UnixStream,
    (state, changed): (&Mutex<State>, &Condvar),
    command: bool,
    owner: &Process,
    turns: Option<&Turns>,
) {
    let mut request = match recv(&mut conn) {
        Ok(Ask::Do(request)) => request,
        Ok(Ask::Compiler(request)) => {
            thread::scope(|s| {
                if !services.stores.none() {
                    s.spawn(|| compiler(&services.digests, &request, &request.program));
                }
                // After the first time Cargo reads the manifests, and after the second it looks
                // into the target folder.
                let mut s = state.lock().unwrap();
                let wait = std::mem::replace(&mut s.asked, true) && s.restoring;
                drop(s);
                let _ = send(&mut conn, &wait);
                if wait {
                    restored(state, changed);
                }
                drop(conn);
            });
            return;
        }
        Ok(Ask::Rustdoc(request)) => {
            let compiled = state.lock().unwrap().compiled.clone();
            let ours = match services.stores.none() {
                true => None,
                false => doctest::ours(&request, &compiled)
                    .inspect_err(|e| services.events.left_to_rustdoc(&request, e))
                    .ok(),
            };
            let _ = send(&mut conn, &ours);
            return;
        }
        Ok(Ask::End) => {
            let mut s = state.lock().unwrap();
            if !s.ended {
                (s.ended, s.command) = (true, Some(conn));
            }
            return;
        }
        Ok(Ask::Finish) => {
            if owner.runs() {
                let _ = send(&mut conn, &None::<Vec<String>>);
            } else {
                let mut s = state.lock().unwrap();
                s.hurry = true;
                s.waiting.push(conn);
            }
            return;
        }
        Err(_) => return,
    };
    restored(state, changed);
    if services.whole.wanted() {
        let cargo = cargo_of(&request, owner);
        let mut s = state.lock().unwrap();
        // The first one is the user's: nothing is there yet that it could run.
        let first = || {
            services
                .whole
                .started(cargo.as_ref().map(|c| c.had.clone()));
            cargo.clone()
        };
        request.part = cargo.is_some() && *s.cargo.get_or_insert_with(first) == cargo;
    }
    let _compiling = queue::compiling();
    if !state.lock().unwrap().hurry {
        services.queue.pace(Pace::Wait);
    }
    let mut asker = Asker {
        services,
        conn: Some(conn),
        state,
        // Cargo hides what a build script prints, and rustdoc shows it as the compiler's.
        shown: (!command && !request.script && request.doctest.is_none())
            .then_some(&services.events),
        // rustdoc has as many threads as it is told.
        turns: turns.filter(|_| request.doctest.is_none() && !turns::has_one(&request)),
        library: doctest::library(&request),
    };
    {
        let mut s = state.lock().unwrap();
        s.served += 1;
        s.active += 1;
    }
    // Whatever goes wrong, Cargo's process sees the end of the stream and does the work itself.
    let _ = catch_unwind(AssertUnwindSafe(move || {
        let as_it_is = asker.turns.map(|_| request.clone());
        if !serve(services, request, &mut asker)? {
            if let Some(request) = as_it_is {
                let status = asker.run(&request)?.status;
                return asker.done(status, None, false);
            }
            asker.compiled();
            let said = asker.said();
            asker.send(&Reply::NotReused(said))?;
        }
        io::Result::Ok(())
    }));
    state.lock().unwrap().active -= 1;
}
/// Restore everything that `request` builds into `target`, or begin to collect it.
fn restore(
    services: &'static Services,
    whole: Wanted,
    (state, changed): (&Mutex<State>, &Condvar),
) {
    let ready = || {
        state.lock().unwrap().restoring = false;
        changed.notify_all();
    };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let rest = whole::restore(services, whole);
        if let Some(rest) = rest {
            let mut s = state.lock().unwrap();
            (s.served, s.restored) = (s.served + 1, s.restored + 1);
            drop(s);
            ready();
            rest();
        }
    }));
    ready();
    state.lock().unwrap().active -= 1;
}
/// Wait until nothing more comes into the target folder by itself.
fn restored(state: &Mutex<State>, changed: &Condvar) {
    let s = state.lock().unwrap();
    drop(changed.wait_while(s, |s| s.restoring).unwrap());
}
/// A Cargo.
#[derive(Clone, PartialEq)]
struct Asks {
    cargo: Process,
    given: Given,
    /// What the child of `kiri` was started with: this one, or that of Clippy above it.
    had: Given,
}
/// The Cargo that wants this, if it can be that of the `kiri` command `owner`: its child, or that of
/// Clippy, which Cargo becomes. With `cargo run` it becomes the user's program too, and what that
/// starts has other variables than the user gave.
fn cargo_of(request: &Request, owner: &Process) -> Option<Asks> {
    let above = |p: &Process| Process::read(p.parent);
    let asks = request.id.split_once('-')?.0.parse().ok();
    let cargo = above(&asks.and_then(Process::read)?)?;
    let program = cargo.program()?;
    let named = request.var("CARGO").and_then(|p| fs::canonicalize(p).ok());
    if named? != program {
        return None;
    }
    let given = cargo.given()?;
    let had = if cargo.parent == owner.pid {
        given.clone()
    } else {
        let clippy = above(&cargo).filter(|p| p.parent == owner.pid)?;
        let its = clippy.program()? == program.with_file_name("cargo-clippy");
        let mut had = its.then(|| clippy.given())??;
        // Cargo sets this for its subcommands.
        had.env.remove(OsStr::new("CARGO"));
        had
    };
    Some(Asks { cargo, given, had })
}
/// The process that Cargo started for one command.
struct Asker<'a> {
    services: &'static Services,
    conn: Option<UnixStream>,
    state: &'a Mutex<State>,
    /// If the user sees what it prints: what to tell.
    shown: Option<&'a Events>,
    /// If it has to wait for one before it runs here.
    turns: Option<&'a Turns>,
    /// What it makes, if that is a library.
    library: Option<String>,
}
impl Asker<'_> {
    fn conn(&mut self) -> io::Result<&mut UnixStream> {
        Ok(self.conn.as_mut().ok_or(io::ErrorKind::NotConnected)?)
    }
    fn compiled(&mut self) {
        let library = self.library.take();
        self.state.lock().unwrap().compiled.extend(library);
    }
    fn said(&self) -> String {
        self.shown.map(Events::take_said).unwrap_or_default()
    }
    fn send(&mut self, reply: &Reply) -> io::Result<()> {
        send(self.conn()?, reply)
    }
}
impl Host for Asker<'_> {
    /// It owns the terminal, the signals and Cargo's job tokens, so it starts the
    /// compiler. If it goes away, so does this run.
    fn run(&mut self, request: &Request) -> io::Result<Run> {
        let (mut request, began) = (request.clone(), Instant::now());
        let turn = self.turns.map(|t| t.take(self.conn()?.as_raw_fd()));
        let turn = turn.transpose()?;
        let waited = began.elapsed();
        if let Some(turn) = &turn {
            turn.mark(&mut request);
        }
        let shared = turn.as_ref().and_then(Turn::shared);
        self.send(&Reply::Run(request, shared))?;
        loop {
            match recv(self.conn()?)? {
                // Whoever uses it asks for its digest in a few milliseconds.
                Told::Metadata(path) => {
                    let made = &self.services.made;
                    thread::spawn(move || made.digest(&path));
                }
                Told::Ended(status, stdout, stderr, mut cost) => {
                    if let Some(cost) = &mut cost {
                        cost.waited = waited;
                    }
                    return Ok(Run {
                        status: ExitStatus::from_raw(status),
                        stdout,
                        stderr,
                        cost,
                        printed: true,
                    });
                }
            }
        }
    }
    /// It sends nothing while it waits, so all there is to read is the end.
    async fn gone(&self) {
        let conn = self.conn.as_ref().and_then(|c| c.try_clone().ok());
        // Safety: the registration owns the stream, so the descriptor stays open.
        let watch = |c| unsafe { AsyncFd::register_with_interest(c, Interest::READABLE) };
        match conn.and_then(|c| watch(c).ok()) {
            Some(conn) => drop(conn.readable().await),
            None => std::future::pending().await,
        }
    }
    fn done(
        &mut self,
        status: ExitStatus,
        unsaid: Option<Streams>,
        restored: bool,
    ) -> io::Result<()> {
        match restored {
            true => self.state.lock().unwrap().restored += 1,
            false => self.compiled(),
        }
        let said = self.said();
        let mut conn = self.conn.take().ok_or(io::ErrorKind::NotConnected)?;
        // First this: then Cargo may end.
        self.state.lock().unwrap().ending += 1;
        send(&mut conn, &Reply::Done(status.into_raw(), unsaid, said))
    }
}
impl Drop for Asker<'_> {
    fn drop(&mut self) {
        if self.conn.is_none() {
            self.state.lock().unwrap().ending -= 1;
        }
    }
}
