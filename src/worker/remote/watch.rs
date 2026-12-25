//! The part of a remote run that is on the worker: it runs the command and lists what the
//! command, or a program that it starts, asks the machine.
//!
//! The kernel stops the processes at each system call that is not in HARMLESS, before it is
//! done, so that the lists have what is there and what is not. A call that nobody here
//! knows is listed too: then the answer may be another one than on the user's machine.
use super::{ASKED, CHANGED, CODE, GONE, LOOKED, SEEN, STARTED, STRANGE, TOOK};
use crate::worker::asked::{Listener, ENVIRONMENT, STEP, TRAP};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{CString, OsStr, OsString},
    fmt::Display,
    fs::{self, File},
    io::{self, Error, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::FileExt,
    },
    path::{Path, PathBuf},
    ptr,
    time::Instant,
};

/// TO EXPANDED PROGRAM ARGS: the folder for the lists, the file that rustc opens when it has
/// run all macros, and what to run.
pub fn run(args: &[OsString]) -> io::Result<i32> {
    let [to, expanded, command @ ..] = args else {
        return Err(Error::other("expected TO EXPANDED PROGRAM"));
    };
    let to = Path::new(to);
    let program = command.first().ok_or(Error::other("no program"))?;
    let listener = Listener::new(Path::new(program), to, true)?;
    if let Some(l) = &listener {
        for (k, v) in l.variables(env::var_os("LD_PRELOAD").as_deref()) {
            env::set_var(k, v);
        }
    }
    let mut seen = Seen::default();
    let began = Instant::now();
    let code = watch(command, expanded, &mut seen)?;
    let took = began.elapsed().as_micros();
    // What was made and is gone again changed nothing.
    let changed = seen.changed.iter();
    let changed = changed.filter(|(p, before)| **before || exists(p));
    let mut file = io::BufWriter::new(File::create(to.join(PART))?);
    let mut part = |name: &str, all: &mut dyn Iterator<Item = &OsString>| {
        file.write_all(name.as_bytes())?;
        for n in all.filter(|n| !n.is_empty()) {
            file.write_all(b"\0")?;
            file.write_all(n.as_bytes())?;
        }
        file.write_all(b"\0\0")
    };
    part(CODE, &mut [code.to_string().into()].iter())?;
    part(TOOK, &mut [took.to_string().into()].iter())?;
    part(LOOKED, &mut seen.looked.iter())?;
    part(GONE, &mut seen.gone.iter())?;
    part(CHANGED, &mut changed.map(|(p, _)| p))?;
    part(STRANGE, &mut seen.strange.iter())?;
    part(
        STARTED,
        &mut seen.started.iter().flat_map(|(p, by)| [p, by]),
    )?;
    if let Some(l) = &listener {
        let asked = fs::read(l.list())?;
        let asked: Vec<_> = asked
            .split(|b| *b == 0)
            .map(|n| OsString::from_vec(n.into()))
            .collect();
        part(ASKED, &mut asked.iter())?;
    }
    file.flush()?;
    // Whoever finds it has all of it.
    fs::rename(to.join(PART), to.join(SEEN))?;
    Ok(code)
}
const PART: &str = "part";
#[derive(Default)]
struct Seen {
    /// Paths. One with a slash at the end was listed, `//` for the top.
    looked: BTreeSet<OsString>,
    /// Those of them about the machine that are not there.
    gone: BTreeSet<OsString>,
    /// What it wrote to, made or removed, and whether that was there before.
    changed: BTreeMap<OsString, bool>,
    /// What nobody here can compare with the user's machine, in words.
    strange: BTreeSet<OsString>,
    /// Programs in the order of their start, with the program that started each.
    started: Vec<(OsString, OsString)>,
}

