//! Help, version and unknown commands, answered before anything is built.
use std::{ffi::OsString, io::Write, process::ExitCode};

const INTRO: &str = "\
Kiri makes any Rust project build faster, with or without RBE.

Usage: kiri <command> [arguments]
";

const CARGO: &str = "
  kiri build, kiri test, kiri run, kiri clippy, ...
      Any Cargo command, with Cargo's own arguments and output. `cargo kiri build`
      does the same.
";

const STORE: &str = "      Set KIRI_STORE_URL to a shared store, or to file:///a/directory, and the
      results of compiles are restored from there and saved there.
";

const LOCAL: &str = "
  kiri local DIR build|check|test [flags]
      Run Cargo offline with a target directory kept inside DIR, an absolute path
      to a directory outside the project, created if missing. Running it again
      without edits compiles nothing; tests still run. This works for a single
      package without dependencies or a build script. Others build from scratch.
";

const OWNED: &str = "
  kiri local --cargo-owned DIR build|check|test [flags]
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
        text += STORE;
    }
    text += LOCAL;
    if crate::checkout::CARGO_OWNED {
        text += OWNED;
    }
    text + OPTIONS
}

/// `None` means there is a command to run. Only the words before `--` are Kiri's.
pub(super) fn answer(args: &[OsString]) -> Option<ExitCode> {
    let text = match args.first().map(|a| a.to_string_lossy()).as_deref() {
        None => {
            eprint!("{}", help());
            return Some(ExitCode::from(2));
        }
        Some("help" | "-h" | "--help") => help(),
        Some("-V" | "--version") => concat!("kiri ", env!("CARGO_PKG_VERSION"), "\n").to_owned(),
        Some("local") => {
            let mut own = args.iter().take_while(|a| *a != "--");
            if !own.any(|a| a == "-h" || a == "--help") {
                return None;
            }
            help()
        }
        Some(_) if cfg!(unix) => return None,
        Some(op) => {
            eprintln!("kiri: `{op}` is not a Kiri command on this platform. Run `kiri --help` for the list.");
            return Some(ExitCode::from(2));
        }
    };
    // A closed pipe (`kiri --help | head -1`) is not an error.
    let _ = std::io::stdout().write_all(text.as_bytes());
    Some(ExitCode::SUCCESS)
}
