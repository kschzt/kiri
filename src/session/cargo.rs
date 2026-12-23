//! `kiri <Cargo command>`: start a session, run Cargo as a child with the terminal
//! untouched, and end the way Cargo ended.
use super::signals;
#[cfg(target_os = "linux")]
use super::{server::Session, wire::ENDPOINT};
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};
use std::{
    ffi::OsString,
    process::{Command, ExitStatus},
};

pub(super) fn run(args: &[OsString]) -> Result<ExitStatus> {
    let mut cargo = Command::new("cargo");
    cargo.args(args);
    #[cfg(target_os = "linux")]
    let session = attach(&mut cargo, args);
    #[cfg(target_os = "linux")]
    signals::end_together(&mut cargo);
    // Cargo stays in our process group: the terminal's Ctrl-C and Ctrl-Z reach it,
    // and a program started by `kiri run` can read from the terminal.
    let mut child = cargo.spawn().context(
        "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
    )?;
    let cancelled = signals::Cancelled::watch(child.id())?;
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
    if let Some(own) = own_wrapper(args) {
        eprintln!("kiri: this build already has a compiler wrapper ({own}), so Kiri leaves the compiling to it.");
        return None;
    }
    cargo.env("RUSTC_WRAPPER", env::current_exe().ok()?);
    let session = Session::start().ok()?;
    cargo.env(ENDPOINT, session.endpoint());
    Some(session)
}

/// A compiler wrapper that the user or the project chose, unless it is this program.
#[cfg(target_os = "linux")]
fn own_wrapper(args: &[OsString]) -> Option<String> {
    let cwd = env::current_dir().ok()?;
    let (wrapper, dir) = wrapper(args, &cwd)?;
    let ours = crate::worker::is_this(&wrapper, &dir, env::var_os("PATH").as_deref());
    (!wrapper.is_empty() && !ours).then(|| wrapper.to_string_lossy().into())
}
/// The wrapper that Cargo would take, and the directory that a relative path starts from.
/// The first source that has one counts, also if it is empty, which means none.
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
