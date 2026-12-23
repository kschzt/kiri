//! The `kiri` and `cargo-kiri` commands.
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
#[cfg(unix)]
use std::process::Command;
use std::process::{ExitCode, ExitStatus};

mod help;

#[cfg(unix)]
fn cargo(args: &[String]) -> Result<ExitStatus> {
    use std::os::unix::process::CommandExt;
    Err(Command::new("cargo").args(args).exec())
        .context("could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH")
}

/// Cargo has already explained its own failure, so only pass on its status.
fn finish(result: Result<ExitStatus>) -> ExitCode {
    match result {
        Ok(status) => ExitCode::from(status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1))),
        Err(error) => {
            eprintln!("kiri: {error:#}");
            ExitCode::FAILURE
        }
    }
}

pub fn run() -> ExitCode {
    let args: Result<Vec<_>, _> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect();
    let Ok(mut args) = args else {
        eprintln!("kiri: an argument is not valid UTF-8. Rename it, or run Cargo directly.");
        return ExitCode::FAILURE;
    };
    // Cargo runs `cargo kiri test` as `cargo-kiri kiri test`.
    if args.first().is_some_and(|s| s == "kiri") {
        args.remove(0);
    }
    if let Some(code) = help::answer(&args) {
        return code;
    }
    if std::env::var_os("KIRI_STORE_URL").is_some_and(|v| !v.is_empty()) {
        eprintln!("kiri: KIRI_STORE_URL is set, but this command does not use it. Nothing is restored from or saved to that store, unless a compiler wrapper you configured does so.");
    }
    #[cfg(unix)]
    if args[0] != "local" {
        return finish(cargo(&args));
    }
    finish(local(&args[1..]))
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
