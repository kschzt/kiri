//! The compiler wrapper. See docs/architecture.md.
mod depinfo;
mod digest;
mod events;
mod executor;
mod files;
mod kinds;
mod linker;
mod native_tool;
mod pipeline;
mod rustc;
mod services;
mod stage;
mod state;
mod store;
mod toolchain;
use executor::{background, local, propagate, Request};
use kinds::{harness, launcher, recognise, Kind};
use pipeline::Action;
use services::Services;
use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
    os::unix::process::CommandExt,
    path::Path,
};

const MODE: &str = "KIRI_RUNNER_MODE";
const WRAPPER: &str = "RUSTC_WRAPPER";

/// Do what Cargo or a launcher started this process for, and return its exit code.
pub fn entry() -> io::Result<i32> {
    if let Some(args) = native_tool::requested() {
        return native_tool::run(&args);
    }
    let mut request = Request::from_process()?;
    let services = Services::from_process();
    // The kill switch: `off` must behave exactly like running rustc. So does a value
    // we do not know, which may be a misspelt `off`.
    let mode = request.var(MODE).unwrap_or("combined".as_ref());
    if mode != "combined" {
        if mode != "off" && !mode.is_empty() {
            let reason = "unknown KIRI_RUNNER_MODE; running plain rustc";
            services.events.say(&request, reason);
        }
        return Err(request.command().exec());
    }
    let own = env::current_exe().unwrap_or_default();
    if request.var(WRAPPER).is_some_and(|p| Path::new(p) == own) {
        request.env.remove(OsStr::new(WRAPPER));
    }
    // After a compile or a restore alike.
    let place = || launcher::place(&services, &request);
    match recognise(&services, &request) {
        Kind::Compile(action) => reuse(&services, &*action, place),
        Kind::Script(action) => reuse(&services, &action, || ()),
        Kind::Harness(depfile) => harness::compile(&services, &request, &depfile),
        Kind::Other if launcher::program(&request).is_none() => Err(request.command().exec()),
        Kind::Other => {
            let status = request.command().status()?;
            if status.success() {
                place();
            }
            propagate(status)
        }
    }
}
/// Run the pipeline in this process, which serves only this command.
fn reuse<A: Action>(services: &Services, action: &A, then: impl FnOnce()) -> io::Result<i32> {
    let done = pipeline::run(services, action, local)?;
    if let Some((out, err)) = done.restored {
        io::stderr().write_all(&err)?;
        io::stdout().write_all(&out)?;
    }
    if done.status.success() {
        then();
    }
    if let Some(upload) = done.upload {
        background(|| upload.publish());
    }
    propagate(done.status)
}
