//! The session that a Cargo run has, and which commands are for it.
use super::{jobs, server, signals, whole, wire::ENDPOINT};
use crate::worker::{doctest, executor::Request};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::Command,
};

/// The session of this command, if it has one.
pub(super) struct Attached {
    /// Where it listens.
    path: Option<PathBuf>,
    /// Its socket until it runs. Cargo can be quicker than this command, and what it starts
    /// waits there.
    socket: Option<UnixListener>,
    /// The one that this command started, also when its name is gone, or why there is none.
    /// None: nobody wanted one.
    started: Option<Result<UnixStream, String>>,
    how: How,
}
/// What the session has to know of its command.
#[derive(Clone, Copy, Default)]
pub(super) struct How {
    /// Whether to tell why each command ran.
    pub explain: bool,
    /// Whether Cargo starts more commands at once than it would by itself.
    pub more_jobs: bool,
}
impl Attached {
    /// Gives `cargo` its arguments too.
    pub(super) fn new(cargo: &mut Command, args: &[OsString]) -> Self {
        signals::end_together(cargo);
        let mut new = Self {
            path: None,
            socket: None,
            started: None,
            how: How {
                explain: verbose(args),
                more_jobs: false,
            },
        };
        let bound = attach(cargo, args).and_then(|path| {
            new.path = path;
            new.path.as_deref().map(server::bind).transpose()
        });
        new.started = match bound {
            Ok(None) => None,
            Ok(Some((socket, session))) => {
                new.socket = socket;
                Some(Ok(session))
            }
            Err(e) => Some(Err(e.to_string())),
        };
        // Without a session nothing would hold back what runs here.
        let more = matches!(new.started, Some(Ok(_))).then(|| jobs::more(args));
        let (more, more_jobs) = more.unwrap_or_default();
        new.how.more_jobs = more_jobs;
        cargo.args(more.as_deref().unwrap_or(args));
        // In a kept folder Cargo starts at once, and the session beside it.
        if let Some(target) = new.socket.as_ref().and_then(|_| whole::empty_target(args)) {
            new.begin();
            let request = Request::of_cargo(args);
            if let (Some(path), Ok(request)) = (&new.path, request) {
                let _ = server::restore(path, request, target);
            }
        }
        new
    }
    /// While this command has one thread, as it forks.
    fn begin(&mut self) {
        // Closed here in any case: nobody may wait for a session that does not come.
        if let (Some(path), Some(socket)) = (&self.path, self.socket.take()) {
            if let Err(e) = server::start_for(path, &socket, self.how) {
                self.started = Some(Err(e.to_string()));
            }
        }
    }
    /// Cargo runs.
    pub(super) fn start(&mut self, cargo: u32) {
        self.begin();
        if let (Some(path), Some(Ok(_))) = (&self.path, &self.started) {
            server::started(path, cargo);
        }
    }
    pub(super) fn finish(mut self) {
        if let Some(started) = self.started.take() {
            server::finish(self.path.as_deref(), started);
        }
    }
}
impl Drop for Attached {
    /// Cargo did not start.
    fn drop(&mut self) {
        if let (Some(path), Some(_)) = (&self.path, &self.socket) {
            let _ = fs::remove_file(path);
        }
    }
}
/// Whether Cargo is asked to say more.
fn verbose(args: &[OsString]) -> bool {
    let mut own = args.iter().take_while(|a| *a != "--");
    own.any(|a| ["-v", "-vv", "--verbose"].iter().any(|v| a == v))
}
/// Give Cargo a session, and this program as its compiler wrapper unless it has one.
fn attach(cargo: &mut Command, args: &[OsString]) -> io::Result<Option<PathBuf>> {
    if crate::worker::off(env::var_os("KIRI").as_deref()) {
        return Ok(None);
    }
    if let Some(own) = own_wrapper(args) {
        eprintln!("kiri: this build has a compiler wrapper of its own ({own}). Kiri caches what that hands on to it.");
    } else {
        cargo.env("RUSTC_WRAPPER", env::current_exe()?);
    }
    let session = server::own()?;
    cargo.env(ENDPOINT, &session);
    let cwd = env::current_dir()?;
    if env::var_os("RUSTDOC").is_none() && setting("rustdoc", args, &cwd).is_none() {
        // Without it doctests compile as they do without Kiri.
        if let Ok(link) = doctest::link() {
            cargo.env("CARGO_BUILD_RUSTDOC", link);
        }
    }
    Ok(Some(session))
}

/// A compiler wrapper that the user or the project chose, unless it is this program.
pub(super) fn own_wrapper(args: &[OsString]) -> Option<String> {
    let cwd = env::current_dir().ok()?;
    let (wrapper, dir) = wrapper(args, &cwd)?;
    let ours = crate::worker::is_this(&wrapper, &dir, env::var_os("PATH").as_deref());
    (!wrapper.is_empty() && !ours).then(|| wrapper.to_string_lossy().into())
}
/// The wrapper that Cargo would take, and the directory that a relative path starts from.
/// The first source that has one counts, also if it is empty, which means none.
fn wrapper(args: &[OsString], cwd: &Path) -> Option<(OsString, PathBuf)> {
    let first = env::var_os("RUSTC_WRAPPER").map(|v| (v, cwd.to_owned()));
    first.or_else(|| setting("rustc-wrapper", args, cwd))
}
/// What Cargo would take for `build.KEY`, and the directory that a relative path starts from.
pub(super) fn setting(key: &str, args: &[OsString], cwd: &Path) -> Option<(OsString, PathBuf)> {
    let setting = |text: &str, dir: &Path| {
        let t = text.parse::<toml::Table>().ok()?;
        let v = match t.get("build")?.get(key)? {
            toml::Value::String(s) => s.clone(),
            toml::Value::Integer(n) => n.to_string(),
            _ => return None,
        };
        Some((v.into(), dir.to_owned()))
    };
    // Paths in a file start from the folder that has its folder, usually `.cargo`.
    let file = |p: PathBuf| {
        let dir = p.parent().and_then(Path::parent).unwrap_or(cwd);
        setting(&fs::read_to_string(&p).ok()?, dir)
    };
    // `--config` takes a setting or a file, and the last one counts.
    let own: Vec<_> = args
        .iter()
        .take_while(|a| *a != "--")
        .filter_map(|a| a.to_str())
        .collect();
    let given = || {
        (0..own.len()).rev().find_map(|i| {
            let v = match own[i].strip_prefix("--config=") {
                Some(v) => v,
                None if i > 0 && own[i - 1] == "--config" => own[i],
                None => return None,
            };
            file(cwd.join(v)).or_else(|| setting(v, cwd))
        })
    };
    let variable = || {
        let name = format!("CARGO_BUILD_{}", key.replace('-', "_").to_uppercase());
        Some((env::var_os(name)?, cwd.to_owned()))
    };
    let files = || {
        let home = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".cargo")));
        cwd.ancestors()
            .map(|d| d.join(".cargo"))
            .chain(home)
            .flat_map(|d| [d.join("config"), d.join("config.toml")])
            .find_map(file)
    };
    given().or_else(variable).or_else(files)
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
    let name = tool.as_encoded_bytes();
    // `kiri --config=a/file build` starts with an option.
    (name.contains(&b'/') && !name.starts_with(b"-"))
        || in_script
        || (tool == OsStr::new("rustc") && matches!(next, Some("-vV" | "-" | "--crate-name")))
}
