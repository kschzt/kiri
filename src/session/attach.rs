//! The session that a Cargo run has, and which commands are for it.
use super::{server, signals, wire::ENDPOINT};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
};

/// The session of this command, if it has one.
pub(super) struct Attached {
    /// Where it listens.
    path: Option<PathBuf>,
    /// The one that this command started, also when its name is gone.
    started: Option<UnixStream>,
}
impl Attached {
    pub(super) fn new(cargo: &mut Command, args: &[OsString]) -> Self {
        signals::end_together(cargo);
        let (path, started) = (attach(cargo, args), None);
        Self { path, started }
    }
    /// Cargo runs. While this command has one thread, as it forks.
    pub(super) fn start(&mut self, cargo: u32) {
        let path = self.path.as_deref();
        self.started = path.and_then(|p| server::start_for(cargo, p));
    }
    pub(super) fn finish(self) {
        if let Some(path) = self.path {
            server::finish(&path, self.started);
        }
    }
}
/// Give Cargo a session, and this program as its compiler wrapper unless it has one.
fn attach(cargo: &mut Command, args: &[OsString]) -> Option<PathBuf> {
    if crate::worker::off(env::var_os("KIRI").as_deref()) {
        return None;
    }
    if let Some(own) = own_wrapper(args) {
        eprintln!("kiri: this build has a compiler wrapper of its own ({own}). Kiri caches what that hands on to it.");
    } else {
        cargo.env("RUSTC_WRAPPER", env::current_exe().ok()?);
    }
    let session = server::own()?;
    cargo.env(ENDPOINT, &session);
    Some(session)
}

/// A compiler wrapper that the user or the project chose, unless it is this program.
fn own_wrapper(args: &[OsString]) -> Option<String> {
    let cwd = env::current_dir().ok()?;
    let (wrapper, dir) = wrapper(args, &cwd)?;
    let ours = crate::worker::is_this(&wrapper, &dir, env::var_os("PATH").as_deref());
    (!wrapper.is_empty() && !ours).then(|| wrapper.to_string_lossy().into())
}
/// The wrapper that Cargo would take, and the directory that a relative path starts from.
/// The first source that has one counts, also if it is empty, which means none.
fn wrapper(args: &[OsString], cwd: &Path) -> Option<(OsString, PathBuf)> {
    let variable = |k| Some((env::var_os(k)?, cwd.to_owned()));
    let setting = |text: &str, dir: &Path| {
        let t = text.parse::<toml::Table>().ok()?;
        let v = t.get("build")?.get("rustc-wrapper")?.as_str()?;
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
    variable("RUSTC_WRAPPER")
        .or_else(given)
        .or_else(|| variable("CARGO_BUILD_RUSTC_WRAPPER"))
        .or_else(files)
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
