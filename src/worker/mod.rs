//! The compiler wrapper. See docs/architecture.md.
mod asked;
mod depinfo;
mod digest;
mod events;
pub mod executor;
mod files;
mod kinds;
pub mod limit;
mod linker;
mod native_tool;
mod pieces;
mod pipeline;
mod processor;
mod remote;
mod rustc;
mod sent;
pub mod services;
mod stage;
mod state;
mod store;
mod toolchain;
use executor::{background, local, propagate, Request, Run};
use kinds::{launcher, recognise, Kind};
use pipeline::Action;
use services::Services;
use std::{
    cell::RefCell,
    env,
    ffi::OsStr,
    future::Future,
    io::{self, Write},
    os::unix::process::CommandExt,
    path::Path,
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
    native_tool::requested().is_some()
        || remote::watch::requested().is_some()
        || launcher::launched().is_some()
}
/// Do what Cargo or a launcher started this process for, and return its exit code.
pub fn entry() -> io::Result<i32> {
    if let Some(args) = native_tool::requested() {
        return native_tool::run(&args);
    }
    if let Some(args) = remote::watch::requested() {
        return remote::watch::run(&args);
    }
    let mut request = Request::from_process()?;
    let services = Services::from_process();
    // Exactly like running the command.
    if off(request.var(SWITCH)) {
        return Err(request.command().exec());
    }
    let own = env::current_exe().unwrap_or_default();
    // A build script keeps it, for a Cargo that the script starts.
    if !request.script && request.var(WRAPPER).is_some_and(|p| Path::new(p) == own) {
        request.env.remove(OsStr::new(WRAPPER));
    }
    // Cargo's questions about the compiler are not worth a session's time.
    let asked = if request.script || request.args.iter().any(|a| a == "--out-dir") {
        crate::session::ask(&request)
    } else {
        None
    };
    let answer = match asked {
        Some(answer) => answer,
        None => {
            let mut alone = Alone::default();
            let served = serve(&services, &request, &mut alone)?;
            served.then_some(alone.0)
        }
    };
    match answer {
        Some(status) => propagate(status),
        None if launcher::program(&request).is_none() => Err(request.command().exec()),
        None => {
            let status = request.command().status()?;
            if status.success() {
                launcher::place(&services, &request);
            }
            propagate(status)
        }
    }
}

/// Who asked for a command: Cargo's process itself, or a session on its behalf.
pub trait Host {
    /// Run it now, as there is no result to restore.
    fn run(&mut self, request: &Request) -> io::Result<Run>;
    /// Ends when nobody waits for the command any more.
    fn gone(&self) -> impl Future<Output = ()>;
    /// Cargo may go on, after it has seen what is still `unsaid`.
    fn done(
        &mut self,
        status: ExitStatus,
        unsaid: Option<Streams>,
        restored: bool,
    ) -> io::Result<()>;
    /// Do this when Cargo no longer waits.
    fn later(&mut self, work: impl FnOnce());
}
/// Reuse the command's result. False: nothing was done, as its results are not reused.
pub fn serve(services: &Services, request: &Request, host: &mut impl Host) -> io::Result<bool> {
    match recognise(services, request) {
        // After a compile or a restore alike.
        Kind::Compile(action) => reuse(services, &*action, host, || {
            launcher::place(services, request)
        })?,
        Kind::Script(action) => reuse(services, &*action, host, || ())?,
        Kind::Other => return Ok(false),
    }
    Ok(true)
}
fn reuse<A: Action>(
    services: &Services,
    action: &A,
    host: &mut impl Host,
    then: impl FnOnce(),
) -> io::Result<()> {
    let host = RefCell::new(host);
    let elsewhere = || remote::run(services, action, host.borrow().gone());
    let done = pipeline::run(services, action, elsewhere, |r| host.borrow_mut().run(r))?;
    let host = host.into_inner();
    if done.status.success() {
        then();
    }
    host.done(done.status, done.unsaid, done.restored)?;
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
    /// This process ends with Cargo's interest in it.
    async fn gone(&self) {
        std::future::pending().await
    }
    fn done(&mut self, status: ExitStatus, unsaid: Option<Streams>, _: bool) -> io::Result<()> {
        self.0 = status;
        unsaid.map_or(Ok(()), |s| print(&s))
    }
    fn later(&mut self, work: impl FnOnce()) {
        background(work);
    }
}
pub fn print((out, err): &Streams) -> io::Result<()> {
    io::stderr().write_all(err)?;
    io::stdout().write_all(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command, thread};

    /// Cargo may start a program as soon as it is there, while the session starts tools
    /// for other commands. Those must not hold the program open for writing by then.
    #[test]
    fn a_restored_program_starts_beside_other_tools() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        fs::write(dir.join("main.rs"), "fn main() {}").unwrap();
        // The session asks a compiler that it does not know for its identity every time.
        let real = Command::new("rustc").args(["--print", "sysroot"]).output();
        let real = String::from_utf8(real.unwrap().stdout).unwrap();
        let rustc = dir.join("rustc");
        let text = format!("#!/bin/sh\nexec {}/bin/rustc \"$@\"\n", real.trim());
        fs::write(&rustc, text).unwrap();
        fs::set_permissions(&rustc, PermissionsExt::from_mode(0o755)).unwrap();
        let services = Services {
            digests: digest::Digests::new(Some(dir.clone())),
            stores: store::Stores::at(&dir.join("store")),
            events: events::Events::for_session(),
            needed: Default::default(),
        };
        let build = |out: &Path| {
            fs::create_dir_all(out).unwrap();
            let args = "--crate-name app --edition=2021 main.rs --crate-type bin \
                        --emit=dep-info,link -C debuginfo=0 --out-dir";
            let mut env: std::collections::BTreeMap<_, _> = env::vars_os().collect();
            // Not a build script: its launcher would be a copy of this large test.
            env.insert("CARGO_BIN_NAME".into(), "app".into());
            let request = Request {
                program: rustc.clone().into(),
                args: args
                    .split_whitespace()
                    .map(Into::into)
                    .chain([out.into()])
                    .collect(),
                cwd: dir.clone(),
                env,
                script: false,
                parent: std::process::id(),
                id: String::new(),
                watch: None,
                announced: false,
            };
            let mut host = Counting(0);
            assert!(serve(&services, &request, &mut host).unwrap());
            host.0
        };
        thread::scope(|s| {
            for n in 0..16 {
                let (out, build) = (dir.join(n.to_string()), &build);
                s.spawn(move || {
                    assert_eq!(build(&out), 1);
                    for _ in 0..40 {
                        fs::remove_dir_all(&out).unwrap();
                        assert_eq!(build(&out), 0, "not restored");
                        let run = Command::new(out.join("app")).status();
                        assert!(run.unwrap().success());
                    }
                });
            }
        });
    }
    /// How often the command ran.
    struct Counting(u32);
    impl Host for Counting {
        fn run(&mut self, request: &Request) -> io::Result<Run> {
            self.0 += 1;
            local(request)
        }
        async fn gone(&self) {
            std::future::pending().await
        }
        fn done(&mut self, status: ExitStatus, _: Option<Streams>, _: bool) -> io::Result<()> {
            assert!(status.success());
            Ok(())
        }
        fn later(&mut self, work: impl FnOnce()) {
            work();
        }
    }
}
