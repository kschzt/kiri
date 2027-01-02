//! The part of a remote run that is on the worker: it runs the command and lists what the
//! command, or a program that it starts, asks the machine.
//!
//! The kernel stops the processes at each system call that is not in HARMLESS, before it is
//! done, so that the lists have what is there and what is not. A call that nobody here
//! knows is listed too: then the answer may be another one than on the user's machine.
use super::{
    differs, listing, shown, ALL, ASKED, ASKS, CHANGED, CODE, ENDED, GONE, HEARD, LISTED, LOOKED,
    MADE, PRELOAD, SEEN, STARTED, STRANGE, TAKES, TOOK, TRIED, UNHEARD,
};
use crate::worker::{
    asked::{self, loader, Listener, ENVIRONMENT, EVERY, STEP, TRAP, WANTED},
    files::writable,
    kinds::archive::pack,
    processor::native,
    sent::is_special,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    ffi::{CString, OsStr, OsString},
    fmt::Display,
    fs::{self, File},
    io::{self, Error, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{FileExt, MetadataExt},
        },
    },
    path::{Component, Path, PathBuf},
    ptr,
    time::Instant,
};

/// TO ARCHIVE EXPANDED PROGRAM ARGS: the folder for the lists; there the name of a file for all
/// that is in OUT_DIR then, if that is wanted; the file that rustc opens when it has run all
/// macros, if this is rustc; and what to run.
pub fn run(args: &[OsString]) -> io::Result<i32> {
    let [to, archive, expanded, command @ ..] = args else {
        return Err(Error::other("expected TO ARCHIVE EXPANDED PROGRAM"));
    };
    let jobs = jobserver()?;
    let to = Path::new(to);
    let program = command.first().ok_or(Error::other("no program"))?;
    let listener = Listener::new(Path::new(program), to, true)?;
    if let Some(l) = &listener {
        for (k, v) in l.variables(env::var_os("LD_PRELOAD").as_deref()) {
            env::set_var(k, v);
        }
    } else {
        env::remove_var(WANTED);
    }
    let every = fs::read_link("/etc/ld.so.preload").is_ok_and(|p| p == Path::new(PRELOAD));
    if every {
        let library = Path::new(PRELOAD).with_extension("so");
        fs::write(&library, EVERY)?;
        File::create(asked::HEARD)?;
        fs::write(PRELOAD, library.as_os_str().as_bytes())?;
    }
    let expanded = place(Path::new(expanded), true);
    let mut seen = Seen {
        first: fs::canonicalize(program).unwrap_or_default().into(),
        orders: orders(super::ORDER.as_ref()),
        there: orders(super::THERE.as_ref()),
        machine: fs::read(super::MACHINE).ok(),
        groups: fs::read(super::GROUPS).ok(),
        disk: fs::read(super::DISK).ok(),
        ..Seen::default()
    };
    let began = Instant::now();
    let code = watch(command, &expanded, &mut seen)?;
    let took = began.elapsed().as_micros();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default());
    let packs = code == 0 && !archive.is_empty();
    if let Some(p) = packs.then(|| read_only(&out)).flatten() {
        let what = format!("it leaves a file that nobody may write to: {}", p.display());
        seen.strange.insert(what.into());
    }
    drop(jobs);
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
    let pairs = |all: &BTreeSet<(OsString, OsString)>| -> Vec<_> {
        all.iter()
            .flat_map(|(a, b)| [a.clone(), b.clone()])
            .collect()
    };
    part(CODE, &mut [code.to_string().into()].iter())?;
    part(TOOK, &mut [took.to_string().into()].iter())?;
    part(LOOKED, &mut seen.looked.iter())?;
    part(GONE, &mut seen.gone.iter())?;
    part(CHANGED, &mut changed.map(|(p, _)| p))?;
    part(TRIED, &mut pairs(&seen.tried).iter())?;
    part(STRANGE, &mut seen.strange.iter())?;
    part(MADE, &mut seen.made.iter())?;
    part(TAKES, &mut seen.takes.iter())?;
    part(ASKS, &mut pairs(&seen.asks).iter())?;
    let listed = seen
        .listed
        .iter()
        .flat_map(|((by, dir), names)| [by, dir, names]);
    part(LISTED, &mut listed.into_iter())?;
    part(
        STARTED,
        &mut seen.started.iter().flat_map(|(p, by)| [p, by]),
    )?;
    let names = |list: &Path| -> io::Result<Vec<OsString>> {
        let all = fs::read(list)?;
        let all = all.split(|b| *b == 0).map(|n| OsString::from_vec(n.into()));
        Ok(all.collect())
    };
    if let Some(l) = &listener {
        part(ASKED, &mut names(&l.list())?.iter())?;
    }
    if every {
        let (loads, names): (Vec<_>, Vec<_>) = names(asked::HEARD.as_ref())?
            .into_iter()
            .partition(|n| n.as_bytes().starts_with(b"="));
        part(HEARD, &mut names.iter())?;
        let loads = |pid: i32| {
            let own = OsString::from(format!("={pid}"));
            loads.iter().filter(|n| **n == own).count()
        };
        let unheard = seen
            .runs
            .iter()
            .filter(|(pid, all)| loads(**pid) < all.len());
        part(UNHEARD, &mut unheard.flat_map(|(_, all)| all))?;
    }
    if seen.all {
        part(ALL, &mut [OsString::from("1")].iter())?;
    }
    if seen.ended {
        part(ENDED, &mut [OsString::from("1")].iter())?;
    }
    file.flush()?;
    if packs {
        pack(&out, &to.join(archive), |_| Ok(())).map_err(Error::other)?;
    }
    // Whoever finds it has all of it.
    fs::rename(to.join(PART), to.join(SEEN))?;
    Ok(code)
}
const PART: &str = "part";
/// A file below `dir` that its owner may not write to. All files of the system are so on a worker,
/// and a copy of one gets its mode.
fn read_only(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let m = e.metadata().ok()?;
        match m.is_dir() {
            true => read_only(&e.path()),
            false => (m.is_file() && m.mode() & 0o200 == 0).then(|| e.path()),
        }
    })
}
/// Cargo shares the user's processors through a pipe that is open in all its commands, under the
/// numbers that this variable names. Here there is another one for this command.
fn jobserver() -> io::Result<Option<[OwnedFd; 2]>> {
    let all = env::var("CARGO_MAKEFLAGS").unwrap_or_default();
    let mut words = all.split_whitespace();
    let Some(auth) = words.find_map(|w| w.strip_prefix(super::JOBSERVER)) else {
        return Ok(None);
    };
    let number = |n: &str| n.parse::<i32>().ok().filter(|n| *n > 2);
    let ends = auth.split_once(',');
    let ends = ends.and_then(|(r, w)| Some((number(r)?, number(w)?)));
    let (r, w) = ends.ok_or(Error::other("unknown job server"))?;
    let (from, to) = io::pipe()?;
    let jobs = env::var("NUM_JOBS").ok().and_then(|n| n.parse().ok());
    let here = std::thread::available_parallelism().map_or(1, |n| n.get());
    let tokens = here.min(jobs.unwrap_or(here)).saturating_sub(1);
    (&to).write_all(&vec![b'|'; tokens])?;
    // Out of the way of both numbers first. Unlike those, a copy stays open in what is started.
    let above =
        |fd: i32| check(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, r.max(w) + 1) }.into());
    let own = |fd: libc::c_long| unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let copies = (own(above(from.as_raw_fd())?), own(above(to.as_raw_fd())?));
    // They may have those numbers.
    drop((from, to));
    let (from, to) = copies;
    let place = |fd: &OwnedFd, at| check(unsafe { libc::dup2(fd.as_raw_fd(), at) }.into());
    Ok(Some([own(place(&from, r)?), own(place(&to, w)?)]))
}
/// The names in folders, each with its place.
type Orders = HashMap<OsString, HashMap<OsString, usize>>;
#[derive(Default)]
struct Seen {
    /// The program to run.
    first: OsString,
    /// Paths. One with a slash at the end was listed, `//` for the top.
    looked: BTreeSet<OsString>,
    /// Those of them about the machine that are not there.
    gone: BTreeSet<OsString>,
    /// All of them about the machine, each after the program that looked.
    asks: BTreeSet<(OsString, OsString)>,
    /// The names in a folder in the order in which a program got them, by both.
    listed: BTreeMap<(OsString, OsString), OsString>,
    /// What it wrote to, made or removed, and whether that was there before.
    changed: BTreeMap<OsString, bool>,
    /// All that it tried to change except what is in a folder of its own, and `writable` then. Of
    /// that only the first if it just asked whether it may.
    tried: BTreeSet<(OsString, OsString)>,
    /// What nobody here can compare with the user's machine, in words.
    strange: BTreeSet<OsString>,
    /// Programs in the order of their start, with the program that started each.
    started: Vec<(OsString, OsString)>,
    /// What each process ran, one after the other.
    runs: BTreeMap<i32, Vec<OsString>>,
    /// Programs that it made itself, and that do not take all variables at once.
    made: BTreeSet<OsString>,
    /// Programs with a library that can, and what is known of each library.
    takes: BTreeSet<OsString>,
    libraries: HashMap<OsString, bool>,
    /// The names in folders with their place on the user's machine.
    orders: Orders,
    /// The same for folders that it has looked into, with all names that are there.
    there: Orders,
    /// When it first looked for one of those that is not here.
    vain: Option<Instant>,
    /// It was not worth going on.
    ended: bool,
    /// What `uname` says on the user's machine, if that was sent.
    machine: Option<Vec<u8>>,
    /// What `statfs` says of OUT_DIR there, likewise.
    disk: Option<Vec<u8>>,
    /// The numbers of the user's groups there, if they were sent.
    groups: Option<Vec<u8>>,
    /// Processes in a call after which the answer is changed.
    waits: HashMap<i32, Answer>,
    /// The first program read all variables at once.
    all: bool,
    /// It has made links. The user's machine does not know where those lead.
    links: bool,
}