/// Calls whose answer does not depend on the machine, or only in ways in which it differs
/// from run to run on the same one: the time, process numbers, random bytes.
const HARMLESS: &[libc::c_long] = &[
    // Files and pipes that are open already. The calls that open them are checked.
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_pread64,
    libc::SYS_pwrite64,
    libc::SYS_preadv,
    libc::SYS_pwritev,
    libc::SYS_preadv2,
    libc::SYS_pwritev2,
    libc::SYS_lseek,
    libc::SYS_close,
    libc::SYS_close_range,
    libc::SYS_fstat,
    libc::SYS_fcntl,
    libc::SYS_flock,
    libc::SYS_dup,
    libc::SYS_dup3,
    libc::SYS_pipe2,
    libc::SYS_socketpair,
    libc::SYS_recvfrom,
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_sync,
    libc::SYS_ftruncate,
    libc::SYS_fallocate,
    libc::SYS_fadvise64,
    libc::SYS_readahead,
    libc::SYS_copy_file_range,
    libc::SYS_sendfile,
    libc::SYS_fchdir,
    libc::SYS_getcwd,
    libc::SYS_umask,
    libc::SYS_ppoll,
    libc::SYS_pselect6,
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_pwait,
    libc::SYS_epoll_pwait2,
    libc::SYS_eventfd2,
    libc::SYS_memfd_create,
    // Memory.
    libc::SYS_brk,
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mprotect,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_msync,
    libc::SYS_mincore,
    libc::SYS_mlock,
    libc::SYS_mlock2,
    libc::SYS_munlock,
    libc::SYS_membarrier,
    libc::SYS_mseal,
    // Threads and processes of its own.
    libc::SYS_exit,
    libc::SYS_exit_group,
    libc::SYS_wait4,
    libc::SYS_waitid,
    libc::SYS_futex,
    libc::SYS_futex_waitv,
    libc::SYS_set_robust_list,
    libc::SYS_get_robust_list,
    libc::SYS_set_tid_address,
    libc::SYS_rseq,
    libc::SYS_gettid,
    libc::SYS_getpid,
    libc::SYS_getppid,
    libc::SYS_getpgid,
    libc::SYS_getsid,
    libc::SYS_setpgid,
    libc::SYS_setsid,
    libc::SYS_tgkill,
    libc::SYS_getrusage,
    libc::SYS_times,
    // Signals.
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigpending,
    libc::SYS_rt_sigsuspend,
    libc::SYS_rt_sigtimedwait,
    libc::SYS_sigaltstack,
    libc::SYS_restart_syscall,
    // Time and chance.
    libc::SYS_clock_gettime,
    libc::SYS_clock_getres,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_gettimeofday,
    libc::SYS_getrandom,
    // The user is the same there.
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
    libc::SYS_getresuid,
    libc::SYS_getresgid,
    // How much of the machine it may use: programs choose the number of their threads and
    // the size of their buffers by it. The C library asks for limits at every start.
    libc::SYS_prlimit64,
    libc::SYS_sysinfo,
    libc::SYS_sched_getaffinity,
    libc::SYS_sched_setaffinity,
    libc::SYS_sched_yield,
    libc::SYS_getcpu,
    libc::SYS_getpriority,
    libc::SYS_setpriority,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_arch_prctl,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_dup2,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_pipe,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_select,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_epoll_create,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_epoll_wait,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_eventfd,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_fork,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_vfork,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_getpgrp,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_getrlimit,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_setrlimit,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_time,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_alarm,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_pause,
];

