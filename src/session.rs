//! The `kiri` command, also installed as `cargo-kiri`. Cargo starts the same program
//! for each compile, and a build script's launcher starts it for each run.
use anyhow::Result;
use std::{
    ffi::OsString,
    process::{ExitCode, ExitStatus},
};

#[cfg(unix)]
mod cargo;
mod help;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
mod wire;
#[cfg(target_os = "linux")]
pub(crate) use wire::ask;

fn finish(result: Result<ExitStatus>) -> ExitCode {
    match result {
        // Cargo has already explained its own failure.
        Ok(status) => {
            #[cfg(unix)]
            if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
                // End by the same signal, as Cargo did.
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::raise(sig);
                }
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
#[cfg(target_os = "linux")]
fn started_as_tool(args: &[OsString]) -> Option<ExitCode> {
    if !cargo::is_compile(args) && !crate::worker::is_tool() {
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
    #[cfg(target_os = "linux")]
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
    #[cfg(unix)]
    if args[0] != "local" {
        return finish(cargo::run(&args));
    }
    let args: Result<Vec<_>, _> = args.into_iter().skip(1).map(|a| a.into_string()).collect();
    match args {
        Ok(args) => finish(local(&args)),
        Err(_) => {
            eprintln!("kiri: an argument is not valid UTF-8. Rename it, or run Cargo directly.");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn local(args: &[String]) -> Result<ExitStatus> {
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => term.recv().await,
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        biased;
        _ = term => anyhow::bail!("cancelled"),
        _ = tokio::signal::ctrl_c() => anyhow::bail!("cancelled"),
        result = crate::checkout::run(args) => result,
    }
}
