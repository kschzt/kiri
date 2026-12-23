//! Help and version, answered before anything is built.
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

const STORE: &str = if cfg!(target_os = "linux") {
    "      Set KIRI_STORE_URL to a shared store, or to file:///a/directory, and the
      results of compiles are restored from there and saved there.
"
} else {
    "      The cache works on Linux only for now. Here this is plain Cargo.
"
};

const OPTIONS: &str = "
Options:
  -h, --help       Show this help (`kiri test --help` shows Cargo's)
  -V, --version    Show the version

Guide: https://github.com/kschzt/kiri#readme
";

fn help() -> String {
    [INTRO, CARGO, STORE, OPTIONS].concat()
}

/// `None` means that there is a command for Cargo.
pub(super) fn answer(args: &[OsString]) -> Option<ExitCode> {
    let text = match args.first().map(|a| a.to_string_lossy()).as_deref() {
        None => {
            eprint!("{}", help());
            return Some(ExitCode::from(2));
        }
        Some("help" | "-h" | "--help") => help(),
        Some("-V" | "--version") => concat!("kiri ", env!("CARGO_PKG_VERSION"), "\n").to_owned(),
        Some(_) => return None,
    };
    // A closed pipe (`kiri --help | head -1`) is not an error.
    let _ = std::io::stdout().write_all(text.as_bytes());
    Some(ExitCode::SUCCESS)
}
