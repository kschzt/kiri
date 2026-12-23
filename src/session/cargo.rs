//! `kiri <Cargo command>`: start a session, run Cargo as a child with the terminal
//! untouched, and end the way Cargo ended.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
use super::{server::Session, wire::ENDPOINT};
use anyhow::{Context, Result};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::fd::IntoRawFd,
    path::PathBuf,
    process::{Command, ExitStatus},
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Mutex,
    },
};

static PIPE: AtomicI32 = AtomicI32::new(-1);

pub(super) fn run(args: &[OsString]) -> Result<ExitStatus> {
    let mut cargo = Command::new("cargo");
    cargo.args(args);
    #[cfg(target_os = "linux")]
    let session = attach(&mut cargo, args);
    #[cfg(target_os = "linux")]
    end_together(&mut cargo);
    // Cargo stays in our process group: the terminal's Ctrl-C and Ctrl-Z reach it,
    // and a program started by `kiri run` can read from the terminal.
    let mut child = cargo.spawn().context(
        "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
    )?;
    let cancelled = Cancelled::watch(child.id())?;
    let status = child.wait()?;
    cancelled.finish();
    #[cfg(target_os = "linux")]
    if let Some(session) = session {
        session.finish();
    }
    Ok(status)
}

/// Without a session every compile does the same work by itself, so no failure here
/// stops the build.
#[cfg(target_os = "linux")]
fn attach(cargo: &mut Command, args: &[OsString]) -> Option<Session> {
    if crate::worker::off(env::var_os("KIRI").as_deref()) {
        return None;
    }
    let wrapper = ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"];
    if let Some(own) = own_setting(args, wrapper, "rustc-wrapper") {
        eprintln!("kiri: this build already has a compiler wrapper ({own}), so Kiri leaves the compiling to it.");
        return None;
    }
    cargo.env("RUSTC_WRAPPER", env::current_exe().ok()?);
    let session = Session::start().ok()?;
    cargo.env(ENDPOINT, session.endpoint());
    if own_setting(args, ["RUSTDOC", "CARGO_BUILD_RUSTDOC"], "rustdoc").is_none() {
        let link = session.endpoint().with_file_name("rustdoc");
        if std::os::unix::fs::symlink(env::current_exe().ok()?, &link).is_ok() {
            cargo.env("CARGO_BUILD_RUSTDOC", link);
        }
    }
    Some(session)
}

/// A tool that the user or the project chose: with a variable, or under `build`.
fn own_setting(args: &[OsString], variables: [&str; 2], key: &str) -> Option<String> {
    if let Some(v) = variables.iter().find_map(env::var_os) {
        let ours = env::current_exe().is_ok_and(|p| p == *v);
        return (!v.is_empty() && !ours).then(|| v.to_string_lossy().into());
    }
    // `--config` takes a setting or a file.
    let own: Vec<_> = args
        .iter()
        .take_while(|a| *a != "--")
        .filter_map(|a| a.to_str())
        .collect();
    let next = own.windows(2).filter(|w| w[0] == "--config").map(|w| w[1]);
    let given = next.chain(own.iter().filter_map(|a| a.strip_prefix("--config=")));
    let given = given.map(|v| fs::read_to_string(v).unwrap_or_else(|_| v.to_owned()));
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".cargo")));
    let dirs = env::current_dir().ok()?;
    let files = dirs
        .ancestors()
        .map(|d| d.join(".cargo"))
        .chain(home)
        .flat_map(|d| [d.join("config.toml"), d.join("config")])
        .filter_map(|p| fs::read_to_string(p).ok());
    given
        .chain(files)
        .filter_map(|t| t.parse::<toml::Table>().ok())
        .find_map(|t| {
            let v = t.get("build")?.get(key)?.as_str()?;
            (!v.is_empty()).then(|| v.to_owned())
        })
}

/// If Kiri is killed outright, Cargo goes too, as it would have on its own.
#[cfg(target_os = "linux")]
fn end_together(cargo: &mut Command) {
    use std::os::unix::process::CommandExt;
    let kiri = std::process::id();
    unsafe {
        cargo.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // It may have been killed before that.
            if libc::getppid() as u32 != kiri {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

/// A signal that another process sent to Kiri alone, and what ran below Cargo then.
/// The terminal signals the whole group itself, so its signals are not passed on.
#[derive(Default)]
struct Cancelled(Arc<Mutex<Option<Signalled>>>);
type Signalled = (i32, Vec<Process>);

impl Cancelled {
    fn watch(cargo: u32) -> Result<Self> {
        extern "C" fn note(sig: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
            unsafe {
                if (*info).si_pid() != 0 {
                    libc::write(PIPE.load(Ordering::Relaxed), (&raw const sig).cast(), 1);
                }
            }
        }
        let (mut signals, pipe) = std::os::unix::net::UnixStream::pair()?;
        PIPE.store(pipe.into_raw_fd(), Ordering::Relaxed);
        let cancelled = Self::default();
        let seen = Arc::clone(&cancelled.0);
        std::thread::spawn(move || {
            let mut sig = [0];
            while signals.read_exact(&mut sig).is_ok() {
                let sig = i32::from(sig[0]);
                // Cargo first: what it runs may want to end in its own order.
                *seen.lock().unwrap() = Some((sig, below(cargo)));
                unsafe { libc::kill(cargo as i32, sig) };
            }
        });
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction =
                note as extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        }
        Ok(cancelled)
    }

    /// Cargo has ended; its compilers and tests need not go on.
    fn finish(self) {
        if let Some((sig, rest)) = self.0.lock().unwrap().take() {
            for p in rest
                .iter()
                .filter(|p| Process::read(p.pid).as_ref() == Some(p))
            {
                unsafe { libc::kill(p.pid as i32, sig) };
            }
        }
    }
}

#[derive(PartialEq)]
struct Process {
    pid: u32,
    started: String,
}
impl Process {
    /// None where there is no /proc: then only Cargo gets the signal.
    fn read(pid: u32) -> Option<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let started = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.into();
        Some(Self { pid, started })
    }
}
fn below(pid: u32) -> Vec<Process> {
    let mut found = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
        for child in children.split_whitespace().filter_map(|c| c.parse().ok()) {
            found.extend(Process::read(child));
            found.extend(below(child));
        }
    }
    found
}

/// Cargo runs its compiler wrapper as `kiri RUSTC ARGS`, and so do build scripts, for
/// which it sets RUSTC and OUT_DIR. `rustc` alone is also a Cargo command, so outside
/// a build script the arguments decide.
pub(super) fn is_compile(args: &[OsString]) -> bool {
    let Some(tool) = args.first() else {
        return false;
    };
    let next = args.get(1).and_then(|a| a.to_str());
    let in_script = env::var_os("OUT_DIR").is_some() && env::var_os("RUSTC").as_ref() == Some(tool);
    tool.as_encoded_bytes().contains(&b'/')
        || in_script
        || (tool == OsStr::new("rustc") && matches!(next, Some("-vV" | "-" | "--crate-name")))
}
