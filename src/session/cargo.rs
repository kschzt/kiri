//! `kiri <Cargo command>`: start a session, run Cargo as a child with the terminal
//! untouched, and end the way Cargo ended.
use super::signals;
#[cfg(target_os = "linux")]
use super::{server::Session, wire::ENDPOINT};
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use std::{env, ffi::OsStr, fs, path::PathBuf};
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
#[cfg(target_os = "linux")]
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
    tool.as_encoded_bytes().contains(&b'/')
        || in_script
        || (tool == OsStr::new("rustc") && matches!(next, Some("-vV" | "-" | "--crate-name")))
}
