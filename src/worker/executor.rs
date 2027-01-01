//! Running a command and handing its outcome to Cargo.
use super::{
    kinds::{doctest, launcher},
    pieces::Pieces,
    remote,
    rustc::operand,
    state::Left,
    toolchain::executable,
};
use crate::process::Process;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::process::{parent_id, CommandExt, ExitStatusExt},
    panic::resume_unwind,
    path::{Path, PathBuf},
    process::{self, Command, ExitStatus, Stdio},
    sync::{
        mpsc::{channel, RecvTimeoutError},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A command to run as it is. Everything the worker knows about it is in here, not in
/// the worker's own process, which may serve other commands too.
#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub program: OsString,
    #[serde(with = "texts")]
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    #[serde(with = "pairs")]
    pub env: BTreeMap<OsString, OsString>,
    /// The program is a build script.
    pub script: bool,
    /// rustdoc asked for it, to compile a doctest. With what the compiler reads from stdin.
    pub doctest: Option<String>,
    /// Marks the events of one command.
    pub id: String,
    /// Find out which lock the command holds in a folder in here.
    pub watch: Option<PathBuf>,
    /// Cargo already has the messages up to the one that the metadata is ready, and must not get
    /// them twice.
    pub announced: bool,
    /// The folder that Cargo runs in, or whoever started this process.
    pub cargo: Option<PathBuf>,
}
/// An argument or a variable. serde writes each byte of an `OsString` as a number, and every
/// compile sends all of them to the session and back and makes keys from them.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Text<'a> {
    #[serde(borrow)]
    Plain(Cow<'a, str>),
    Odd(OsString),
}
impl<'a, S: AsRef<OsStr> + ?Sized> From<&'a S> for Text<'a> {
    fn from(s: &'a S) -> Self {
        let s = s.as_ref();
        let plain = s.to_str().map(|s| Self::Plain(s.into()));
        plain.unwrap_or_else(|| Self::Odd(s.into()))
    }
}
impl From<Text<'_>> for OsString {
    fn from(t: Text) -> Self {
        match t {
            Text::Plain(s) => s.into_owned().into(),
            Text::Odd(s) => s,
        }
    }
}
mod texts {
    use super::{OsString, Text};
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(all: &[OsString], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(all.iter().map(Text::from))
    }
    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Vec<OsString>, D::Error> {
        let all = Vec::<Text>::deserialize(d)?;
        Ok(all.into_iter().map(Into::into).collect())
    }
}
/// JSON has no objects with such keys.
mod pairs {
    use super::{BTreeMap, OsString, Text};
    use serde::{Deserialize, Deserializer, Serializer};
    type Env = BTreeMap<OsString, OsString>;
    pub fn serialize<S: Serializer>(env: &Env, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(env.iter().map(|(k, v)| (Text::from(k), Text::from(v))))
    }
    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Env, D::Error> {
        let all = Vec::<(Text, Text)>::deserialize(d)?;
        Ok(all.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
    }
}
impl Request {
    /// What Cargo, or the launcher of a build script, started this process for.
    pub fn from_process() -> io::Result<Self> {
        let mut args = env::args_os().skip(1);
        let script = launcher::launched();
        let missing = || io::Error::other("expected command");
        let (compiler, rustdoc) = (doctest::compiler(), doctest::is_rustdoc());
        let program = script.as_ref().or(compiler.as_ref());
        let program = program.map(|p| p.clone().into_os_string());
        let program = program.or_else(|| rustdoc.then(|| "rustdoc".into()));
        let program = program.or_else(|| args.next()).ok_or_else(missing)?;
        let args: Vec<_> = args.collect();
        let source = || doctest::source(&args);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self {
            program,
            doctest: compiler.map(|_| source()).transpose()?,
            args,
            script: script.is_some(),
            cwd: env::current_dir()?,
            env: env::vars_os().collect(),
            id: format!("{}-{}", process::id(), now.as_nanos()),
            watch: None,
            announced: false,
            // Only `remote` needs it. On a worker the question itself would be another one than here.
            cargo: remote::wanted()
                .then(|| fs::read_link(format!("/proc/{}/cwd", parent_id())).ok())
                .flatten()
                .filter(|p| p.to_str().is_some()),
        })
    }
    pub fn var(&self, name: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.env.get(name.as_ref()).map(OsString::as_os_str)
    }
    /// Those that a key needs.
    pub fn variables(&self, needed: impl Fn(&OsStr) -> bool) -> Vec<(Text<'_>, Text<'_>)> {
        let vars = self.env.iter().filter(|(k, _)| needed(k));
        vars.map(|(k, v)| (k.into(), v.into())).collect()
    }
    /// The argument after `flag`.
    pub fn operand(&self, flag: &str) -> Option<&OsStr> {
        operand(&self.args, flag)
    }
    /// Cargo starts a workspace wrapper such as Clippy with rustc as its first argument.
    pub fn wrapped(&self) -> bool {
        let first = self.args.first();
        !first.is_some_and(|a| a.as_encoded_bytes().starts_with(b"-"))
    }
    /// The rustc that Cargo named, also after a wrapper.
    pub fn tool(&self) -> &OsStr {
        let first = self.args.first().filter(|_| self.wrapped());
        first.unwrap_or(&self.program)
    }
    pub fn set_tool(&mut self, tool: OsString) {
        match self.wrapped() && !self.args.is_empty() {
            true => self.args[0] = tool,
            false => self.program = tool,
        }
    }
    /// What starts the compiler: the program, after a wrapper with rustc's path.
    pub fn compiler(&self) -> Command {
        let mut c = self.start(&self.program);
        c.args(&self.args[..self.wrapped() as usize]);
        c
    }
    /// The directories in a variable such as PATH. A relative one is there for the command, and
    /// the session runs in another folder.
    pub fn split(&self, name: &str) -> Vec<PathBuf> {
        let dirs = env::split_paths(self.var(name).unwrap_or_default());
        dirs.map(|d| self.cwd.join(d)).collect()
    }
    pub fn cargo_home(&self) -> Option<PathBuf> {
        let named = self.var("CARGO_HOME").map(PathBuf::from);
        named.or_else(|| Some(PathBuf::from(self.var("HOME")?).join(".cargo")))
    }
    /// Cargo never looks for changes in these.
    pub fn immutable(&self) -> Vec<PathBuf> {
        let home = self.cargo_home();
        let folders = home
            .iter()
            .flat_map(|h| [h.join("registry"), h.join("git")]);
        folders.collect()
    }
    /// What a program that is not the unit's own can go by. Cargo's variables for the unit are
    /// left out, and the name of this session.
    pub fn surroundings(&self) -> impl Serialize + '_ {
        let own = |k: &OsStr| {
            k.as_encoded_bytes().starts_with(b"CARGO") || k == "OUT_DIR" || k == "KIRI_SESSION"
        };
        (&self.cwd, self.variables(|k| !own(k)))
    }
    /// Another program, started the way this command is.
    pub fn start(&self, program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        c.env_clear().envs(&self.env).current_dir(&self.cwd);
        c
    }
    pub fn command(&self) -> Command {
        // With a name to look for in another PATH, std copies this process to start one.
        let file = executable(self, &self.program);
        let mut c = self.start(file.as_deref().unwrap_or(self.program.as_ref()));
        c.arg0(&self.program).args(&self.args);
        c
    }
}
/// How often to look for the lock.
const LOOK: Duration = Duration::from_millis(20);
/// How a command ended.
pub struct Run {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Cargo has already seen both streams.
    pub printed: bool,
    /// None: it ran on another machine.
    pub cost: Option<Cost>,
    /// What it left there for a later one.
    pub left: Option<Box<Left>>,
    /// See `stage::Item`.
    pub pieces: BTreeMap<String, Arc<Pieces>>,
}
/// What a run took, and what it left for a later one.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Cost {
    pub cpu: Duration,
    pub elapsed: Duration,
    /// For its turn, before that.
    pub waited: Duration,
    /// The lock that `Request::watch` asks for.
    pub lock: Option<PathBuf>,
}
/// Run a command here and pass its messages on as they come: Cargo starts dependents
/// as soon as it hears that the metadata is ready. Then `ready` gets that message too.
pub fn local(request: &Request, mut ready: impl FnMut(&[u8])) -> io::Result<Run> {
    /// `seen`: Cargo has these messages up to the one that `announces`. Then they are held back until
    /// that one comes, and passed on after all if it does not.
    fn pass(
        from: impl io::Read,
        mut to: impl Write,
        seen: bool,
        mut passed: impl FnMut(&[u8]),
    ) -> Vec<u8> {
        let (mut from, mut all, mut held) = (BufReader::new(from), Vec::new(), seen);
        loop {
            let old = all.len();
            if !matches!(from.read_until(b'\n', &mut all), Ok(n) if n > 0) {
                if held {
                    let _ = to.write_all(&all).and_then(|()| to.flush());
                }
                return all;
            }
            let line = &all[old..];
            if !held {
                let _ = to.write_all(line).and_then(|()| to.flush());
                passed(line);
            }
            held &= !announces(line);
        }
    }
    let began = Instant::now();
    let mut child = request
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (pid, watch) = (child.id(), request.watch.as_ref());
    let (done, running) = channel::<()>();
    let (stdout, stderr, lock) = thread::scope(|s| {
        let out = s.spawn(|| pass(out, io::stdout(), false, |_| ()));
        let lock = s.spawn(move || {
            let root = watch?;
            while running.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
                if let Some(d) = locked(pid, root) {
                    return Some(d);
                }
            }
            None
        });
        let err = pass(err, io::stderr(), request.announced, |line| {
            if announces(line) {
                ready(line)
            }
        });
        let out = out.join().unwrap_or_default();
        drop(done);
        (out, err, lock.join().ok().flatten())
    });
    let (status, cpu) = wait(pid)?;
    Ok(Run {
        status,
        stdout,
        stderr,
        cost: Some(Cost {
            cpu,
            elapsed: began.elapsed(),
            waited: Duration::ZERO,
            lock,
        }),
        left: None,
        pieces: BTreeMap::new(),
        printed: true,
    })
}
/// Whether rustc names an output in this line.
pub fn is_artifact(line: &[u8]) -> bool {
    line.starts_with(br#"{"$message_type":"artifact""#)
}
/// Whether it says that the metadata is ready.
pub fn announces(line: &[u8]) -> bool {
    is_artifact(line) && String::from_utf8_lossy(line).contains(r#""emit":"metadata""#)
}
/// The lock in a folder in `root` that the process `pid`, or one it started, has open.
fn locked(pid: u32, root: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let first = Process::read(pid)?;
    let mut all = first.below();
    all.push(first);
    all.iter().flat_map(Process::files).find(|p| {
        let here = p.parent().and_then(Path::parent) == Some(&*root);
        here && p.extension().is_some_and(|e| e == "lock")
    })
}
/// Wait for a child. Also returns the processor time that it and its children took.
fn wait(pid: u32) -> io::Result<(ExitStatus, Duration)> {
    let (mut status, mut used) = (0, unsafe { std::mem::zeroed::<libc::rusage>() });
    while unsafe { libc::wait4(pid as i32, &mut status, 0, &mut used) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    let cpu = time(used.ru_utime) + time(used.ru_stime);
    Ok((ExitStatus::from_raw(status), cpu))
}
/// Whether the compiler failed by a mistake of its own. After errors in the source it ends
/// with 1.
pub fn crashed(s: ExitStatus) -> bool {
    let signals = [libc::SIGABRT, libc::SIGBUS, libc::SIGILL, libc::SIGSEGV];
    s.code() == Some(101) || s.signal().is_some_and(|s| signals.contains(&s))
}
/// End as the compiler did: with its exit code, or by the same signal.
pub fn propagate(s: ExitStatus) -> io::Result<i32> {
    if let Some(code) = s.code() {
        return Ok(code);
    }
    let sig = s
        .signal()
        .ok_or_else(|| io::Error::other("unknown compiler status"))?;
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::signal(sig, libc::SIG_DFL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(sig);
    }
    // Still here: the signal is ignored for this process.
    Ok(128 + sig)
}
/// Do `work` with only the processor and disk time that nobody else wants: Cargo is
/// compiling the next crates now. It needs a thread of its own, as a thread that gave up
/// its priority cannot take it back. On macOS the priority stays: a lower one made edits
/// no faster.
pub fn when_idle<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let idle = || {
        #[cfg(target_os = "linux")]
        unsafe {
            let param = libc::sched_param { sched_priority: 0 };
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
            // This thread, idle class.
            libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
        }
        work()
    };
    thread::scope(|s| s.spawn(idle).join()).unwrap_or_else(|e| resume_unwind(e))
}
