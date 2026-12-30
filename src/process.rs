//! Facts about other processes: from /proc, or from the kernel's library on macOS.
#[cfg(target_os = "macos")]
use macos as system;
#[cfg(not(target_os = "macos"))]
use proc as system;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::{fd::RawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
};

/// A running process, told apart from a later one of that number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub started: String,
}
impl Process {
    /// None if it has ended, also if its parent has not noticed yet, or if this system does
    /// not tell.
    pub fn read(pid: u32) -> Option<Self> {
        let (parent, started) = system::parent_and_start(pid)?;
        Some(Self {
            pid,
            parent,
            started,
        })
    }
    pub fn runs(&self) -> bool {
        Self::read(self.pid).is_some_and(|now| now.started == self.started)
    }
    /// The file it runs.
    pub fn program(&self) -> Option<PathBuf> {
        system::program(self.pid)
    }
    /// What it was started with. Another program that takes its place keeps the number and the
    /// start.
    pub fn given(&self) -> Option<Given> {
        system::given(self.pid)
    }
    /// The files it has open. One that has ended has none.
    pub fn files(&self) -> Vec<PathBuf> {
        system::files(self.pid)
    }
    /// Everything it started, directly or not, that still runs below it.
    pub fn below(&self) -> Vec<Self> {
        let mut found = Vec::new();
        for child in system::children(self.pid) {
            if let Some(child) = Self::read(child) {
                let rest = child.below();
                found.push(child);
                found.extend(rest);
            }
        }
        found
    }
    pub fn signal(&self, sig: i32) {
        if self.runs() {
            unsafe { libc::kill(self.pid as i32, sig) };
        }
    }
}

/// What a program gets when it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct Given {
    /// Without its own name.
    pub args: Vec<OsString>,
    pub env: BTreeMap<OsString, OsString>,
}
impl Given {
    /// From all its texts, of which the first is its own name.
    fn new<'a>(args: impl Iterator<Item = &'a [u8]>, env: impl Iterator<Item = &'a [u8]>) -> Self {
        let text = |b: &[u8]| OsStr::from_bytes(b).to_owned();
        let pair = |v: &[u8]| {
            let at = v.iter().position(|b| *b == b'=')?;
            Some((text(&v[..at]), text(&v[at + 1..])))
        };
        Self {
            args: args.skip(1).map(text).collect(),
            env: env.filter_map(pair).collect(),
        }
    }
}

/// The file that this process runs, on Linux also after it was replaced or removed.
pub fn own_program() -> io::Result<PathBuf> {
    system::own_program()
}
/// Close all files but these.
pub fn close_others(keep: &[RawFd]) {
    let open: Vec<RawFd> = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    for fd in open.iter().filter(|fd| !keep.contains(fd)) {
        unsafe { libc::close(*fd) };
    }
}
/// Give `f` a short name of `folder`. A socket's name has room for about 100 bytes.
pub fn briefly<T>(folder: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    system::briefly(&File::open(folder)?, f)
}