/// What a call does with a path. The numbers say which argument has the flags.
enum Does {
    Look,
    /// Nothing, if there is something already.
    Make,
    Change,
    Open(usize),
    /// It asks whether it may read, write or start it.
    Access(usize),
}
use Does::*;
/// A path that a call takes: the number of the call, and which arguments are the directory
/// that a relative path starts from, and the path.
type Takes = (libc::c_long, Option<usize>, usize, Does);
const PATHS: &[Takes] = &[
    (libc::SYS_openat, Some(0), 1, Open(2)),
    (libc::SYS_newfstatat, Some(0), 1, Look),
    (libc::SYS_statx, Some(0), 1, Look),
    (libc::SYS_faccessat, Some(0), 1, Access(2)),
    (libc::SYS_faccessat2, Some(0), 1, Access(2)),
    (libc::SYS_readlinkat, Some(0), 1, Look),
    (libc::SYS_chdir, None, 0, Look),
    (libc::SYS_execve, None, 0, Look),
    (libc::SYS_execveat, Some(0), 1, Look),
    (libc::SYS_mkdirat, Some(0), 1, Make),
    (libc::SYS_mknodat, Some(0), 1, Make),
    (libc::SYS_linkat, Some(0), 1, Look),
    (libc::SYS_linkat, Some(2), 3, Make),
    (libc::SYS_unlinkat, Some(0), 1, Change),
    (RENAMEAT, Some(0), 1, Change),
    (RENAMEAT, Some(2), 3, Change),
    (libc::SYS_renameat2, Some(0), 1, Change),
    (libc::SYS_renameat2, Some(2), 3, Change),
    (libc::SYS_fchmodat, Some(0), 1, Change),
    (libc::SYS_utimensat, Some(0), 1, Change),
    (libc::SYS_truncate, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_open, None, 0, Open(1)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_creat, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_stat, None, 0, Look),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_lstat, None, 0, Look),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_access, None, 0, Access(1)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_readlink, None, 0, Look),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_mkdir, None, 0, Make),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_mknod, None, 0, Make),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_link, None, 0, Look),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_link, None, 1, Make),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_rmdir, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_unlink, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_rename, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_rename, None, 1, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_chmod, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_utime, None, 0, Change),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_utimes, None, 0, Change),
];
/// Not in `libc` for ARM.
const RENAMEAT: libc::c_long = if cfg!(target_arch = "aarch64") {
    38
} else {
    264
};
#[cfg(target_arch = "x86_64")]
const LISTS: &[libc::c_long] = &[libc::SYS_getdents64, libc::SYS_getdents];
#[cfg(not(target_arch = "x86_64"))]
const LISTS: &[libc::c_long] = &[libc::SYS_getdents64];
/// The kernel's name for this kind of program, and an ELF file's.
const ARCH: (u32, u16) = if cfg!(target_arch = "aarch64") {
    (0xc000_00b7, 183)
} else {
    (0xc000_003e, 62)
};
/// Questions about the kind of an open file, and copies that share its blocks.
const IOCTLS: &[u64] = &[
    libc::TCGETS as _,
    0x802c_542a, // TCGETS2
    libc::TIOCGWINSZ as _,
    libc::TIOCGPGRP as _,
    libc::FIONREAD as _,
    libc::FIONBIO as _,
    libc::FIOCLEX as _,
    libc::FIONCLEX as _,
    libc::FICLONE as _,
    libc::FICLONERANGE as _,
];
/// About the process itself.
const PRCTLS: &[libc::c_int] = &[
    libc::PR_SET_NAME,
    libc::PR_GET_NAME,
    libc::PR_SET_PDEATHSIG,
    libc::PR_GET_PDEATHSIG,
    libc::PR_SET_VMA,
    libc::PR_SET_DUMPABLE,
    libc::PR_GET_DUMPABLE,
    libc::PR_SET_THP_DISABLE,
];