/// Calls whose answer does not depend on the machine, or only in ways in which it differs
/// from run to run on the same one: the time, process numbers, random bytes.
const HARMLESS: &[libc::c_long] = &[
    // Files, pipes and sockets that are open already. The calls that open them are checked.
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
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_sync,
    libc::SYS_ftruncate,
    libc::SYS_fallocate,
    libc::SYS_fadvise64,
    libc::SYS_readahead,
    libc::SYS_copy_file_range,
    libc::SYS_sendfile,
    libc::SYS_splice,
    libc::SYS_tee,
    libc::SYS_vmsplice,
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
    libc::SYS_signalfd4,
    libc::SYS_timerfd_create,
    libc::SYS_timerfd_settime,
    libc::SYS_timerfd_gettime,
    libc::SYS_memfd_create,
    libc::SYS_socketpair,
    libc::SYS_recvfrom,
    libc::SYS_recvmsg,
    libc::SYS_shutdown,
    libc::SYS_getsockopt,
    libc::SYS_setsockopt,
    libc::SYS_getsockname,
    libc::SYS_getpeername,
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
    libc::SYS_pidfd_send_signal,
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
    libc::SYS_getitimer,
    libc::SYS_setitimer,
    libc::SYS_timer_create,
    libc::SYS_timer_settime,
    libc::SYS_timer_gettime,
    libc::SYS_timer_delete,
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
    /// The thing itself, also if it is a link.
    Change,
    /// What a link leads to, unless the flags in this argument say no.
    Write(Option<usize>),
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
    (libc::SYS_symlinkat, Some(1), 2, Make),
    (libc::SYS_linkat, Some(0), 1, Look),
    (libc::SYS_linkat, Some(2), 3, Make),
    (libc::SYS_unlinkat, Some(0), 1, Change),
    (RENAMEAT, Some(0), 1, Change),
    (RENAMEAT, Some(2), 3, Change),
    (libc::SYS_renameat2, Some(0), 1, Change),
    (libc::SYS_renameat2, Some(2), 3, Change),
    (libc::SYS_fchmodat, Some(0), 1, Write(None)),
    (FCHMODAT2, Some(0), 1, Write(Some(3))),
    (libc::SYS_utimensat, Some(0), 1, Write(Some(3))),
    (libc::SYS_truncate, None, 0, Write(None)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_open, None, 0, Open(1)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_creat, None, 0, Write(None)),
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
    (libc::SYS_symlink, None, 1, Make),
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
    (libc::SYS_chmod, None, 0, Write(None)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_utime, None, 0, Write(None)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_utimes, None, 0, Write(None)),
];
/// These two are not in `libc` for ARM.
const FCHMODAT2: libc::c_long = 452;
const RENAMEAT: libc::c_long = if cfg!(target_arch = "aarch64") {
    38
} else {
    264
};
#[cfg(target_arch = "x86_64")]
const LISTS: &[libc::c_long] = &[libc::SYS_getdents64, libc::SYS_getdents];
#[cfg(not(target_arch = "x86_64"))]
const LISTS: &[libc::c_long] = &[libc::SYS_getdents64];
const GET_SYSCALL_INFO: u32 = 0x420e;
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

