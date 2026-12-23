//! Running a command and handing its outcome to Cargo.
use super::{
    kinds::{doctest, launcher},
    rustc::operand,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    panic::resume_unwind,
    path::PathBuf,
    process::{self, Command, ExitStatus, Stdio},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

/// A command to run as it is. Everything the worker knows about it is in here, not in
/// the worker's own process, which may serve other commands too.
#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    #[serde(with = "pairs")]
    pub env: BTreeMap<OsString, OsString>,
    /// The program is a build script.
    pub script: bool,
    /// rustdoc asked for it, to compile a doctest.
    pub doctest: bool,
    /// What the program reads there, if not nothing.
    pub stdin: Option<String>,
    /// Marks the events of one command.
    pub id: String,
}
/// JSON has no objects with such keys.
mod pairs {
    use super::{BTreeMap, OsString};
    use serde::{Deserialize, Deserializer, Serializer};
    type Env = BTreeMap<OsString, OsString>;
    pub fn serialize<S: Serializer>(env: &Env, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(env)
    }
    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Env, D::Error> {
        Ok(Vec::deserialize(d)?.into_iter().collect())
    }
}
impl Request {
    /// What Cargo, or the launcher of a build script, started this process for.
    pub fn from_process() -> io::Result<Self> {
        let mut args = env::args_os().skip(1);
        let script = launcher::launched();
        let missing = || io::Error::other("expected command");
        let compiler = doctest::compiler();
        let program = script.as_ref().or(compiler.as_ref());
        let program = program.map(|p| p.clone().into_os_string());
        // The place it was started in says which one.
        let rustdoc = || doctest::is_rustdoc().then(|| "rustdoc".into());
        let program = program.or_else(rustdoc);
        let program = program.or_else(|| args.next()).ok_or_else(missing)?;
        let args: Vec<_> = args.collect();
        let stdin = compiler.is_some() && args.iter().any(|a| a == "-");
        let stdin = stdin.then(|| io::read_to_string(io::stdin()));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self {
            program,
            args,
            script: script.is_some(),
            doctest: compiler.is_some(),
            stdin: stdin.transpose()?,
            cwd: env::current_dir()?,
            env: env::vars_os().collect(),
            id: format!("{}-{}", process::id(), now.as_nanos()),
        })
    }
    pub fn var(&self, name: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.env.get(name.as_ref()).map(OsString::as_os_str)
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
    /// What starts the compiler: the program, after a wrapper with rustc's path.
    pub fn compiler(&self) -> Command {
        let mut c = self.start(&self.program);
        c.args(&self.args[..self.wrapped() as usize]);
        c
    }
    /// The directories in a variable such as PATH.
    pub fn split(&self, name: &str) -> Vec<PathBuf> {
        env::split_paths(self.var(name).unwrap_or_default()).collect()
    }
    /// Another program, started the way this command is.
    pub fn start(&self, program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        c.env_clear().envs(&self.env).current_dir(&self.cwd);
        c
    }
    pub fn command(&self) -> Command {
        let mut c = self.start(&self.program);
        c.args(&self.args);
        c
    }
}
/// How a command ended. Cargo has already seen both streams.
pub struct Run {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}
/// Run a command here and pass its messages on as they come: Cargo starts dependents
/// as soon as it hears that the metadata is ready.
pub fn local(request: &Request) -> io::Result<Run> {
    fn pass(from: impl io::Read, mut to: impl Write) -> Vec<u8> {
        let (mut from, mut all) = (BufReader::new(from), Vec::new());
        loop {
            let old = all.len();
            if !matches!(from.read_until(b'\n', &mut all), Ok(n) if n > 0) {
                return all;
            }
            let _ = to.write_all(&all[old..]).and_then(|()| to.flush());
        }
    }
    let text = request.stdin.as_deref();
    let mut child = request
        .command()
        .stdin(text.map_or_else(Stdio::inherit, |_| Stdio::piped()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let input = child.stdin.take().zip(text);
    let (stdout, stderr) = std::thread::scope(|s| {
        // An error means that it does not want to read everything.
        s.spawn(|| input.map(|(mut to, text)| to.write_all(text.as_bytes())));
        let out = s.spawn(|| pass(out, io::stdout()));
        let err = pass(err, io::stderr());
        (out.join().unwrap_or_default(), err)
    });
    Ok(Run {
        status: child.wait()?,
        stdout,
        stderr,
    })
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
/// its priority cannot take it back.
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
/// Do `work` in a child that Cargo does not wait for, if there can be one. Only this
/// thread may exist when it is called.
pub fn background(work: impl FnOnce()) {
    let Ok(null) = File::options().read(true).write(true).open("/dev/null") else {
        return;
    };
    match unsafe { libc::fork() } {
        -1 => {}
        0 => {
            for fd in 0..3 {
                unsafe { libc::dup2(null.as_raw_fd(), fd) };
            }
            work();
            unsafe { libc::_exit(0) }
        }
        // The child has it now, with the files it owns.
        _ => std::mem::forget(work),
    }
}