impl Seen {
    fn call(&mut self, pid: i32) {
        let mut at = Stopped::default();
        let place = (&raw mut at) as usize;
        const GET_SYSCALL_INFO: u32 = 0x420e;
        if ptrace(GET_SYSCALL_INFO, pid, size_of::<Stopped>(), place).is_err() {
            return; // It has been killed.
        }
        if at.arch != ARCH.0 {
            return self.strange(pid, "it runs a program for another processor");
        }
        if self.understood(pid, at.number as _, &at.args).is_none() {
            let number = at.number;
            self.strange(pid, format_args!("it makes the system call {number}"));
        }
    }
    fn strange(&mut self, pid: i32, what: impl Display) {
        let program = fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
        let what = format!("{what}: {}", program.display());
        self.strange.insert(what.into());
    }
    /// None if it cannot be told whether the answer is the same on the user's machine.
    fn understood(&mut self, pid: i32, call: libc::c_long, args: &[u64; 6]) -> Option<()> {
        // The environment that it hands over.
        let given = match call {
            libc::SYS_execve => args[2],
            libc::SYS_execveat => args[3],
            _ => 0,
        };
        if given == TRAP as u64 {
            return None;
        }
        let mut takes = PATHS.iter().filter(|t| t.0 == call).peekable();
        if takes.peek().is_some() {
            for (_, base, path, does) in takes {
                // Without a path it means the open file itself, or it fails.
                if args[*path] != 0 {
                    let path = text(pid, args[*path])?;
                    let base = base.map(|i| args[i] as i32);
                    self.path(pid, base, path, does, args)?;
                }
            }
            return Some(());
        }
        if LISTS.contains(&call) {
            let Ok(dir) = fs::read_link(format!("/proc/{pid}/fd/{}", args[0] as i32)) else {
                return Some(()); // It has not opened that.
            };
            let mut dir = OsString::from(dir);
            dir.push("/");
            self.look(dir);
            return Some(());
        }
        let fine = match call {
            libc::SYS_ioctl => IOCTLS.contains(&(args[1] & 0xffff_ffff)),
            libc::SYS_prctl => PRCTLS.contains(&(args[0] as _)),
            // Without new namespaces, and not unseen.
            libc::SYS_clone => args[0] & 0x7e82_0000 == 0,
            libc::SYS_clone3 => {
                let mut flags = [0; 8];
                memory(pid)?.read_exact_at(&mut flags, args[0]).ok()?;
                u64::from_ne_bytes(flags) & 0x7e82_0080 == 0
            }
            libc::SYS_fchmod => {
                let file = fs::read_link(format!("/proc/{pid}/fd/{}", args[0] as i32)).ok()?;
                let there = exists(&file);
                self.changed.entry(file.into()).or_insert(there);
                true
            }
            _ => false,
        };
        fine.then_some(())
    }
    fn look(&mut self, path: OsString) {
        let below = |d: &str| Path::new(&path).starts_with(d);
        // What is below `/proc/self` is another thing for this process.
        let machine = ["/proc", "/sys", "/dev"].into_iter().any(below);
        if machine && !below("/proc/self") && !below("/proc/thread-self") && !exists(&path) {
            self.gone.insert(path.clone());
        }
        self.looked.insert(path);
    }
    fn path(
        &mut self,
        pid: i32,
        base: Option<i32>,
        path: Vec<u8>,
        does: &Does,
        args: &[u64; 6],
    ) -> Option<()> {
        if path.is_empty() {
            return Some(()); // It means the open file itself.
        }
        let path = whole(pid, base, path)?;
        let there = exists(&path);
        let changes = match does {
            Look => false,
            Make => !there,
            Change => true,
            Access(mode) => args[*mode] as i32 & libc::W_OK != 0,
            Open(flags) => {
                let writes = libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC;
                args[*flags] as i32 & writes != 0
            }
        };
        if changes {
            self.changed.entry(path.clone()).or_insert(there);
        }
        self.look(path);
        Some(())
    }
}
fn exists(path: impl AsRef<Path>) -> bool {
    fs::symlink_metadata(path).is_ok()
}
/// The path that a process means.
fn whole(pid: i32, base: Option<i32>, mut path: Vec<u8>) -> Option<OsString> {
    // The loader asks for `/a/` to see whether there is such a directory.
    while path.len() > 1 && path.ends_with(b"/") {
        path.pop();
    }
    if path.starts_with(b"/") {
        let path = PathBuf::from(OsString::from_vec(path));
        return Some(itself(pid, &path).unwrap_or(path).into());
    }
    let base = match base {
        Some(fd) if fd != libc::AT_FDCWD => format!("/proc/{pid}/fd/{fd}"),
        _ => format!("/proc/{pid}/cwd"),
    };
    let base = fs::read_link(base).ok()?;
    Some(base.join(OsStr::from_bytes(&path)).into())
}
/// `/proc/self/x` for `/proc/N/x` if that is about the process of `pid`.
fn itself(pid: i32, path: &Path) -> Option<PathBuf> {
    let below = path.strip_prefix("/proc").ok()?;
    let number = below.iter().next()?;
    let own = Path::new("/proc").join(number).join(format!("task/{pid}"));
    let rest = below.strip_prefix(number).ok()?;
    own.exists().then(|| Path::new("/proc/self").join(rest))
}

