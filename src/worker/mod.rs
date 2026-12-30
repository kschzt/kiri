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
mod outside;
mod pieces;
mod pipeline;
mod places;
mod processor;
pub mod queue;
pub mod remote;
mod rustc;
mod rustup;
mod sent;
pub mod services;
mod space;
mod stage;
pub mod state;
mod store;
pub mod toolchain;
mod why;
use executor::{propagate, Request, Run};
pub use kinds::{doctest, whole};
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
        || remote::is_on_worker()
        || launcher::launched().is_some()
        || doctest::is_rustdoc()
        || doctest::compiler().is_some()
}
/// Do what Cargo or a launcher started this process for, and return its exit code.
pub fn entry() -> io::Result<i32> {
    if let Some(args) = native_tool::requested() {
        return native_tool::run(&args);
    }
    if remote::is_on_worker() {
        return remote::on_worker();
    }
    let mut request = Request::from_process()?;
    doctest::hide(&mut request);
    if doctest::is_rustdoc() {
        return Err(doctest::become_rustdoc(request));
    }
    // Exactly like running the command.
    if off(request.var(SWITCH)) {
        return Err(request.command().exec());
    }
    let ours = |w| is_this(w, &request.cwd, request.var("PATH"));
    // A build script keeps it, for a Cargo that the script starts.
    if !request.script && request.var(WRAPPER).is_some_and(ours) {
        request.env.remove(OsStr::new(WRAPPER));
    }
    // From here on nothing in this request leads to the proxy.
    if let Some(rustc) = rustup::behind(&request) {
        request.set_tool(rustc.into());
    }
    // Cargo's questions about the compiler are not worth a session's time.
    let compiles =
        request.script || request.doctest.is_some() || request.operand("--out-dir").is_some();
    if request.args.last().is_some_and(|a| a == "-vV") {
        if let Some(ready) = crate::session::announce(&request) {
            let status = request.command().status()?;
            ready();
            return propagate(status);
        }
    }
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
    if let Some(why) = services.stores.refused() {
        let event = serde_json::json!({"phase":"library_store_error","tier":"shared","reason":why});
        services.events.note(request, event);
        services.events.say(why);
    }
    match recognise(services, request) {
        // After a compile or a restore alike.
        Kind::Compile(action) => reuse(services, action, host, || {
            launcher::place(services, request)
        })?,
        Kind::Script(action) => reuse(services, action, host, || ())?,
        Kind::Other if launcher::program(request).is_some() => {
            not_a_part(services, request);
            let status = host.run(request)?.status;
            if status.success() {
                launcher::place(services, request);
            }
            host.done(status, None, false)?;
        }
        Kind::Other => {
            not_a_part(services, request);
            return Ok(false);
        }
    }
    Ok(true)
}
/// Its result is not stored, so neither is that of the whole request.
fn not_a_part(services: &Services, request: &Request) {
    if request.part {
        let e = anyhow::anyhow!("the result of a command cannot be stored");
        services.whole.give_up(&e);
    }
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
    use crate::Blob;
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
            made: Default::default(),
            space: space::Space::new(dir).unwrap(),
            needed: Default::default(),
            sources: Default::default(),
            whole: Default::default(),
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
            doctest: None,
            id: String::new(),
            watch: None,
            announced: false,
            part: false,
        }
    }
    /// Counts how often the command ran.
    struct Counting<F>(u32, F);
    impl<F: FnMut()> Host for Counting<F> {
        fn run(&mut self, request: &Request) -> io::Result<Run> {
            self.0 += 1;
            local(request, |_| ())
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
    /// In a library the length of a text can look like the dot of an assembler's `.include`.
    #[test]
    fn only_an_exported_include_keeps_a_user_from_being_stored() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (services, state) = (services(&dir), dir.join("state"));
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();
        let here = format!("--edition=2021 -C debuginfo=0 --out-dir {}", dir.display());
        let low = format!("--crate-name low low.rs --crate-type lib --emit=dep-info,link {here}");
        let app = format!(
            "--crate-name app main.rs --crate-type bin --emit=dep-info,link {here} \
             -C incremental={} --extern low={}",
            state.display(),
            dir.join("liblow.rlib").display()
        );
        let built = |args: &str| {
            let _ = fs::remove_dir_all(&state);
            let mut host = Counting(0, || ());
            assert!(serve(services, request(Path::new("rustc"), args, &dir), &mut host).unwrap());
            assert!(services.queue.wait(Duration::from_secs(60)));
            host.0
        };
        let program = || Command::new(dir.join("app")).status().unwrap().code();
        let text = "Include context from all of the other servers.";
        assert_eq!(text.len(), usize::from(b'.'));
        let low_source = format!("#[doc = {text:?}] pub fn n() -> i32 {{ 1 }}\n");
        write("low.rs", &low_source);
        write("main.rs", "fn main() { std::process::exit(low::n()) }");
        assert_eq!((built(&low), built(&app)), (1, 1));
        let library = fs::read(dir.join("liblow.rlib")).unwrap();
        let looks = format!(".{text}");
        let looks = |w: &[u8]| w == looks.as_bytes();
        assert!(library.windows(text.len() + 1).any(looks), "not in it");
        assert_eq!((built(&low), built(&app)), (0, 0), "not restored");
        write("main.rs", "fn main() { std::process::exit(low::n() + 1) }");
        assert_eq!((built(&app), program()), (1, Some(2)));

        // rustc does not tell that it reads this file.
        let assembler = dir.join("n.s");
        let include = format!(".include \\\"{}\\\"", assembler.display());
        let exported = "#[macro_export] macro_rules! n { () => { core::arch::global_asm!";
        write(
            "low.rs",
            &format!("{low_source}{exported}(\"{include}\"); }} }}"),
        );
        write(
            "main.rs",
            "low::n!(); extern \"C\" { static kiri_n: u8; }
             fn main() { std::process::exit(unsafe { kiri_n } as i32) }",
        );
        assert_eq!(built(&low), 1);
        for n in [3, 4] {
            let label = |l: &str| format!(".globl {l}\n{l}:\n");
            let labels = label("kiri_n") + &label("_kiri_n");
            write("n.s", &format!("{labels}.byte {n}\n.balign 4\n"));
            assert_eq!((built(&app), program()), (1, Some(n)));
        }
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
            assert!(local(&request(Path::new("rustc"), &low, &dir), |_| ())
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
    /// What no store has now can be there a moment later: the answer is not remembered.
    #[test]
    fn a_library_that_is_still_being_sent_is_known_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        fs::write(dir.join("low.rs"), "pub const N: u32 = 1;").unwrap();
        fs::write(dir.join("top.rs"), "pub const N: u32 = low::N;").unwrap();
        let low = "--crate-name low low.rs --crate-type lib --emit=dep-info,metadata";
        let top = "--crate-name top top.rs --crate-type lib --emit=dep-info,metadata";
        let here = format!("--edition=2021 --out-dir {}", dir.display());
        let library = dir.join("liblow.rmeta");
        let (low, top) = (
            format!("{low} {here}"),
            format!("{top} {here} --extern low={}", library.display()),
        );
        let built = |services, args: &str| {
            let mut host = Counting(0, || ());
            let request = request(Path::new("rustc"), args, &dir);
            assert!(serve(services, request, &mut host).unwrap());
            host.0
        };
        let stored = |s: &'static Services| {
            s.queue.pace(queue::Pace::Full);
            assert!(s.queue.wait(Duration::from_secs(60)));
        };
        let first = services(&dir);
        assert_eq!((built(first, &low), built(first, &top)), (1, 1));
        stored(first);
        let metadata = Blob::bytes(&fs::read(&library).unwrap()).hash;
        let objects = fs::read_dir(dir.join("store/objects")).unwrap();
        let mut objects = objects.map(|e| e.unwrap().path());
        let found = objects.find(|p| p.display().to_string().contains(&metadata));
        fs::remove_file(found.unwrap()).unwrap();

        let second = services(&dir);
        second.queue.pace(queue::Pace::Wait);
        assert_eq!(built(second, &low), 1);
        assert_eq!(built(second, &top), 1, "nobody has the library");
        stored(second);
        assert_eq!(built(second, &top), 0, "in the same session");
        let third = services(&dir);
        assert_eq!((built(third, &low), built(third, &top)), (0, 0));
    }
    /// The user of a library that can never be stored is stored itself, and found.
    #[test]
    fn users_of_a_library_that_is_not_stored_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        // With incremental state, rustc does not notice when an included file changes.
        let low = "pub const N: u32 = 1; // global_asm!(\".include \\\"x.s\\\"\")";
        fs::write(dir.join("low.rs"), low).unwrap();
        fs::write(dir.join("x.s"), "").unwrap();
        fs::write(dir.join("top.rs"), "pub const N: u32 = low::N;").unwrap();
        let here = "--crate-type lib --edition=2021 --emit=dep-info,metadata";
        let here = format!("{here} --out-dir {}", dir.join("out").display());
        let low = format!("--crate-name low low.rs {here} -C incremental=state");
        let library = dir.join("out/liblow.rmeta");
        let top = format!(
            "--crate-name top top.rs {here} --extern low={}",
            library.display()
        );
        let build = || {
            let services = services(&dir);
            let _ = fs::remove_dir_all(dir.join("state"));
            let _ = fs::remove_dir_all(dir.join("out"));
            fs::create_dir(dir.join("out")).unwrap();
            let ran = [&low, &top].map(|args| {
                let mut host = Counting(0, || ());
                let request = request(Path::new("rustc"), args, &dir);
                assert!(serve(services, request, &mut host).unwrap());
                host.0
            });
            assert!(services.queue.wait(Duration::from_secs(60)));
            ran
        };
        assert_eq!(build(), [1, 1]);
        assert_eq!(build(), [1, 0]);
    }
    /// Checks of one crate in a folder that changes between branches. They have the same main
    /// source file, and each has a module that no other one has.
    struct Branches {
        dir: std::path::PathBuf,
        _tmp: tempfile::TempDir,
    }
    impl Branches {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().canonicalize().unwrap();
            fs::write(dir.join("lib.rs"), "mod outer;").unwrap();
            Self { dir, _tmp: tmp }
        }
        /// How often the compiler ran.
        fn build(&self, branch: usize, more: &str, var: Option<&str>) -> u32 {
            let _ = fs::remove_dir_all(self.dir.join("outer"));
            let _ = fs::remove_dir_all(self.dir.join("out"));
            fs::create_dir(self.dir.join("outer")).unwrap();
            fs::create_dir(self.dir.join("out")).unwrap();
            let mut outer = format!("mod m{branch};");
            if var.is_some() {
                outer += "pub const V: Option<&str> = option_env!(\"BRANCH\");";
            }
            fs::write(self.dir.join("outer.rs"), outer).unwrap();
            fs::write(self.dir.join(format!("outer/m{branch}.rs")), more).unwrap();
            // A file that was written just before a compile might be written during it too.
            thread::sleep(2 * digest::STEP);
            let args = "--crate-name app --edition=2021 lib.rs --crate-type lib \
                        --emit=dep-info,metadata --out-dir";
            let args = format!("{args} {}", self.dir.join("out").display());
            let mut request = request(Path::new("rustc"), &args, &self.dir);
            request.env.extend(var.map(|v| ("BRANCH".into(), v.into())));
            // As on a machine that knows nothing yet.
            let services = services(&self.dir);
            let mut host = Counting(0, || ());
            assert!(serve(services, request, &mut host).unwrap());
            assert!(services.queue.wait(Duration::from_secs(60)));
            host.0
        }
        fn plain(&self, branch: usize) -> u32 {
            self.build(branch, "", None)
        }
        /// The entry with several lists, and its objects.
        fn lists(&self) -> Option<(std::path::PathBuf, Vec<std::path::PathBuf>)> {
            let store = self.dir.join("store");
            let entries = fs::read_dir(store.join("entries")).unwrap();
            entries.flatten().find_map(|e| {
                let needs = store::needs(&store, &e.file_name()).ok()?;
                let list = |p: &std::path::PathBuf| {
                    let text = zstd::decode_all(fs::File::open(p).unwrap()).unwrap();
                    text.starts_with(b"{\"reads\"")
                };
                let lists: Vec<_> = needs.into_iter().filter(list).collect();
                (lists.len() > 1).then(|| (e.path(), lists))
            })
        }
    }
    #[test]
    fn branches_that_take_turns_are_compiled_once() {
        let b = Branches::new();
        for n in 0..3 {
            assert_eq!(b.plain(n), 1);
        }
        // Only this one reads a variable.
        assert_eq!(b.build(0, "", Some("a")), 1);
        for n in [0, 1, 2, 1, 0, 2, 2, 0] {
            assert_eq!(b.plain(n), 0, "branch {n}");
            assert_eq!(b.build(0, "", Some("a")), 0);
        }
        // What none of them has seen is compiled, whichever list leads to it.
        assert_eq!(b.build(0, "", Some("b")), 1);
        assert_eq!(b.build(1, "// An edit.", None), 1);
        assert_eq!(b.build(1, "// Another.", None), 1);
        assert_eq!(b.build(1, "// An edit.", None), 0);
        assert_eq!((b.plain(1), b.build(0, "", Some("a"))), (0, 0));
    }
    #[test]
    fn the_oldest_list_goes_first() {
        let b = Branches::new();
        let most = pipeline::LISTS;
        for n in 0..most + 1 {
            assert_eq!(b.plain(n), 1);
        }
        assert_eq!(b.lists().unwrap().1.len(), most);
        assert_eq!((b.plain(1), b.plain(most)), (0, 0));
        assert_eq!((b.plain(0), b.plain(0)), (1, 0));
        assert_eq!((b.plain(1), b.plain(3)), (1, 0));
    }
    /// An older Kiri keeps only the list of the last run.
    #[test]
    fn lists_are_shared_with_older_versions() {
        let b = Branches::new();
        assert_eq!((b.plain(0), b.plain(1)), (1, 1));
        let (entry, _) = b.lists().unwrap();
        let before = fs::read(&entry).unwrap();
        assert_eq!(b.plain(2), 1);
        // As if the older one had compiled this branch, and then as if all of them.
        fs::write(&entry, before).unwrap();
        assert_eq!((b.plain(2), b.plain(1), b.plain(0)), (0, 0, 0));
        assert_eq!(b.plain(3), 1);
        assert_eq!(b.plain(2), 0, "its list was replaced");
        fs::remove_file(&entry).unwrap();
        assert_eq!((b.plain(3), b.plain(2)), (0, 1));
        assert_eq!((b.plain(3), b.plain(2)), (0, 0));
    }
    #[test]
    fn a_damaged_list_spoils_only_itself() {
        let b = Branches::new();
        for n in 0..4 {
            assert_eq!(b.plain(n), 1);
        }
        let (entry, lists) = b.lists().unwrap();
        fs::write(&lists[2], "damaged").unwrap();
        let ran: Vec<_> = (0..4).map(|n| b.plain(n)).collect();
        assert_eq!(ran, [0, 1, 0, 0]);
        // Without the lists, only the last run is found. Then they are made again.
        fs::write(&entry, "damaged").unwrap();
        assert_eq!((b.plain(1), b.plain(3)), (0, 1));
        assert_eq!((b.plain(1), b.plain(3)), (0, 0));
    }
}
