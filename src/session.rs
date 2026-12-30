//! The `kiri` command, also installed as `cargo-kiri`. Cargo starts the same program
//! for each compile, and a build script's launcher starts it for each run.
use anyhow::Result;
use std::{
    ffi::OsString,
    process::{ExitCode, ExitStatus},
};

#[cfg(unix)]
mod attach;
mod cargo;
mod help;
#[cfg(unix)]
mod jobs;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod signals;
#[cfg(windows)]
#[path = "session/console.rs"]
mod signals;
#[cfg(unix)]
mod turns;
#[cfg(unix)]
mod whole;
#[cfg(unix)]
mod wire;
#[cfg(unix)]
use attach::Attached;
#[cfg(windows)]
use signals::Attached;
#[cfg(unix)]
pub(crate) use wire::{announce, ask, rustdoc};

fn finish(result: Result<ExitStatus>) -> ExitCode {
    match result {
        // Cargo has already explained its own failure.
        Ok(status) => {
            #[cfg(unix)]
            if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
                // As Cargo did.
                signals::end_by(sig);
            }
            ExitCode::from(status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1)))
        }
        Err(error) => {
            eprintln!("kiri: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Started by Cargo, by a launcher or as a C tool, rather than by a person.
#[cfg(unix)]
fn started_as_tool(args: &[OsString]) -> Option<ExitCode> {
    if !attach::is_compile(args) && !crate::worker::is_tool() {
        return None;
    }
    Some(match crate::worker::entry() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("kiri: {error}");
            ExitCode::FAILURE
        }
    })
}

pub fn run() -> ExitCode {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    if let Some(code) = started_as_tool(&args) {
        return code;
    }
    // Cargo runs `cargo kiri test` as `cargo-kiri kiri test`.
    if args.first().is_some_and(|s| s == "kiri") {
        args.remove(0);
    }
    if let Some(code) = help::answer(&args) {
        return code;
    }
    if args.iter().eq(["finish"]) {
        // What is lost is compiled again some day. That is no failure.
        #[cfg(unix)]
        if server::finish_all(None) > 0 {
            server::tell("a build still runs, and its results are not waited for");
        }
        return ExitCode::SUCCESS;
    }
    finish(cargo::run(&args))
}
