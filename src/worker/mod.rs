//! The compiler wrapper. See docs/architecture.md.
mod asked;
mod depinfo;
mod digest;
pub mod events;
pub mod executor;
mod files;
mod held;
mod kinds;
pub mod limit;
mod linker;
mod native_tool;
mod pieces;
mod pipeline;
mod places;
mod processor;
pub mod queue;
mod remote;
mod rustc;
mod sent;
pub mod services;
mod space;
mod stage;
pub mod state;
mod store;
mod toolchain;
use executor::{propagate, Request, Run};
use kinds::{launcher, recognise, Kind};
use pipeline::Action;
use services::Services;
use std::{
    cell::RefCell,
    env,
    ffi::OsStr,
    fs,
    future::Future,
    io::{self, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::Path,
    process::ExitStatus,
    sync::Arc,
};
pub use store::Streams;

/// `KIRI=off` turns Kiri off, down to the last compile.
const SWITCH: &str = "KIRI";
pub fn off(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v == "off")
}
const WRAPPER: &str = "RUSTC_WRAPPER";
/// Whether a process in `cwd` with this PATH starts this program as `wrapper`, by any name
/// or link. Both installed commands are this program.
pub fn is_this(wrapper: &OsStr, cwd: &Path, path: Option<&OsStr>) -> bool {
    let file = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let own = env::current_exe().and_then(fs::canonicalize);
    let given = toolchain::find(wrapper, cwd, path).ok();
    let (Ok(own), Some(given)) = (own, given.and_then(|p| file(&p))) else {
        return false;
    };
    let either = ["kiri", "cargo-kiri"].map(|n| own.with_file_name(n));
    let same = |p: &Path| file(p) == Some(given);
    same(&own) || either.iter().any(|p| same(p))
}

/// Started as a C tool, or in a build script's place.
pub fn is_tool() -> bool {
    native_tool::requested().is_some()
        || remote::watched().is_some()
        || launcher::launched().is_some()
}
/// Do what Cargo or a launcher started this process for, and return its exit code.
pub fn entry() -> io::Result<i32> {
    if let Some(args) = native_tool::requested() {
        return native_tool::run(&args);
    }
    #[cfg(target_os = "linux")]
    if let Some(args) = remote::watched() {
        return remote::watch::run(&args);
    }
    let mut request = Request::from_process()?;
    // Exactly like running the command.
    if off(request.var(SWITCH)) {
        return Err(request.command().exec());
    }
    let ours = |w| is_this(w, &request.cwd, request.var("PATH"));
    // A build script keeps it, for a Cargo that the script starts.
    if !request.script && request.var(WRAPPER).is_some_and(ours) {
        request.env.remove(OsStr::new(WRAPPER));
    }
    // Cargo's questions about the compiler are not worth a session's time.
    let compiles = request.script || request.operand("--out-dir").is_some();
    match compiles.then(|| crate::session::ask(&request)).flatten() {
        Some(status) => propagate(status),
        None => Err(request.command().exec()),
    }
}