fn check(result: libc::c_long) -> io::Result<libc::c_long> {
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(result)
}
fn ptrace(what: u32, pid: i32, address: usize, data: usize) -> io::Result<libc::c_long> {
    // Safety: each caller passes what this request reads or writes.
    check(unsafe { libc::ptrace(what as _, pid, address, data) } as _)
}
fn watch(command: &[OsString], expanded: &OsStr, seen: &mut Seen) -> io::Result<i32> {
    let words: Vec<_> = command
        .iter()
        .map(|w| CString::new(w.as_bytes()))
        .collect::<Result<_, _>>()?;
    let mut argv: Vec<_> = words.iter().map(|w| w.as_ptr()).collect();
    argv.push(ptr::null());
    let filter = filter();
    let (mut wait, go) = io::pipe()?;
    let main = check(unsafe { libc::fork() }.into())? as i32;
    if main == 0 {
        drop(go);
        // Until the parent watches.
        let ready = wait.read(&mut [0]).is_ok() && stop_at_calls(&filter).is_ok();
        if ready {
            unsafe { libc::execv(argv[0], argv.as_ptr()) };
        }
        unsafe { libc::_exit(127) };
    }
    drop(wait);
    let options = libc::PTRACE_O_TRACESECCOMP
        | libc::PTRACE_O_TRACEFORK
        | libc::PTRACE_O_TRACEVFORK
        | libc::PTRACE_O_TRACECLONE
        | libc::PTRACE_O_TRACEEXEC
        | libc::PTRACE_O_EXITKILL;
    let watched = ptrace(libc::PTRACE_SEIZE as _, main, 0, options as usize);
    if watched.is_err() {
        unsafe { libc::kill(main, libc::SIGKILL) };
    }
    drop(go);
    watched?;
    loop {
        let mut status = 0;
        let pid = check(unsafe { libc::waitpid(-1, &mut status, libc::__WALL) }.into())? as i32;
        if !libc::WIFSTOPPED(status) {
            // What it left running ends with this process.
            if pid == main {
                let signal = || 128 + libc::WTERMSIG(status);
                let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
                return Ok(code.unwrap_or_else(signal));
            }
            continue;
        }
        let (signal, event) = (libc::WSTOPSIG(status), status >> 16);
        let mut go_on = (libc::PTRACE_CONT, 0);
        if event == libc::PTRACE_EVENT_SECCOMP {
            seen.call(pid);
            if !expanded.is_empty() && seen.changed.contains_key(expanded) {
                // From here on it is rustc itself that reads variables, for the linker.
                let _ = open_environment(pid);
            }
        } else if event == libc::PTRACE_EVENT_EXEC {
            seen.started
                .extend(started(pid).filter(|s| !seen.started.contains(s)));
        } else if event == libc::PTRACE_EVENT_STOP {
            // Stopped by a signal such as SIGTSTP, until SIGCONT. Or it has just started.
            if signal != libc::SIGTRAP {
                go_on.0 = libc::PTRACE_LISTEN;
            }
        } else if event == 0 {
            if signal == libc::SIGSEGV && trapped(pid) {
                seen.strange(pid, "it reads all variables at once");
                // All others end with this process.
                unsafe { libc::kill(main, libc::SIGKILL) };
                return Ok(128 + libc::SIGKILL);
            }
            go_on.1 = signal;
        }
        // It may have been killed in the meantime.
        let _ = ptrace(go_on.0 as _, pid, 0, go_on.1 as usize);
    }
}
/// Whether it ran into what stands in for its environment.
fn trapped(pid: i32) -> bool {
    // Safety: all zeros is one of its values.
    let mut why: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let place = (&raw mut why) as usize;
    let told = ptrace(libc::PTRACE_GETSIGINFO as _, pid, 0, place).is_ok();
    // Safety: a SIGSEGV has an address.
    told && (TRAP..TRAP + STEP).contains(&(unsafe { why.si_addr() } as usize))
}
/// Give it back its environment, if it has the trap.
fn open_environment(pid: i32) -> io::Result<()> {
    let memory = File::options()
        .read(true)
        .write(true)
        .open(format!("/proc/{pid}/mem"))?;
    let mut variable = [0; 8];
    memory.read_exact_at(&mut variable, (TRAP + STEP) as u64)?;
    let mut now = [0; 8];
    let variable = u64::from_ne_bytes(variable);
    memory.read_exact_at(&mut now, variable)?;
    if usize::from_ne_bytes(now) == TRAP {
        memory.write_all_at(&ENVIRONMENT.to_ne_bytes(), variable)?;
    }
    Ok(())
}
fn filter() -> Vec<libc::sock_filter> {
    let step = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |at| step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, at);
    let equal = |jt, jf, k| step(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, jt, jf, k);
    let ret = |k| step(libc::BPF_RET | libc::BPF_K, 0, 0, k);
    // What a filter sees: the number of the call, and the kind of program.
    let mut all = vec![
        load(4),
        equal(1, 0, ARCH.0),
        ret(libc::SECCOMP_RET_TRACE),
        load(0),
    ];
    let last = HARMLESS.len() as u8;
    for (i, call) in HARMLESS.iter().enumerate() {
        all.push(equal(last - i as u8, 0, *call as u32));
    }
    all.push(ret(libc::SECCOMP_RET_TRACE));
    all.push(ret(libc::SECCOMP_RET_ALLOW));
    all
}
/// Only calls that do not allocate: this is a new process.
fn stop_at_calls(filter: &[libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    unsafe {
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
        let mode = libc::SECCOMP_MODE_FILTER;
        check(libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const program).into())?;
    }
    Ok(())
}

