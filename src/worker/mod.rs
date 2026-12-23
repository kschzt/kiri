//! The compiler wrapper. See docs/architecture.md.
mod depinfo;
mod digest;
mod events;
pub mod executor;
mod files;
mod kinds;
pub mod limit;
mod linker;
mod native_tool;
mod pipeline;
mod rustc;
pub mod services;
mod stage;
mod state;
mod store;
mod toolchain;
use executor::{background, local, propagate, Request, Run};
use kinds::{harness, launcher, recognise, Kind};
use pipeline::Action;
use serde::{Deserialize, Serialize};
use services::Services;
use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::ExitStatus,
};
pub use store::Streams;

/// `KIRI=off` turns Kiri off, down to the last compile.
const SWITCH: &str = "KIRI";
pub fn off(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v == "off")
}
const WRAPPER: &str = "RUSTC_WRAPPER";

/// Started as a C tool, or in a build script's place.
pub fn is_tool() -> bool {
    native_tool::requested().is_some() || launcher::launched().is_some()
}
/// Do what Cargo or a launcher started this process for, and return its exit code.
pub fn entry() -> io::Result<i32> {
    if let Some(args) = native_tool::requested() {
        return native_tool::run(&args);
    }
    let mut request = Request::from_process()?;
    let services = Services::from_process();
    // Exactly like running the command.
    if off(request.var(SWITCH)) {
        return Err(request.command().exec());
    }
    let own = env::current_exe().unwrap_or_default();
    if request.var(WRAPPER).is_some_and(|p| Path::new(p) == own) {
        request.env.remove(OsStr::new(WRAPPER));
    }
    let mut rest = None;
    // Cargo's questions about the compiler are not worth a session's time.
    if request.script || request.args.iter().any(|a| a == "--out-dir") {
        match crate::session::ask(&request) {
            Some(Answer::Done(status)) => return propagate(status),
            Some(Answer::Rest(kind)) => rest = Some(kind),
            None => {}
        }
    }
    let mut alone = Alone::default();
    let rest = match rest {
        Some(rest) => Some(rest),
        None => serve(&services, &request, &mut alone)?,
    };
    match rest {
        None => propagate(alone.0),
        Some(Rest::Harness(depfile)) => harness::compile(&services, &request, &depfile),
        Some(Rest::Other) if launcher::program(&request).is_none() => Err(request.command().exec()),
        Some(Rest::Other) => {
            let status = request.command().status()?;
            if status.success() {
                launcher::place(&services, &request);
            }
            propagate(status)
        }
    }
}

/// What a session made of a command.
pub enum Answer {
    Done(ExitStatus),
    Rest(Rest),
}
/// Commands that are not reused. The process that Cargo started runs them.
#[derive(Serialize, Deserialize)]
pub enum Rest {
    Harness(PathBuf),
    Other,
}
/// Who asked for a command: Cargo's process itself, or a session on its behalf.
pub trait Host {
    /// Run it now, as there is no result to restore.
    fn run(&mut self, request: &Request) -> io::Result<Run>;
    /// Cargo may go on. A command that ran has already printed its output.
    fn done(&mut self, status: ExitStatus, restored: Option<Streams>) -> io::Result<()>;
    /// Do this when Cargo no longer waits.
    fn later(&mut self, work: impl FnOnce());
}
/// Reuse the command's result, or say what else it is.
pub fn serve(
    services: &Services,
    request: &Request,
    host: &mut impl Host,
) -> io::Result<Option<Rest>> {
    match recognise(services, request) {
        // After a compile or a restore alike.
        Kind::Compile(action) => reuse(services, &*action, host, || {
            launcher::place(services, request)
        })?,
        Kind::Script(action) => reuse(services, &action, host, || ())?,
        Kind::Harness(depfile) => return Ok(Some(Rest::Harness(depfile))),
        Kind::Other => return Ok(Some(Rest::Other)),
    }
    Ok(None)
}
fn reuse<A: Action>(
    services: &Services,
    action: &A,
    host: &mut impl Host,
    then: impl FnOnce(),
) -> io::Result<()> {
    let done = pipeline::run(services, action, |r| host.run(r))?;
    if done.status.success() {
        then();
    }
    host.done(done.status, done.restored)?;
    if let Some(upload) = done.upload {
        host.later(|| upload.publish());
    }
    Ok(())
}
/// This process serves only this command.
#[derive(Default)]
struct Alone(ExitStatus);
impl Host for Alone {
    fn run(&mut self, request: &Request) -> io::Result<Run> {
        local(request)
    }
    fn done(&mut self, status: ExitStatus, restored: Option<Streams>) -> io::Result<()> {
        self.0 = status;
        restored.map_or(Ok(()), |s| print(&s))
    }
    fn later(&mut self, work: impl FnOnce()) {
        background(work);
    }
}
pub fn print((out, err): &Streams) -> io::Result<()> {
    io::stderr().write_all(err)?;
    io::stdout().write_all(out)
}