#[cfg(not(target_os = "macos"))]
mod proc {
    use super::Given;
    use std::{
        fs::{self, File},
        io,
        os::fd::AsRawFd,
        path::{Path, PathBuf},
    };
    pub fn own_program() -> io::Result<PathBuf> {
        Ok("/proc/self/exe".into())
    }
    pub fn briefly<T>(folder: &File, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
        f(format!("/proc/self/fd/{}", folder.as_raw_fd()).as_ref())
    }
    pub fn parent_and_start(pid: u32) -> Option<(u32, String)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return None;
        }
        let parent = fields.next()?.parse().ok()?;
        Some((parent, fields.nth(17)?.into()))
    }
    pub fn program(pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    pub fn given(pid: u32) -> Option<Given> {
        let read = |what| fs::read(format!("/proc/{pid}/{what}")).ok();
        let (args, env) = (read("cmdline")?, read("environ")?);
        // Each text ends with a zero.
        let texts =
            |all| <[u8]>::split(<[u8]>::strip_suffix(all, &[0]).unwrap_or(all), |b| *b == 0);
        Some(Given::new(texts(&args), texts(&env)))
    }
    pub fn files(pid: u32) -> Vec<PathBuf> {
        let open = fs::read_dir(format!("/proc/{pid}/fd"));
        let open = open.into_iter().flatten().flatten();
        open.filter_map(|e| fs::read_link(e.path()).ok()).collect()
    }
    pub fn children(pid: u32) -> Vec<u32> {
        let tasks = fs::read_dir(format!("/proc/{pid}/task"));
        let lists = tasks.into_iter().flatten().flatten().map(|task| {
            let list = fs::read_to_string(task.path().join("children"));
            list.unwrap_or_default()
        });
        lists
            .flat_map(|l| {
                let pids = l.split_whitespace().filter_map(|c| c.parse().ok());
                pids.collect::<Vec<_>>()
            })
            .collect()
    }
}
#[cfg(target_os = "macos")]
mod macos {
    use super::Given;
    use std::{
        env,
        ffi::OsString,
        fs::File,
        io, mem,
        os::{fd::AsRawFd, unix::ffi::OsStringExt},
        path::{Path, PathBuf},
        ptr,
    };
    pub fn own_program() -> io::Result<PathBuf> {
        env::current_exe()
    }
    extern "C" {
        /// This thread's own working directory; -1 ends that.
        fn pthread_fchdir_np(fd: i32) -> i32;
    }
    pub fn briefly<T>(folder: &File, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
        if unsafe { pthread_fchdir_np(folder.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let done = f(".".as_ref());
        unsafe { pthread_fchdir_np(-1) };
        done
    }
    /// From sys/proc_info.h, like the number of the question.
    #[repr(C)]
    struct Named {
        about: [u64; 3],
        file: libc::vnode_info_path,
    }
    const NAMED: i32 = 2;
    pub fn parent_and_start(pid: u32) -> Option<(u32, String)> {
        let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
        let (at, size) = ((&raw mut info).cast(), mem::size_of_val(&info) as i32);
        let got = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, at, size) };
        let started = format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec);
        (got == size).then_some((info.pbi_ppid, started))
    }
    pub fn program(pid: u32) -> Option<PathBuf> {
        let mut path = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let (at, size) = (path.as_mut_ptr().cast(), path.len() as u32);
        let got = unsafe { libc::proc_pidpath(pid as i32, at, size) };
        path.truncate(usize::try_from(got).ok().filter(|n| *n > 0)?);
        Some(OsString::from_vec(path).into())
    }
    pub fn given(pid: u32) -> Option<Given> {
        let ask = |what: &mut [i32], to: *mut libc::c_void, size: &mut usize| {
            let (at, n) = (what.as_mut_ptr(), what.len() as u32);
            let done = unsafe { libc::sysctl(at, n, to, size, ptr::null_mut(), 0) };
            (done == 0).then_some(())
        };
        let (mut most, mut size) = (0i32, mem::size_of::<i32>());
        let to = (&raw mut most).cast();
        ask(&mut [libc::CTL_KERN, libc::KERN_ARGMAX], to, &mut size)?;
        let mut all = vec![0; usize::try_from(most).ok()?];
        let (to, mut size) = (all.as_mut_ptr().cast(), all.len());
        let what = &mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
        ask(what, to, &mut size)?;
        all.truncate(size);
        // How many arguments, the file and some zeros, then the arguments and the variables, each
        // with a zero at its end. After the last one is an empty text.
        let (count, rest) = all.split_first_chunk()?;
        let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
        let end = rest.iter().position(|b| *b == 0)?;
        let start = end + rest[end..].iter().position(|b| *b != 0)?;
        let mut texts = rest[start..].split(|b| *b == 0);
        let args: Vec<_> = texts.by_ref().take(count).collect();
        let env = texts.take_while(|t| !t.is_empty());
        Some(Given::new(args.into_iter(), env))
    }
    pub fn files(pid: u32) -> Vec<PathBuf> {
        let list = |to: *mut libc::proc_fdinfo, size: usize| unsafe {
            let (what, to) = (libc::PROC_PIDLISTFDS, to.cast());
            libc::proc_pidinfo(pid as i32, what, 0, to, size as i32).max(0) as usize
        };
        let one = mem::size_of::<libc::proc_fdinfo>();
        let room = list(ptr::null_mut(), 0) / one + 16;
        let mut open: Vec<libc::proc_fdinfo> = Vec::with_capacity(room);
        let got = list(open.as_mut_ptr(), room * one) / one;
        unsafe { open.set_len(got.min(room)) };
        let files = open
            .iter()
            .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32);
        let path = |f: &libc::proc_fdinfo| {
            let mut named: Named = unsafe { mem::zeroed() };
            let (at, size) = ((&raw mut named).cast(), mem::size_of_val(&named) as i32);
            let got = unsafe { libc::proc_pidfdinfo(pid as i32, f.proc_fd, NAMED, at, size) };
            let path = named.file.vip_path.as_flattened().iter();
            let path: Vec<_> = path.take_while(|c| **c != 0).map(|c| *c as u8).collect();
            (got == size).then(|| OsString::from_vec(path).into())
        };
        files.filter_map(path).collect()
    }
    pub fn children(pid: u32) -> Vec<u32> {
        let room = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
        let mut pids = vec![0u32; room.max(0) as usize + 64];
        let (at, size) = (pids.as_mut_ptr().cast(), mem::size_of_val(&*pids) as i32);
        let got = unsafe { libc::proc_listchildpids(pid as i32, at, size) };
        pids.truncate(got.max(0) as usize);
        pids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{id, Command, Stdio};
    #[test]
    fn a_child_is_found_until_it_ends() {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "sleep 60 & wait"]).stdin(Stdio::null());
        let mut child = shell.spawn().unwrap();
        let me = Process::read(id()).unwrap();
        let mine = |p: &Process| p.pid == child.id() && p.parent == me.pid;
        let sleeps = |p: &Process| p.parent == child.id();
        while !(me.below().iter().any(mine) && me.below().iter().any(sleeps)) {}
        assert_eq!(
            me.program(),
            std::env::current_exe().unwrap().canonicalize().ok()
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(me.files().contains(&file.path().canonicalize().unwrap()));
        let known = Process::read(child.id()).unwrap();
        let given = known.given().unwrap();
        assert_eq!(given.args, ["-c", "sleep 60 & wait"]);
        // macOS does not tell the variables of its own programs, such as this shell.
        let given = me.given().unwrap();
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        assert_eq!(given.args, args);
        assert_eq!(
            given.env.get(OsStr::new("PATH")),
            std::env::var_os("PATH").as_ref()
        );
        let mut other = known.clone();
        other.started.push('1');
        other.signal(libc::SIGKILL);
        assert_eq!(Process::read(child.id()).as_ref(), Some(&known));
        let sleep = known.below();
        known.signal(libc::SIGKILL);
        child.wait().unwrap();
        assert_eq!(Process::read(known.pid), None);
        sleep.iter().for_each(|p| p.signal(libc::SIGKILL));
    }
}