/// PTRACE_GET_SYSCALL_INFO, the same on every processor.
#[repr(C)]
#[derive(Default)]
struct Stopped {
    kind: u8,
    arch: u32,
    ip: u64,
    sp: u64,
    number: u64,
    args: [u64; 6],
    data: u32,
}
/// The program that runs in `pid` now, and the one of the process that made `pid`.
fn started(pid: i32) -> Option<(OsString, OsString)> {
    let program = |pid: &str| fs::read_link(format!("/proc/{pid}/exe"));
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let parent = status.lines().find_map(|l| l.strip_prefix("PPid:"))?;
    // One that is gone cannot be told: then nobody knows who started this.
    let by = program(parent.trim()).unwrap_or_default();
    Some((program(&pid.to_string()).ok()?.into(), by.into()))
}
fn memory(pid: i32) -> Option<File> {
    File::open(format!("/proc/{pid}/mem")).ok()
}
/// A string in the memory of `pid`.
fn text(pid: i32, mut at: u64) -> Option<Vec<u8>> {
    let memory = memory(pid)?;
    let mut all = Vec::new();
    let mut part = [0; 256];
    while all.len() < libc::PATH_MAX as usize {
        // Not into the next page, which may not be there.
        let len = part.len().min(4096 - (at % 4096) as usize);
        let read = memory
            .read_at(&mut part[..len], at)
            .ok()
            .filter(|n| *n > 0)?;
        if let Some(end) = part[..read].iter().position(|b| *b == 0) {
            all.extend(&part[..end]);
            return Some(all);
        }
        all.extend(&part[..read]);
        at += read as u64;
    }
    None
}
const _: () = assert!(size_of::<Stopped>() == 88);
