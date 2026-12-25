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
  kiri finish
      Wait until all results of the builds before it are stored, and tell what was
      lost. For CI with KIRI_SAVE=later, where a build doesn't wait for that.
";

#[cfg(unix)]
fn store() -> String {
    use crate::worker::limit::{store, LIMIT};
    let place = store().map_or("your cache folder".into(), |p| p.display().to_string());
    format!(
        "
  With -v Kiri also tells why each crate was compiled: which input changed.

  Kiri keeps results on this computer, without any setting: at most {} GB, in
      {place}
  KIRI_STORE_URL adds a shared store: grpc://host:port, grpcs://host:port
  (encrypted), reapi+unix:///a/socket or file:///a/directory.
  KIRI_REMOTE=on compiles on the workers of that address, on Linux, and more at
  once than this computer has processors. -j sets another number.
  KIRI=off runs plain Cargo.
",
        LIMIT / 1_000_000_000
    )
}
#[cfg(not(unix))]
fn store() -> String {
    "      The cache works on Linux and macOS for now. Here this is plain Cargo.
"
    .into()
}

const OPTIONS: &str = "
Options:
  -h, --help       Show this help (`kiri test --help` shows Cargo's)
  -V, --version    Show the version

Guide: https://github.com/kschzt/kiri#readme
";

fn help() -> String {
    [INTRO, CARGO, &store(), OPTIONS].concat()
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
