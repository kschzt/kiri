//! Help, version and unknown commands, answered before anything is built.
use std::{io::Write, process::ExitCode};

const COMMANDS: &[&str] = if cfg!(target_os = "linux") {
    &[
        "local", "explain", "compare", "sdk", "enable", "status", "disable",
    ]
} else {
    &["local"]
};

const INTRO: &str = "\
Kiri runs Rust builds through Cargo.

Usage: kiri <command> [arguments]
       cargo kiri <command> [arguments]

Commands on this platform:
";

const CARGO: &str = "  \
  build, check, test [Cargo arguments]
      Run that Cargo command with your arguments. Kiri does not save or restore
      compiled code here; Cargo's own target directory works as usual.
";

const RUNNER: &str = "      \
      On an ARM64 runner configured for Kiri's shared cache, they use that cache.
  explain build|check|test [arguments]
      Configured runners only: also say why the cache did or did not help.
  compare
      Configured runners only: time one download chosen by the operator.
  sdk doctor|lock|build|verify|checkout-...
      Prepare the fixed toolchain image for such a runner (ARM64).
";

const LOCAL: &str = "  \
  local DIR build|check|test [flags]
      Run Cargo offline with a target directory kept inside DIR, an absolute path
      to a private directory (mode 0700) outside the project. Running it again
      without edits compiles nothing; tests still run. This works for a single
      package without dependencies or a build script. Others build from scratch.
";

const OWNED: &str = "  \
  local --cargo-owned DIR build|check|test [flags]
      The same, but keeps one target directory across source edits. Needs a
      Cargo.lock and Rust 1.100.1 first on PATH.
";

const OPTIONS: &str = "
Options:
  -h, --help       Show this help (`kiri test --help` shows Cargo's)
  -V, --version    Show the version

Guide: https://github.com/kschzt/kiri#readme
";

fn help() -> String {
    let mut text = INTRO.to_owned();
    if cfg!(unix) {
        text += CARGO;
    }
    if cfg!(target_os = "linux") {
        text += RUNNER;
    }
    text += LOCAL;
    if crate::checkout::CARGO_OWNED {
        text += OWNED;
    }
    text + OPTIONS
}

/// `None` means there is a command to run. Only the words before `--` are Kiri's.
pub(super) fn answer(args: &[String]) -> Option<ExitCode> {
    let text = match args.first().map(String::as_str) {
        None => {
            eprint!("{}", help());
            return Some(ExitCode::from(2));
        }
        Some("help" | "-h" | "--help") => help(),
        Some("-V" | "--version") => concat!("kiri ", env!("CARGO_PKG_VERSION"), "\n").to_owned(),
        Some("build" | "check" | "test") if cfg!(unix) => return None,
        Some(op) if COMMANDS.contains(&op) => {
            let mut own = args.iter().take_while(|a| *a != "--");
            if !own.any(|a| a == "-h" || a == "--help") {
                return None;
            }
            help()
        }
        Some(op) => {
            eprintln!("kiri: `{op}` is not a Kiri command on this platform. Run `cargo kiri --help` for the list.");
            return Some(ExitCode::from(2));
        }
    };
    // A closed pipe (`kiri --help | head -1`) is not an error.
    let _ = std::io::stdout().write_all(text.as_bytes());
    Some(ExitCode::SUCCESS)
}
