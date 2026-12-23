//! The part of a remote build script run that is on the worker: it runs the script and
//! lists every path that the script, or a tool that it starts, looks for.
//!
//! A script that does not find a tool or a header often goes on and builds something
//! else. The list tells the client what this machine lacked. The kernel stops the
//! processes at each system call that takes a path, before it is done, so that the list
//! has what is there and what is not.
use crate::worker::{asked::Listener, kinds::archive::pack};
use std::{
    collections::BTreeSet,
    env,
    ffi::{CString, OsStr, OsString},
    fs::{self, File},
    io::{self, Error, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::FileExt,
    },
    path::{Path, PathBuf},
    ptr,
};

pub const FLAG: &str = "--watch-build-script";
/// ARCHIVE LIST ASKED PROGRAM ARGS: OUT_DIR as one file, the paths, the variables that
/// the script asked for, and what to run.
pub fn requested() -> Option<Vec<OsString>> {
    let mut args = env::args_os().skip(1);
    (args.next()? == FLAG).then(|| args.collect())
}
pub fn run(args: &[OsString]) -> io::Result<i32> {
    let [archive, list, asked, command @ ..] = args else {
        return Err(Error::other("expected ARCHIVE LIST ASKED PROGRAM"));
    };
    let program = command.first().ok_or(Error::other("no program"))?;
    let listener = Listener::new(Path::new(program), &env::temp_dir())?;
    if let Some(l) = &listener {
        for (k, v) in l.variables(env::var_os("LD_PRELOAD").as_deref()) {
            env::set_var(k, v);
        }
    }
    let mut looked = BTreeSet::new();
    let code = watch(command, &mut looked)?;
    match &listener {
        Some(l) => drop(fs::copy(l.list(), asked)?),
        None => drop(File::create(asked)?),
    }
    let mut to = io::BufWriter::new(File::create(list)?);
    for p in &looked {
        to.write_all(p.as_bytes())?;
        to.write_all(b"\0")?;
    }
    to.flush()?;
    if code == 0 {
        let out = env::var_os("OUT_DIR").unwrap_or_default();
        pack(Path::new(&out), Path::new(archive)).map_err(Error::other)?;
    }
    Ok(code)
}

/// A system call that takes a path: its number, and which arguments are the directory
/// that a relative path starts from, the path, and the flags of an open.
type Call = (libc::c_long, Option<usize>, usize, Option<usize>);
const CALLS: &[Call] = &[
    (libc::SYS_openat, Some(0), 1, Some(2)),
    (libc::SYS_openat2, Some(0), 1, None),
    (libc::SYS_newfstatat, Some(0), 1, None),
    (libc::SYS_statx, Some(0), 1, None),
    (libc::SYS_faccessat, Some(0), 1, None),
    (libc::SYS_faccessat2, Some(0), 1, None),
    (libc::SYS_readlinkat, Some(0), 1, None),
    (libc::SYS_execve, None, 0, None),
    (libc::SYS_execveat, Some(0), 1, None),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_open, None, 0, Some(1)),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_stat, None, 0, None),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_lstat, None, 0, None),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_access, None, 0, None),
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_readlink, None, 0, None),
];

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
fn watch(command: &[OsString], looked: &mut BTreeSet<OsString>) -> io::Result<i32> {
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
            looked.extend(path(pid));
        } else if event == libc::PTRACE_EVENT_STOP {
            // Stopped by a signal such as SIGTSTP, until SIGCONT. Or it has just started.
            if signal != libc::SIGTRAP {
                go_on.0 = libc::PTRACE_LISTEN;
            }
        } else if event == 0 {
            go_on.1 = signal;
        }
        // It may have been killed in the meantime.
        let _ = ptrace(go_on.0 as _, pid, 0, go_on.1 as usize);
    }
}
fn filter() -> Vec<libc::sock_filter> {
    let step = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    // The number of the call is the first word of what a filter sees.
    let mut all = vec![step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0)];
    let last = CALLS.len() as u8;
    for (i, call) in CALLS.iter().enumerate() {
        let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        all.push(step(equal, last - i as u8, 0, call.0 as u32));
    }
    let ret = libc::BPF_RET | libc::BPF_K;
    all.push(step(ret, 0, 0, libc::SECCOMP_RET_ALLOW));
    all.push(step(ret, 0, 0, libc::SECCOMP_RET_TRACE));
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
/// The path that a stopped process is about to use, with a slash at the end if it opens
/// a directory to list it.
fn path(pid: i32) -> Option<OsString> {
    const GET_SYSCALL_INFO: u32 = 0x420e;
    let mut at = Stopped::default();
    let place = (&raw mut at) as usize;
    ptrace(GET_SYSCALL_INFO, pid, size_of::<Stopped>(), place).ok()?;
    let call = CALLS.iter().find(|c| c.0 as u64 == at.number)?;
    let (_, base, path, flags) = *call;
    let mut path = text(pid, at.args[path])?;
    // The loader asks for `/a/` to see whether there is such a directory.
    while path.len() > 1 && path.ends_with(b"/") {
        path.pop();
    }
    if path.is_empty() {
        return None; // It means the open file itself.
    }
    let base = match base.map(|i| at.args[i] as i32) {
        Some(fd) if fd != libc::AT_FDCWD => format!("/proc/{pid}/fd/{fd}"),
        _ => format!("/proc/{pid}/cwd"),
    };
    let mut path = if path.starts_with(b"/") {
        PathBuf::from(OsString::from_vec(path))
    } else {
        fs::read_link(base).ok()?.join(OsStr::from_bytes(&path))
    }
    .into_os_string();
    if flags.is_some_and(|i| at.args[i] as i32 & libc::O_DIRECTORY != 0) {
        path.push("/");
    }
    Some(path)
}
/// A string in the memory of `pid`.
fn text(pid: i32, mut at: u64) -> Option<Vec<u8>> {
    let memory = File::open(format!("/proc/{pid}/mem")).ok()?;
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