/// The address says where the kernel puts it.
enum Answer {
    /// Of which folder, and how many names there are.
    List(OsString, usize, u64),
    Machine(u64),
    Disk(u64),
    /// For how many there is room.
    Groups(u64, u64),
}
impl Seen {
    fn call(&mut self, pid: i32) {
        let mut at = Stopped::default();
        let place = (&raw mut at) as usize;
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
        let (mut call, mut args) = (call, *args);
        // The same with its flags in memory.
        if call == libc::SYS_openat2 {
            let mut flags = [0; 8];
            memory(pid)?.read_exact_at(&mut flags, args[2]).ok()?;
            (call, args[2]) = (libc::SYS_openat, u64::from_ne_bytes(flags));
        }
        let args = &args;
        let start = match call {
            libc::SYS_execve => Some(1),
            libc::SYS_execveat => Some(2),
            _ => None,
        };
        if let Some(words) = start {
            // After them is the environment that it hands over.
            if args[words + 1] == TRAP as u64 {
                return None;
            }
            if native(words_of(pid, args[words])?.iter().map(String::as_str)) {
                self.strange(pid, "it asks for this machine's processor");
            }
        }
        let mut takes = PATHS.iter().filter(|t| t.0 == call).peekable();
        if takes.peek().is_some() {
            for (_, base, path, does) in takes {
                // Without a path it means the open file itself, or it fails.
                if args[*path] != 0 {
                    let path = text(pid, args[*path])?;
                    let base = base.map(|i| args[i] as i32);
                    self.path(pid, start.is_some(), base, path, does, args)?;
                }
            }
            return Some(());
        }
        if LISTS.contains(&call) {
            let Ok(dir) = fs::read_link(format!("/proc/{pid}/fd/{}", args[0] as i32)) else {
                return Some(()); // It has not opened that.
            };
            let mut dir = OsString::from(dir);
            let of = (program(pid), dir.clone());
            let new = !self.listed.contains_key(&of);
            if new || self.orders.contains_key(&dir) {
                let names = fs::read_dir(&dir).into_iter().flatten().flatten();
                let mut names: Vec<_> = names.map(|e| e.file_name()).collect();
                if let Some(order) = self.orders.get(&dir) {
                    let place = |n: &OsString| order.get(n);
                    if call == libc::SYS_getdents64 && names.iter().all(|n| place(n).is_some()) {
                        names.sort_by_key(place);
                        // At the end of the call.
                        let list = Answer::List(dir.clone(), names.len(), args[1]);
                        self.waits.insert(pid, list);
                    }
                }
                if new {
                    self.listed.insert(of, listing(names));
                }
            }
            dir.push("/");
            self.look(pid, dir);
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
            // One of the processes here.
            libc::SYS_kill | libc::SYS_pidfd_open => {
                let status = fs::read_to_string(format!("/proc/{}/status", args[0] as i32));
                let own = format!("TracerPid:\t{}\n", std::process::id());
                status.ok()?.contains(&own)
            }
            libc::SYS_uname if self.machine.is_some() => {
                self.waits.insert(pid, Answer::Machine(args[0]));
                true
            }
            libc::SYS_getgroups if self.groups.is_some() => {
                self.waits.insert(pid, Answer::Groups(args[0], args[1]));
                true
            }
            // `make` gives up the rights of another user, which it does not have.
            libc::SYS_setuid | libc::SYS_setreuid | libc::SYS_setresuid => {
                stays(call, args, unsafe { libc::geteuid() })
            }
            libc::SYS_setgid | libc::SYS_setregid | libc::SYS_setresgid => {
                stays(call, args, unsafe { libc::getegid() })
            }
            libc::SYS_socket => args[0] as i32 == libc::AF_UNIX,
            // To the other end, not to an address.
            libc::SYS_sendto => args[4] == 0,
            libc::SYS_sendmsg => {
                let mut address = [0; 8];
                memory(pid)?.read_exact_at(&mut address, args[1]).ok()?;
                address == [0; 8]
            }
            // It looks whether somebody listens there, and mostly nobody does.
            libc::SYS_connect => {
                let mut address = vec![0; (args[2] as usize).min(110)];
                memory(pid)?.read_exact_at(&mut address, args[1]).ok()?;
                let path = address.get(2..)?.split(|b| *b == 0).next()?;
                let unix = address[..2] == (libc::AF_UNIX as u16).to_ne_bytes();
                unix && !path.is_empty() && !self.found(pid, path.to_vec())?
            }
            // What kind of disk there is, and how full.
            libc::SYS_statfs => {
                let path = text(pid, args[0])?;
                let at = whole(pid, None, path.clone())?;
                let found = !path.is_empty() && self.found(pid, path.clone())?;
                !path.is_empty() && (!found || self.is_on_disk(pid, at.as_ref(), args[1]))
            }
            libc::SYS_fstatfs => {
                let file = fs::read_link(format!("/proc/{pid}/fd/{}", args[0] as i32)).ok()?;
                self.is_on_disk(pid, &file, args[1])
            }
            // `install` sets the mode of a file so. More than the 28 bytes for the three parts of a
            // mode would be lost on the way to the user.
            libc::SYS_setxattr | libc::SYS_fsetxattr => {
                let file = self.opened(pid, call == libc::SYS_fsetxattr, args[0])?;
                let name = text(pid, args[1])?;
                let there = exists(&file);
                self.changed.entry(file.into()).or_insert(there);
                name == b"system.posix_acl_access" && args[3] == 28
            }
            // What was sent has none, and here a file may have some.
            libc::SYS_getxattr
            | libc::SYS_lgetxattr
            | libc::SYS_fgetxattr
            | libc::SYS_listxattr
            | libc::SYS_llistxattr
            | libc::SYS_flistxattr => {
                let open = [libc::SYS_fgetxattr, libc::SYS_flistxattr].contains(&call);
                let file = self.opened(pid, open, args[0])?;
                is_in_out(&file)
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
    /// The call is done. Give it the answer of the user's machine.
    fn answer(&mut self, pid: i32) {
        match self.waits.remove(&pid) {
            Some(Answer::List(dir, count, at)) => {
                if sorted(pid, at, count, &self.orders[&dir]).is_none() {
                    let dir = Path::new(&dir).display();
                    self.strange(pid, format_args!("it lists {dir} in parts"));
                }
            }
            Some(what @ (Answer::Machine(at) | Answer::Disk(at))) => {
                let answer = match what {
                    Answer::Machine(_) => &self.machine,
                    _ => &self.disk,
                };
                let answer = answer.as_deref().unwrap_or_default();
                let memory = writable_memory(pid);
                if !memory.is_some_and(|m| m.write_all_at(answer, at).is_ok()) {
                    self.strange(
                        pid,
                        "it asks for the name of the machine or the kind of disk",
                    );
                }
            }
            Some(Answer::Groups(room, at)) => {
                let groups = self.groups.as_deref().unwrap_or_default();
                let count = groups.len() / 4;
                let told = match room as i32 {
                    0 => returns(pid, count as i64),
                    room if room < count as i32 => returns(pid, -i64::from(libc::EINVAL)),
                    _ => writable_memory(pid)
                        .and_then(|m| m.write_all_at(groups, at).ok())
                        .and_then(|()| returns(pid, count as i64)),
                };
                if told.is_none() {
                    self.strange(pid, "it asks for the groups of the user");
                }
            }
            None => {}
        }
    }
    fn look(&mut self, pid: i32, path: OsString) {
        let below = |d: &str| Path::new(&path).starts_with(d);
        // What is below `/proc/self` is another thing for this process.
        let machine = ["/proc", "/sys", "/dev"].into_iter().any(below);
        if machine && !below("/proc/self") && !below("/proc/thread-self") && !exists(&path) {
            self.gone.insert(path.clone());
        }
        if machine {
            self.asks.insert((program(pid), path.clone()));
            let above = Path::new(&path)
                .components()
                .any(|c| c == Component::ParentDir);
            let known =
                |p: &Path| !differs(p, path.as_bytes().ends_with(b"/")) || shown(p).exists();
            if !above && exists(&path) && !known(Path::new(&path)) {
                let what = format!("it asks about the machine: {}", Path::new(&path).display());
                self.strange.insert(what.into());
            }
        } else if self.links {
            let to = behind(Path::new(&path));
            self.looked.extend(to.into_iter().map(Into::into));
        }
        // Most runs have no such list, and then no path needs a closer look.
        let may_end = self.vain.is_none() && !self.there.is_empty();
        if may_end && is_only_there(&self.there, &path) {
            self.vain = Some(Instant::now());
        }
        self.looked.insert(path);
    }
    /// Whether it is in OUT_DIR, whose disk the user's machine told. Then that is the answer.
    fn is_on_disk(&mut self, pid: i32, path: &Path, at: u64) -> bool {
        let known = self.disk.is_some() && is_in_out(path);
        if known {
            self.waits.insert(pid, Answer::Disk(at));
        }
        known
    }
    /// The file that a call means by an open file or by its path.
    fn opened(&mut self, pid: i32, open: bool, at: u64) -> Option<PathBuf> {
        if open {
            return fs::read_link(format!("/proc/{pid}/fd/{}", at as i32)).ok();
        }
        let path = whole(pid, None, text(pid, at)?)?;
        self.look(pid, path.clone());
        Some(path.into())
    }
    /// Whether there is something at this path.
    fn found(&mut self, pid: i32, path: Vec<u8>) -> Option<bool> {
        let path = whole(pid, None, path)?;
        let there = exists(&path);
        self.look(pid, path);
        Some(there)
    }
    fn path(
        &mut self,
        pid: i32,
        starts: bool,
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
            Change | Write(_) => true,
            Access(mode) => args[*mode] as i32 & libc::W_OK != 0,
            Open(flags) => {
                let writes = libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC;
                args[*flags] as i32 & writes != 0
            }
        };
        // Also one that it moves to another place.
        self.links |= changes && !matches!(does, Open(_) | Access(_) | Write(_));
        let stays = |flags: usize| args[flags] as i32 & libc::AT_SYMLINK_NOFOLLOW != 0;
        let follows = match does {
            Look | Make | Change => false,
            Write(flags) => !flags.is_some_and(stays),
            Open(_) | Access(_) => true,
        };
        let to = match changes {
            true => place(Path::new(&path), follows),
            false => OsString::new(),
        };
        let asks = matches!(does, Access(_));
        if changes && !self.changed.contains_key(&to) {
            let own = |p: &Path| self.changed.get(p.as_os_str()) == Some(&false);
            if !Path::new(&to).ancestors().any(own) {
                let may = writable(to.as_ref());
                let may = match asks {
                    true => format!("{:?}", may.0),
                    false => format!("{may:?}"),
                };
                self.tried.insert((to.clone(), may.into()));
            }
            if !asks {
                self.changed.insert(to, there);
            }
        }
        let library = matches!(does, Open(_)) && path.as_bytes().windows(3).any(|w| w == b".so");
        let own = Path::new(&path).starts_with("/.kiri");
        // The first one is heard whatever it loads.
        let program = program(pid);
        if library && there && !own && program != self.first {
            let known = self.libraries.entry(path.clone());
            if *known.or_insert_with(|| asked::takes_all(Path::new(&path))) {
                self.takes.insert(program);
            }
        }
        if starts {
            if let Some(reader) = reader(&path)? {
                self.look(pid, reader);
            }
        }
        self.look(pid, path);
        Some(())
    }
}
/// Sort the list at `at`, which the kernel has just made. None if it is not all `count` names.
fn sorted(pid: i32, at: u64, count: usize, order: &HashMap<OsString, usize>) -> Option<()> {
    let mut stopped = Stopped::default();
    let place = (&raw mut stopped) as usize;
    ptrace(GET_SYSCALL_INFO, pid, size_of::<Stopped>(), place).ok()?;
    // At the end of a call the result is where its number was. Zero: there was no more.
    let len = stopped.number as i64;
    if len <= 0 {
        return Some(());
    }
    let memory = writable_memory(pid)?;
    let mut list = vec![0; len as usize];
    memory.read_exact_at(&mut list, at).ok()?;
    // Each: its number, the place after it, its length, its kind, its name.
    let (mut all, mut places, mut rest) = (vec![], vec![], &list[..]);
    while !rest.is_empty() {
        let size = u16::from_ne_bytes(rest.get(16..18)?.try_into().ok()?);
        let one = rest.get(..size.into()).filter(|o| o.len() > 19)?;
        let name = OsStr::from_bytes(one[19..].split(|b| *b == 0).next()?);
        places.push(&one[8..16]);
        // `.` and `..` come first.
        all.push((order.get(name), one));
        rest = &rest[one.len()..];
    }
    if all.iter().filter(|(place, _)| place.is_some()).count() != count {
        return None;
    }
    all.sort_by_key(|(place, _)| *place);
    let mut new = Vec::with_capacity(list.len());
    for ((_, one), place) in all.into_iter().zip(places) {
        new.extend([&one[..8], place, &one[16..]].concat());
    }
    memory.write_all_at(&new, at).ok()
}
/// For each folder that is named in this file, the names after it in their order.
fn orders(list: &Path) -> Orders {
    let list = fs::read(list).unwrap_or_default();
    let name = |n: &[u8]| OsString::from_vec(n.into());
    // Without a list there is one empty line.
    let lines = list.split(|b| *b == b'\n').filter(|l| !l.is_empty());
    let folders = lines.map(|f| f.split(|b| *b == 0));
    folders
        .filter_map(|mut f| Some((name(f.next()?), f.map(name).zip(0..).collect())))
        .collect()
}
/// Whether `there` has something at this path that is not here, or in this folder if the path ends
/// with a slash. Without the folder around it nobody here knows.
fn is_only_there(there: &Orders, path: &OsStr) -> bool {
    let names = |d: &Path| there.get(fs::canonicalize(d).ok()?.as_os_str());
    let at = Path::new(path);
    if path.as_bytes().ends_with(b"/") {
        return names(at).is_some_and(|all| all.keys().any(|n| !exists(at.join(n))));
    }
    let (Some(dir), Some(name)) = (at.parent(), at.file_name()) else {
        return false;
    };
    !exists(at) && names(dir).is_some_and(|all| all.contains_key(name))
}
/// The same path without its first link, then without the next one, and so on.
fn behind(path: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = vec![];
    while all.len() < 40 {
        let path = all.last().map_or(path, |p| p);
        let mut above: Vec<_> = path.ancestors().collect();
        above.reverse();
        let mut links = above
            .into_iter()
            .filter_map(|p| Some((p, fs::read_link(p).ok()?)));
        let Some((link, to)) = links.next() else {
            break;
        };
        let rest = path.strip_prefix(link).unwrap_or(Path::new(""));
        let next = link.parent().unwrap_or(link).join(to);
        all.push(match rest.as_os_str().is_empty() {
            true => next,
            false => next.join(rest),
        });
    }
    all
}
/// Where a change of `path` is made. `follows`: also if that is a link.
fn place(path: &Path, follows: bool) -> OsString {
    let mut at = path.to_owned();
    for _ in 0..40 {
        // Below `/proc` a link can lead to what has no path.
        let above = at.parent().filter(|_| !is_special(&at));
        let above = above.and_then(|d| d.canonicalize().ok());
        let (Some(above), Some(name)) = (above, at.file_name()) else {
            break;
        };
        at = above.join(name);
        match fs::read_link(&at) {
            Ok(to) if follows => at = above.join(to),
            _ => break,
        }
    }
    // One that ends with `..` has no name.
    match at.file_name() {
        Some(_) => at.into(),
        None => at.canonicalize().unwrap_or(at).into(),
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
        | libc::PTRACE_O_TRACESYSGOOD
        | libc::PTRACE_O_EXITKILL;
    let watched = ptrace(libc::PTRACE_SEIZE as _, main, 0, options as usize);
    if watched.is_err() {
        unsafe { libc::kill(main, libc::SIGKILL) };
    }
    drop(go);
    watched?;
    let (mut alive, mut ended) = (BTreeSet::new(), None);
    let began = Instant::now();
    loop {
        // Cargo goes on when nobody can write to it any more. Who runs on after that writes to
        // OUT_DIR at any time, and ends with this process here.
        if let Some(code) = ended {
            if let Some(pid) = alive.iter().find(|p| !writes_to_cargo(**p)) {
                seen.strange(*pid, "it goes on in the background");
                return Ok(code);
            }
        }
        let mut status = 0;
        let pid = check(unsafe { libc::waitpid(-1, &mut status, libc::__WALL) }.into());
        let pid = match (pid, ended) {
            (Err(e), Some(code)) if e.raw_os_error() == Some(libc::ECHILD) => return Ok(code),
            (pid, _) => pid? as i32,
        };
        if !libc::WIFSTOPPED(status) {
            alive.remove(&pid);
            seen.waits.remove(&pid);
            if pid == main {
                let signal = || 128 + libc::WTERMSIG(status);
                let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
                ended = Some(code.unwrap_or_else(signal));
            }
            continue;
        }
        alive.insert(pid);
        let (signal, event) = (libc::WSTOPSIG(status), status >> 16);
        let mut go_on = (libc::PTRACE_CONT, 0);
        if event == libc::PTRACE_EVENT_SECCOMP {
            seen.call(pid);
            // It goes on for as long as it took until then, to tell what else is missing. All that
            // it started ends with this process here.
            if seen.vain.is_some_and(|at| at.elapsed() >= at - began) {
                seen.ended = true;
                return Ok(1);
            }
            if !expanded.is_empty() && seen.changed.contains_key(expanded) {
                // From here on it is rustc itself that reads variables, for the linker.
                let _ = open_environment(pid);
            }
            if seen.waits.contains_key(&pid) {
                go_on.0 = libc::PTRACE_SYSCALL;
            }
        } else if event == libc::PTRACE_EVENT_EXEC {
            let program = program(pid);
            let above = Path::new(&program).ancestors();
            let made = { above }.any(|p| seen.changed.contains_key(p.as_os_str()));
            if made && !asked::takes_all(Path::new(&program)) {
                seen.made.insert(program.clone());
            }
            seen.runs.entry(pid).or_default().push(program);
            seen.started
                .extend(started(pid).filter(|s| !seen.started.contains(s)));
        } else if event == libc::PTRACE_EVENT_STOP {
            // Stopped by a signal such as SIGTSTP, until SIGCONT. Or it has just started.
            if signal != libc::SIGTRAP {
                go_on.0 = libc::PTRACE_LISTEN;
            }
        } else if signal == libc::SIGTRAP | 0x80 {
            seen.answer(pid);
        } else if event == 0 {
            if signal == libc::SIGSEGV && trapped(pid) {
                seen.all = true;
            }
            go_on.1 = signal;
        }
        // The run does not count any more. All others end with this process.
        if seen.all || !seen.strange.is_empty() {
            unsafe { libc::kill(main, libc::SIGKILL) };
            return Ok(128 + libc::SIGKILL);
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
    let memory = writable_memory(pid).ok_or(Error::other("it is gone"))?;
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
/// Whether it has the output of the first program open, or is ending. That will be told.
fn writes_to_cargo(pid: i32) -> bool {
    let all = fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten();
    let all = all.flatten().filter_map(|e| fs::read_link(e.path()).ok());
    let all: Vec<_> = all.collect();
    let own = [1, 2].map(|n| fs::read_link(format!("/proc/self/fd/{n}")).ok());
    let mut own = own.into_iter().flatten();
    // The kernel takes its program away before what it has open.
    own.any(|o| all.contains(&o)) || fs::read_link(format!("/proc/{pid}/exe")).is_err()
}
/// What `pid` runs now. A process that is gone runs nothing.
fn program(pid: i32) -> OsString {
    let program = fs::read_link(format!("/proc/{pid}/exe"));
    program.unwrap_or_else(|_| "?".into()).into()
}
/// What the kernel starts to read a program: for a script the one that its first line names,
/// else the loader. Without it, `execvp` goes on to the next program of that name. None if
/// this is neither.
fn reader(program: &OsStr) -> Option<Option<OsString>> {
    let mut start = Vec::new();
    let Ok(file) = File::open(program) else {
        return Some(None);
    };
    if file.metadata().is_ok_and(|m| m.is_dir()) {
        return Some(None);
    }
    file.take(4096).read_to_end(&mut start).ok()?;
    if let Some(line) = start.strip_prefix(b"#!") {
        let line = line.split(|b| *b == b'\n').next()?;
        let mut words = line.split(|b| b" \t".contains(b));
        let program = words.find(|w| !w.is_empty())?;
        return Some(Some(OsStr::from_bytes(program).into()));
    }
    let own = start.starts_with(b"\x7fELF\x02") && start.get(18..20)? == ARCH.1.to_ne_bytes();
    own.then(|| loader(&start).map(|l| OsStr::from_bytes(l).into()))
}
/// The words that `pid` gives a program, and those in the files that `@FILE` names.
fn words_of(pid: i32, at: u64) -> Option<Vec<String>> {
    let (memory, mut words) = (memory(pid)?, vec![]);
    for i in 0.. {
        let mut word = [0; 8];
        // Null stands for no words at all.
        if at == 0 {
            break;
        }
        memory.read_exact_at(&mut word, at + i * 8).ok()?;
        let word = u64::from_ne_bytes(word);
        if word == 0 {
            break;
        }
        words.push(long(pid, word)?);
    }
    let cwd = PathBuf::from(format!("/proc/{pid}/cwd"));
    let files = words.iter().filter_map(|w| w.strip_prefix('@'));
    let files = files.filter_map(|f| fs::read(cwd.join(f)).ok());
    let files: Vec<_> = files
        .map(|t| String::from_utf8_lossy(&t).into_owned())
        .collect();
    words.extend(files);
    Some(words)
}
/// Like `text`, for one of any length.
fn long(pid: i32, mut at: u64) -> Option<String> {
    let mut all = vec![];
    loop {
        let (part, whole) = piece(pid, at)?;
        at += part.len() as u64;
        all.extend(part);
        if whole {
            return Some(String::from_utf8_lossy(&all).into_owned());
        }
    }
}
/// Whether it is in OUT_DIR, where all is new.
fn is_in_out(path: &Path) -> bool {
    let out = env::var_os("OUT_DIR").and_then(|o| fs::canonicalize(o).ok());
    out.is_some_and(|o| path.starts_with(o))
}
/// Whether a call that sets numbers of the user or the group sets only this one.
fn stays(call: libc::c_long, args: &[u64; 6], own: u32) -> bool {
    let count = match call {
        libc::SYS_setuid | libc::SYS_setgid => 1,
        libc::SYS_setreuid | libc::SYS_setregid => 2,
        _ => 3,
    };
    let same = |n: &u64| [own, u32::MAX].contains(&(*n as u32));
    args[..count].iter().all(same)
}
/// Let the call that `pid` has just made return this.
fn returns(pid: i32, value: i64) -> Option<()> {
    // Safety: all zeros is one of its values.
    let mut all: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let mut place = libc::iovec {
        iov_base: (&raw mut all).cast(),
        iov_len: size_of_val(&all),
    };
    let (kind, at) = (libc::NT_PRSTATUS as usize, (&raw mut place) as usize);
    ptrace(libc::PTRACE_GETREGSET as _, pid, kind, at).ok()?;
    #[cfg(target_arch = "x86_64")]
    let result = &mut all.rax;
    #[cfg(target_arch = "aarch64")]
    let result = &mut all.regs[0];
    *result = value as u64;
    ptrace(libc::PTRACE_SETREGSET as _, pid, kind, at).ok()?;
    Some(())
}
fn writable_memory(pid: i32) -> Option<File> {
    let memory = format!("/proc/{pid}/mem");
    File::options().read(true).write(true).open(memory).ok()
}
fn memory(pid: i32) -> Option<File> {
    File::open(format!("/proc/{pid}/mem")).ok()
}
/// A path in the memory of `pid`.
fn text(pid: i32, at: u64) -> Option<Vec<u8>> {
    let (text, whole) = piece(pid, at)?;
    whole.then_some(text)
}
/// The beginning of a string there, as long as a path can be, and whether that is all of it.
fn piece(pid: i32, mut at: u64) -> Option<(Vec<u8>, bool)> {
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
            return Some((all, true));
        }
        all.extend(&part[..read]);
        at += read as u64;
    }
    Some((all, false))
}
const _: () = assert!(size_of::<Stopped>() == 88);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_list_there_are_no_folders() {
        let top = tempfile::tempdir().unwrap();
        let list = top.path().join("list");
        assert!(orders(&list).is_empty());
        fs::write(&list, "").unwrap();
        assert!(orders(&list).is_empty());
        fs::write(&list, "/a\0one\0two\n/b\0three\n").unwrap();
        let all = orders(&list);
        assert!(all.len() == 2 && all[OsStr::new("/a")][OsStr::new("two")] == 1);
    }
    #[test]
    fn a_name_that_is_only_there_is_known_by_its_folder() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        fs::create_dir(top.join("bin")).unwrap();
        File::create(top.join("bin/here")).unwrap();
        std::os::unix::fs::symlink("bin", top.join("link")).unwrap();
        let names = |all: &[&str]| all.iter().map(|n| OsString::from(*n)).zip(0..).collect();
        let there = Orders::from([
            (top.clone().into(), names(&["bin", "link", "empty"])),
            (top.join("bin").into(), names(&["here", "tool"])),
        ]);
        let only = |p: &str| is_only_there(&there, top.join(p).as_os_str());
        assert!(only("bin/tool") && only("link/tool") && only("empty") && only("bin/"));
        assert!(!only("bin/here") && !only("bin/other") && !only("bin"));
        // The folder is there and not here: it can be empty, as `/usr/local/sbin` often is.
        assert!(!only("empty/tool") && !only("empty/"));
        assert!(!is_only_there(
            &Orders::new(),
            top.join("bin/tool").as_os_str()
        ));
    }
}
