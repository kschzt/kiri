//! `kiri <Cargo command>`: run Cargo as a child with the terminal untouched, and end the way
//! Cargo ended. The session starts beside it.
use super::{signals::Cancelled, Attached};
use anyhow::{Context, Result};
use std::{
    ffi::OsString,
    process::{Command, ExitStatus},
};

pub(super) fn run(args: &[OsString]) -> Result<ExitStatus> {
    let mut cargo = Command::new("cargo");
    cargo.args(args);
    let mut session = Attached::new(&mut cargo, args);
    // Cargo stays in our process group: the terminal's Ctrl-C and Ctrl-Z reach it,
    // and a program started by `kiri run` can read from the terminal.
    let mut child = cargo.spawn().context(
        "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
    )?;
    session.start(child.id());
    let cancelled = Cancelled::watch(child.id())?;
    let status = child.wait()?;
    if !cancelled.finish() {
        session.finish();
    }
    Ok(status)
}