/// Who asked for a command.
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
}
/// Reuse the command's result. False: nothing was done, as its results are not reused.
pub fn serve(
    services: &'static Services,
    request: Request,
    host: &mut impl Host,
) -> io::Result<bool> {
    let request = &Arc::new(request);
    match recognise(services, request) {
        // After a compile or a restore alike.
        Kind::Compile(action) => reuse(services, action, host, || {
            launcher::place(services, request)
        })?,
        Kind::Script(action) => reuse(services, action, host, || ())?,
        Kind::Other if launcher::program(request).is_some() => {
            let status = host.run(request)?.status;
            if status.success() {
                launcher::place(services, request);
            }
            host.done(status, None, false)?;
        }
        Kind::Other => return Ok(false),
    }
    Ok(true)
}
fn reuse<A: Action>(
    services: &'static Services,
    action: Arc<A>,
    host: &mut impl Host,
    then: impl FnOnce(),
) -> io::Result<()> {
    let host = RefCell::new(host);
    let elsewhere = || remote::run(services, &*action, host.borrow().gone());
    let done = pipeline::run(services, Arc::clone(&action), elsewhere, |r| {
        host.borrow_mut().run(r)
    })?;
    let host = host.into_inner();
    if done.status.success() {
        then();
    }
    host.done(done.status, done.unsaid, done.restored)?;
    if let Some(upload) = done.upload {
        upload.publish();
    }
    Ok(())
}
pub fn print((out, err): &Streams) -> io::Result<()> {
    io::stderr().write_all(err)?;
    io::stdout().write_all(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use executor::local;
    use std::{os::unix::fs::PermissionsExt, process::Command, thread, time::Duration};

    /// Everything below a folder of its own.
    fn services(dir: &Path) -> &'static Services {
        let services: &'static Services = Box::leak(Box::new(Services {
            digests: digest::Digests::new(Some(dir.into())),
            stores: store::Stores::at(&format!("file://{}/store", dir.display())),
            events: events::Events::from_env(),
            queue: Default::default(),
            used: Default::default(),
            space: space::Space::new(dir).unwrap(),
            needed: Default::default(),
        }));
        services.queue.start();
        services.queue.pace(queue::Pace::Full);
        services
    }
    fn request(rustc: &Path, args: &str, cwd: &Path) -> Request {
        let mut env: std::collections::BTreeMap<_, _> = env::vars_os().collect();
        // Not a build script: its launcher would be a copy of this large test.
        env.insert("CARGO_BIN_NAME".into(), "app".into());
        Request {
            program: rustc.into(),
            args: args.split_whitespace().map(Into::into).collect(),
            cwd: cwd.into(),
            env,
            script: false,
            id: String::new(),
            watch: None,
            announced: false,
        }
    }
    /// Counts how often the command ran.
    struct Counting<F>(u32, F);
    impl<F: FnMut()> Host for Counting<F> {
        fn run(&mut self, request: &Request) -> io::Result<Run> {
            self.0 += 1;
            local(request)
        }
        async fn gone(&self) {
            std::future::pending().await
        }
        /// Cargo may go on, and so may whoever started it.
        fn done(&mut self, status: ExitStatus, _: Option<Streams>, _: bool) -> io::Result<()> {
            assert!(status.success());
            self.1();
            Ok(())
        }
    }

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
        let services = services(&dir);
        let build = |out: &Path| {
            fs::create_dir_all(out).unwrap();
            let args = "--crate-name app --edition=2021 main.rs --crate-type bin \
                        --emit=dep-info,link -C debuginfo=0 --out-dir";
            let args = format!("{args} {}", out.display());
            let mut host = Counting(0, || ());
            assert!(serve(services, request(&rustc, &args, &dir), &mut host).unwrap());
            host.0
        };
        thread::scope(|s| {
            for n in 0..16 {
                let (out, build) = (dir.join(n.to_string()), &build);
                s.spawn(move || {
                    assert_eq!(build(&out), 1);
                    assert!(services.queue.wait(Duration::from_secs(60)));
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
    /// A test may delete the target folder, and the next build replace a library, as soon as
    /// Cargo has ended.
    #[test]
    fn a_library_can_go_when_its_user_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (services, library) = (services(&dir), dir.join("liblow.rlib"));
        fs::write(dir.join("low.rs"), "pub const N: u32 = 1;").unwrap();
        let main = "fn main() { std::process::exit(low::N as i32) }";
        fs::write(dir.join("main.rs"), main).unwrap();
        let here = format!("--edition=2021 -C debuginfo=0 --out-dir {}", dir.display());
        let low = format!("--crate-name low low.rs --crate-type lib --emit=dep-info,link {here}");
        let app = format!(
            "--crate-name app main.rs --crate-type bin --emit=dep-info,link {here} \
             --extern low={} -L dependency={}",
            library.display(),
            dir.display()
        );
        let built = |args: &str, then: &mut dyn FnMut()| {
            let request = request(Path::new("rustc"), args, &dir);
            let mut host = Counting(0, then);
            assert!(serve(services, request, &mut host).unwrap());
            assert!(services.queue.wait(Duration::from_secs(60)));
            host.0
        };
        let program = || Command::new(dir.join("app")).status().unwrap().code();
        let edit = |more: &str| fs::write(dir.join("main.rs"), format!("{main} {more}")).unwrap();
        let kept = dir.join("kept");
        assert_eq!(built(&low, &mut || ()), 1);
        fs::copy(&library, &kept).unwrap();
        let back = || {
            fs::copy(&kept, &library).unwrap();
        };

        let gone = &mut || fs::remove_file(&library).unwrap();
        assert_eq!(built(&app, gone), 1);
        assert_eq!(built(&low, &mut || ()), 0);
        assert_eq!(built(&app, &mut || ()), 0, "deleted");

        // Another library with the same name.
        edit("// 1");
        fs::write(dir.join("low.rs"), "pub const N: u32 = 2;").unwrap();
        let replace = &mut || {
            fs::remove_file(&library).unwrap();
            assert!(local(&request(Path::new("rustc"), &low, &dir))
                .unwrap()
                .status
                .success());
        };
        assert_eq!(built(&app, replace), 1);
        assert_eq!(program(), Some(1));
        assert_eq!(built(&app, &mut || ()), 1, "replaced");
        assert_eq!(program(), Some(2));
        back();
        assert_eq!(built(&app, &mut || ()), 0, "the first one again");
        assert_eq!(program(), Some(1));

        // Nobody knows what this one contains.
        edit("// 2");
        let link = &mut || fs::hard_link(&library, dir.join("other")).unwrap();
        assert_eq!(built(&app, link), 1);
        assert_eq!(built(&app, &mut || ()), 0, "linked");
        edit("// 3");
        fs::remove_file(dir.join("other")).unwrap();
        back();
        assert_eq!(built(&app, gone), 1);
        back();
        assert_eq!(
            built(&app, &mut || ()),
            1,
            "it could have been written before"
        );
        assert_eq!(built(&app, &mut || ()), 0);
    }
}
