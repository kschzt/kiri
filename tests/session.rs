//! One session for each build, from start to finish, with the installed program.
#![cfg(unix)]
use cargo_kiri::Blob;
use futures_util::{StreamExt as _, TryStreamExt as _};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::{
            fs::PermissionsExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::sleep,
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;
use tonic::Status;

#[allow(dead_code)]
#[path = "../src/proto.rs"]
mod proto;

const KIRI: &str = env!("CARGO_BIN_EXE_kiri");

fn write(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}
fn script(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    // Another process writes it. What another thread starts while this one has the file open holds
    // it for a moment too, and Linux does not start a program that is open for writing.
    let mut c = Command::new("sh");
    c.args(["-c", "cat > \"$0\""]).arg(p).stdin(Stdio::piped());
    let mut c = c.spawn().unwrap();
    let mut to = c.stdin.take().unwrap();
    std::io::Write::write_all(&mut to, text.as_bytes()).unwrap();
    drop(to);
    assert!(c.wait().unwrap().success());
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}
fn package(dir: &Path, name: &str, more: &str) {
    let text =
        format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[workspace]\n{more}");
    write(&dir.join("Cargo.toml"), &text);
}
/// `kiri` with nothing of this test's own Cargo around it.
fn kiri(dir: &Path) -> Command {
    let mut c = Command::new(KIRI);
    c.current_dir(dir);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        let toolchain = ["CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"].contains(&&*k);
        if !toolchain && ["CARGO", "RUST", "KIRI"].iter().any(|p| k.starts_with(p)) || k == "CI" {
            c.env_remove(k);
        }
    }
    c.env("CARGO_TARGET_DIR", dir.join("target"));
    c.env("XDG_CACHE_HOME", dir.join("cache"));
    // Results wait for all builds that share this.
    c.env("TMPDIR", dir.parent().unwrap());
    // `nohup` and a background job of a shell pass these on as ignored, and Cargo would then
    // not end when a test interrupts it.
    let heard = || {
        for s in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
            unsafe { libc::signal(s, libc::SIG_DFL) };
        }
        Ok(())
    };
    unsafe { c.pre_exec(heard) };
    c
}
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        sleep(Duration::from_millis(20));
    }
}
fn alive(pid: &str) -> bool {
    let state = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
    let state = String::from_utf8(state.unwrap().stdout).unwrap();
    // A zombie has ended; only its parent has not looked yet.
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}
fn events(p: &Path) -> Vec<serde_json::Value> {
    let text = fs::read_to_string(p).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// How many requests each session served, and its process.
fn sessions(log: &Path) -> Vec<(u64, String)> {
    let events = events(log).into_iter().filter(|e| e["phase"] == "session");
    let session = |e: serde_json::Value| (e["served"].as_u64().unwrap(), e["pid"].to_string());
    events.map(session).collect()
}
/// Cargo with Kiri as its wrapper, as another tool would start it.
fn cargo(dir: &Path, log: &Path) -> Command {
    with_wrapper("cargo", dir, log)
}
fn with_wrapper(program: &str, dir: &Path, log: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(dir);
    for (k, v) in kiri(dir).get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c.env("RUSTC_WRAPPER", KIRI).env("KIRI_NATIVE_METRICS", log);
    c
}

#[test]
fn the_plain_wrapper_has_the_same_session() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "[dependencies]\nleaf={path='../leaf'}\n");
    package(&app.with_file_name("leaf"), "leaf", "");
    write(&app.with_file_name("leaf/src/lib.rs"), "pub fn f() {}");
    write(&app.join("build.rs"), "fn main() {}");
    write(&app.join("src/main.rs"), "fn main() { leaf::f() }");
    let build = |run: u32, by_kiri: bool| {
        let _ = fs::remove_dir_all(app.join("target"));
        let log = app.with_file_name(format!("events{run}"));
        let mut c = if by_kiri {
            kiri(&app)
        } else {
            cargo(&app, &log)
        };
        let c = c.arg("build").env("KIRI_NATIVE_METRICS", &log);
        // Not in the package, whose files the build script could read.
        let c = c.env("XDG_CACHE_HOME", app.with_file_name("cache"));
        assert!(c.status().unwrap().success());
        eventually("the session does not end", || !sessions(&log).is_empty());
        // The build script, its run, leaf and app.
        let all = sessions(&log);
        assert_eq!(all.iter().map(|s| s.0).collect::<Vec<_>>(), [4]);
        eventually("the session process stays", || !alive(&all[0].1));
        let mut all = events(&log).into_iter();
        all.find(|e| e["phase"] == "session").unwrap()["restored"].clone()
    };
    // Whoever fills the store, the other one restores from it.
    assert_eq!(build(1, false), 0);
    assert_eq!(build(2, true), 4);
    assert_eq!(build(3, false), 4);
}

/// Also a killed Cargo ends its session, which stores first what was compiled.
#[test]
fn the_session_ends_with_its_cargo() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let test = "[[test]]\nname='t'\npath='t.rs'\nharness=false\n";
    package(&dir, "sleeper", test);
    write(&dir.join("t.rs"), SLEEPER);
    let log = dir.join("events");
    let mut c = cargo(&dir, &log);
    c.args(["test", "--test", "t"]).stderr(Stdio::null());
    let mut child = c.spawn().unwrap();
    let ids = dir.join("ids");
    eventually("the test does not start", || ids.exists());
    let stored = || {
        let all = events(&log).into_iter();
        all.filter(|e| e["phase"] == "library_published").count() == 1
    };
    eventually("the test is not stored", stored);
    // It would have seen by now that its Cargo has ended.
    sleep(Duration::from_millis(500));
    assert!(sessions(&log).is_empty());
    child.kill().unwrap(); // Nobody asks yet how it ended.
    eventually("the session does not end", || !sessions(&log).is_empty());
    let (served, pid) = sessions(&log).remove(0);
    assert_eq!(served, 1);
    eventually("the session process stays", || !alive(&pid));
    child.wait().unwrap();
    for pid in fs::read_to_string(ids).unwrap().split(' ') {
        unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
    }
}

#[test]
fn wrappers_that_start_together_share_a_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    write(&dir.join("lib.rs"), "");
    fs::create_dir(dir.join("out")).unwrap();
    for round in 0..10 {
        let log = dir.join(format!("events{round}"));
        // The shell takes Cargo's place.
        let all = format!(
            "for i in $(seq 32); do {KIRI} rustc --crate-name l$i --crate-type lib lib.rs \
             --emit=dep-info,metadata,link -C extra-filename=-$i --out-dir out & done; wait"
        );
        let mut shell = with_wrapper("sh", &dir, &log);
        assert!(shell.args(["-c", &all]).status().unwrap().success());
        eventually("the session does not end", || !sessions(&log).is_empty());
        sleep(Duration::from_millis(50));
        let served: Vec<_> = sessions(&log).iter().map(|s| s.0).collect();
        assert_eq!(served, [32], "round {round}");
    }
}

#[test]
fn two_builds_have_two_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = ["one", "two"].map(|n| tmp.path().canonicalize().unwrap().join(n));
    let log = tmp.path().join("events");
    let builds: Vec<_> = dirs.iter().map(|d| {
        package(d, "app", "");
        write(&d.join("src/lib.rs"), "");
        // Both are at work until the other one is too.
        let wait = "fn main() {
            std::fs::write(\"started\", \"\").unwrap();
            while !(std::path::Path::new(\"../one/started\").exists() && std::path::Path::new(\"../two/started\").exists()) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }";
        write(&d.join("build.rs"), wait);
        cargo(d, &log).arg("build").spawn().unwrap()
    }).collect();
    for mut b in builds {
        assert!(b.wait().unwrap().success());
    }
    eventually("the sessions do not end", || sessions(&log).len() == 2);
    let served: Vec<_> = sessions(&log).iter().map(|s| s.0).collect();
    assert_eq!(served, [3, 3]);
}

/// A build elsewhere is still compiling when this one has ended. Its results wait, unless a
/// command in CI waits for them.
#[test]
fn results_wait_for_other_builds_but_not_in_ci() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let [slow, quick, ci] = ["slow", "quick", "ci"].map(|n| dir.join(n));
    let command = |d: &Path| {
        let mut c = kiri(d);
        c.arg("build").stderr(Stdio::null());
        c.env("KIRI_NATIVE_METRICS", d.with_extension("events"));
        c
    };
    for d in [&slow, &quick, &ci] {
        package(d, "app", "");
        write(&d.join("src/lib.rs"), "");
    }
    let wait = "fn main() {
        std::fs::write(\"../started\", \"\").unwrap();
        while !std::path::Path::new(\"../go\").exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }";
    write(&slow.join("build.rs"), wait);
    let stored = |d: &Path| {
        let all = events(&d.with_extension("events")).into_iter();
        all.filter(|e| e["phase"] == "library_published").count()
    };
    let mut other = command(&slow).spawn().unwrap();
    eventually("the script does not start", || dir.join("started").exists());
    assert!(command(&quick).status().unwrap().success());
    sleep(Duration::from_millis(500));
    assert_eq!(stored(&quick), 0, "stored beside a build");
    assert!(command(&ci).env("CI", "true").status().unwrap().success());
    assert_eq!((stored(&ci), stored(&quick)), (1, 1));
    // The one that still builds goes on, and nobody waited for it.
    assert!(other.try_wait().unwrap().is_none());
    write(&dir.join("go"), "");
    assert!(other.wait().unwrap().success());
    eventually("the last build is not stored", || stored(&slow) == 2);
}

/// As an open compile of another build does. Its file is in the folder of the sessions.
fn compile_elsewhere(app: &Path) -> fs::File {
    let folder = format!("kiri-runner-{}", unsafe { libc::geteuid() });
    let folder = app.parent().unwrap().join(folder);
    fs::create_dir_all(&folder).unwrap();
    let f = fs::File::create(folder.join("compiling")).unwrap();
    f.lock_shared().unwrap();
    f
}
/// Builds of one package while another build compiles, and what they gave the store.
struct Beside {
    app: PathBuf,
    log: PathBuf,
    _tmp: tempfile::TempDir,
}
impl Beside {
    fn new(more: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let (app, log) = (dir.join("app"), dir.join("events"));
        package(&app, "app", more);
        Self {
            app,
            log,
            _tmp: tmp,
        }
    }
    /// What Cargo printed to stdout.
    fn run(&self, args: &[&str]) -> String {
        let mut c = kiri(&self.app);
        c.args(args).env("KIRI_NATIVE_METRICS", &self.log);
        // Not in the package, whose files a macro may read.
        c.env("XDG_CACHE_HOME", self.app.with_file_name("cache"));
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    /// Why something was not looked up or not stored.
    fn reasons(&self) -> Vec<String> {
        let all = events(&self.log).into_iter();
        let all = all.filter(|e| e["phase"].as_str().unwrap().starts_with("library_"));
        all.filter_map(|e| Some(e["reason"].as_str()?.to_owned()))
            .collect()
    }
    fn count(&self, phase: &str) -> usize {
        let all = events(&self.log).into_iter();
        all.filter(|e| e["phase"] == phase).count()
    }
    /// `kiri build`, and the process of its session.
    fn build(&self) -> i32 {
        let mut c = kiri(&self.app);
        c.arg("build").env("KIRI_NATIVE_METRICS", &self.log);
        c.env("XDG_CACHE_HOME", self.app.with_file_name("cache"));
        let (mut child, session) = with_session(c.stderr(Stdio::null()), &self.app);
        assert!(child.wait().unwrap().success());
        session
    }
    /// Until all sessions have ended, and an empty target after that.
    fn settle(&self, sessions: usize) {
        eventually("a session does not end", || {
            self.count("session") == sessions
        });
        let _ = fs::remove_dir_all(self.app.join("target"));
    }
}
#[test]
fn an_input_replaced_after_the_build_does_not_change_its_result() {
    let b = Beside::new("");
    let object = |n: u32, how: &str| {
        write(
            &b.app.join("foo.c"),
            &format!("int foo(void) {{ return {n}; }}"),
        );
        let mut c = Command::new("cc");
        let made = c.args(["-c", "foo.c", "-o", "foo.o"]).current_dir(&b.app);
        assert!(made.status().unwrap().success());
        let _ = fs::remove_file(b.app.join("made.a"));
        let mut c = Command::new("ar");
        let made = c.args(["crs", "made.a", "foo.o"]).current_dir(&b.app);
        assert!(made.output().unwrap().status.success());
        let old = std::time::SystemTime::now() - Duration::from_secs(9999);
        let made = b.app.join("made.a");
        let f = fs::File::options().write(true).open(&made).unwrap();
        f.set_modified(old).unwrap();
        let to = b.app.join("lib/libfoo.a");
        match how {
            // The same file with other contents.
            "cp -p" => {
                fs::write(&to, fs::read(&made).unwrap()).unwrap();
                let to = fs::File::options().write(true).open(&to).unwrap();
                to.set_modified(old).unwrap();
            }
            "ln -f" => {
                let _ = fs::remove_file(&to);
                fs::hard_link(made, to).unwrap();
            }
            _ => fs::rename(made, to).unwrap(),
        }
    };
    fs::create_dir(b.app.join("lib")).unwrap();
    object(1, "mv");
    let link = "fn main() {
        println!(\"cargo:rerun-if-changed=build.rs\");
        println!(\"cargo:rustc-link-search=native={}/lib\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap());
        println!(\"cargo:rustc-link-lib=static=foo\");
    }";
    write(&b.app.join("build.rs"), link);
    let main = "extern \"C\" { fn foo() -> i32; } fn main() { println!(\"{}\", unsafe { foo() }) }";
    write(&b.app.join("src/main.rs"), main);
    for (round, how) in [(1, "mv"), (2, "cp -p"), (3, "ln -f")] {
        let n = 2 * round as u32 - 1;
        // Two names, as Cargo's own libraries have.
        fs::hard_link(b.app.join("lib/libfoo.a"), b.app.join("other.a")).unwrap();
        let other = compile_elsewhere(&b.app);
        b.run(&["build"]);
        object(n + 1, how);
        drop(other);
        b.settle(2 * round - 1);
        assert_eq!(b.run(&["run"]), format!("{}\n", n + 1));
        b.settle(2 * round);
        object(n + 2, "mv");
        fs::remove_file(b.app.join("other.a")).unwrap();
    }
}
#[test]
fn a_target_that_moves_after_the_build_does_not_change_its_result() {
    let b = Beside::new("[dependencies]\nleaf={path='leaf'}\n");
    package(&b.app.join("leaf"), "leaf", "");
    let text = fs::read_to_string(b.app.join("leaf/Cargo.toml")).unwrap();
    write(
        &b.app.join("leaf/Cargo.toml"),
        &text.replace("[workspace]\n", ""),
    );
    let leaf = |n: u32| {
        let text = format!("pub fn leaf() -> u32 {{ {n} }} pub const LEAF: u32 = {n};");
        write(&b.app.join("leaf/src/lib.rs"), &text);
    };
    let app = |name: &str| {
        let text =
            format!("fn main() {{ println!(\"{name} {{}} {{}}\", leaf::leaf(), leaf::LEAF) }}");
        write(&b.app.join("src/main.rs"), &text);
    };
    let moved = |from: &str, to: &str| fs::rename(b.app.join(from), b.app.join(to)).unwrap();
    leaf(1);
    app("old");
    assert_eq!(b.run(&["run"]), "old 1 1\n");
    eventually("a session does not end", || b.count("session") == 1);
    moved("target", "one");
    let other = compile_elsewhere(&b.app);
    leaf(2);
    app("new");
    assert_eq!(b.run(&["run"]), "new 2 2\n");
    moved("target", "two");
    moved("one", "target");
    drop(other);
    b.settle(2);
    leaf(1);
    assert_eq!(b.run(&["run"]), "new 1 1\n");
}
#[test]
fn an_output_is_stored_as_it_was_or_not_at_all() {
    let b = Beside::new("");
    write(&b.app.join("src/main.rs"), "fn main() { println!(\"it\") }");
    // rustc's own file. What Cargo makes of it for the user can be a copy.
    let program = || {
        let mut all = Command::new("find");
        all.args(["target", "-type", "f", "-perm", "-100"]);
        let all = all.current_dir(&b.app).output().unwrap().stdout;
        let all = String::from_utf8(all).unwrap();
        let own = |p: &&str| !p.ends_with("debug/app") && !p.contains("/incremental/");
        let mut all = all.lines().filter(own);
        b.app.join(
            all.find(|p| p.contains("/app-") || p.ends_with("/app"))
                .expect("a program"),
        )
    };
    let other = compile_elsewhere(&b.app);
    b.run(&["build"]);
    // Its mode belongs to the build.
    fs::set_permissions(program(), fs::Permissions::from_mode(0o600)).unwrap();
    drop(other);
    b.settle(1);
    assert_eq!(b.run(&["run"]), "it\n");
    assert_eq!(b.count("library_hit"), 1);
    b.settle(2);
    // Other contents in the same file, as long and with the old time.
    write(&b.app.join("src/main.rs"), "fn main() { println!(\"IT\") }");
    let other = compile_elsewhere(&b.app);
    b.run(&["build"]);
    // Until its digest is made.
    sleep(Duration::from_secs(3));
    let changed = program();
    let old = fs::metadata(&changed).unwrap().modified().unwrap();
    let f = fs::File::options().write(true).open(&changed).unwrap();
    let mut text = fs::read(&changed).unwrap();
    text.iter_mut().for_each(|b| *b ^= 1);
    std::io::Write::write_all(&mut &f, &text).unwrap();
    f.set_modified(old).unwrap();
    drop(other);
    b.settle(3);
    assert_eq!(b.run(&["run"]), "IT\n");
    // A damaged entry would be one of these.
    assert_eq!(b.count("library_store_error"), 0, "{:?}", b.reasons());
    // An older one of the same length is put back, as `cp -p` does.
    b.settle(4);
    write(&b.app.join("src/main.rs"), "fn main() { println!(\"iT\") }");
    b.run(&["build"]);
    let changed = program();
    let old = old - Duration::from_secs(100);
    let f = fs::File::options().write(true).open(&changed).unwrap();
    let text = fs::read(&changed).unwrap();
    let at = text
        .windows(3)
        .position(|w| w == b"iT\n")
        .expect("the text");
    std::os::unix::fs::FileExt::write_all_at(&f, b"no", at as u64).unwrap();
    f.set_modified(old).unwrap();
    b.settle(5);
    assert_eq!(b.run(&["run"]), "iT\n");
}
/// A test program is only read when nobody compiles any more.
#[test]
fn a_test_program_is_stored_as_it_was_or_not_at_all() {
    let b = Beside::new("");
    let test = |text: &str| {
        let text =
            format!("#[test] fn it() {{ assert_eq!(\"{text}\", \"{text}\") }} fn main() {{}}");
        write(&b.app.join("src/main.rs"), &text);
    };
    let program = || {
        let mut all = Command::new("find");
        all.args(["target", "-type", "f", "-perm", "-100"]);
        let all = all.current_dir(&b.app).output().unwrap().stdout;
        let all = String::from_utf8(all).unwrap();
        let own = |p: &&str| !p.contains("/incremental/");
        b.app.join(all.lines().find(own).expect("a program"))
    };
    type Change<'a> = &'a dyn Fn(&Path);
    let changes: [(&str, Change); 4] = [
        ("nothing", &|_| sleep(Duration::from_secs(3))),
        ("a link", &|p| fs::hard_link(p, b.app.join("link")).unwrap()),
        ("deleted", &|p| fs::remove_file(p).unwrap()),
        // As long as before and with the old time.
        ("a write", &|p| {
            let old = fs::metadata(p).unwrap().modified().unwrap();
            let mut text = fs::read(p).unwrap();
            text.iter_mut().for_each(|b| *b ^= 1);
            let f = fs::File::options().write(true).open(p).unwrap();
            std::io::Write::write_all(&mut &f, &text).unwrap();
            f.set_modified(old).unwrap();
        }),
    ];
    for (n, (what, change)) in changes.iter().enumerate() {
        test(what);
        let other = compile_elsewhere(&b.app);
        b.run(&["test", "--no-run"]);
        change(&program());
        assert_eq!(b.count("library_published"), n, "{what}: too early");
        drop(other);
        b.settle(n + 1);
        let stored = (n + 1).min(3);
        assert_eq!(b.count("library_published"), stored, "{what}");
    }
    assert!(b.reasons()[0].starts_with("touched before it was read"));
}
/// The list of what a command read is one for all states of its source file.
#[test]
fn the_later_of_two_waiting_builds_is_found() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "pub mod a;");
    let other = compile_elsewhere(&b.app);
    write(&b.app.join("src/a.rs"), "pub fn f() {}");
    let first = [b.build()];
    // Its key is made by then.
    sleep(Duration::from_secs(1));
    kill(&first, libc::SIGSTOP);
    write(&b.app.join("src/a.rs"), "pub mod b;");
    write(&b.app.join("src/a/b.rs"), "");
    b.run(&["build"]);
    drop(other);
    eventually("not stored", || b.count("library_published") == 1);
    kill(&first, libc::SIGCONT);
    b.settle(2);
    b.run(&["build"]);
    assert_eq!(b.count("library_hit"), 1, "{:?}", b.reasons());
}
#[test]
fn copies_do_not_wait_and_are_not_in_tmpdir() {
    let b = Beside::new("");
    let script = "fn main() {
        let out = std::env::var(\"OUT_DIR\").unwrap();
        std::fs::write(out + \"/large\", vec![7; 50 << 20]).unwrap();
        println!(\"cargo:rerun-if-changed=build.rs\");
    }";
    write(&b.app.join("build.rs"), script);
    write(&b.app.join("src/lib.rs"), "");
    let parent = b.app.parent().unwrap();
    let _other = compile_elsewhere(&b.app);
    let done = std::sync::atomic::AtomicBool::new(false);
    let mut session = 0;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                for e in fs::read_dir(parent).unwrap().flatten() {
                    if !["app", "cache"].contains(&&*e.file_name().to_string_lossy()) {
                        let size = Command::new("du").arg("-sk").arg(e.path()).output();
                        let size = String::from_utf8(size.unwrap().stdout).unwrap();
                        let size = size.split('\t').next().and_then(|n| n.parse().ok());
                        assert!(size.unwrap_or(0) < 10_000, "in TMPDIR: {:?}", e.path());
                    }
                }
                sleep(Duration::from_millis(20));
            }
        });
        // Also after a failure, or the other thread would never end.
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let session = b.build();
            eventually("it waits", || b.count("script_published") == 1);
            session
        }));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        session = built.unwrap();
    });
    // The rest still waits. A session that is killed leaves it to the next one.
    let waiting = parent.join("cache/kiri/store/waiting");
    let kept = || fs::read_dir(&waiting).map_or(0, |d| d.count());
    assert_eq!(kept(), 1);
    kill(&[session], libc::SIGKILL);
    // `ps` calls it gone a little before its lock is. So the next session looks again at its end.
    eventually("it goes on after a kill", || !alive(&session.to_string()));
    write(&b.app.join("src/lib.rs"), "pub fn f() {}");
    b.run(&["build"]);
    b.settle(1);
    eventually("something stays", || kept() == 0);
}
/// A session that ends after its `kiri` leaves what it has to say to the next one.
#[test]
fn what_an_earlier_session_left_to_say_is_said_once() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    let user = format!("kiri-runner-{}", unsafe { libc::geteuid() });
    let left = b.app.with_file_name(user).join("to-tell");
    write(
        &left,
        "some results were not stored: not enough free disk space",
    );
    let build = || {
        let mut c = kiri(&b.app);
        c.env("XDG_CACHE_HOME", b.app.with_file_name("cache"));
        let said = c.arg("build").output().unwrap().stderr;
        let said = String::from_utf8(said).unwrap();
        said.matches("kiri: some results were not stored").count()
    };
    assert_eq!(build(), 1);
    assert_eq!(fs::read_to_string(&left).unwrap(), "");
    assert_eq!(build(), 0);
}
/// What was compiled until then waits, and is stored.
#[test]
fn an_interrupted_build_is_stored_as_far_as_it_came() {
    for interrupt in [true, false] {
        let b = Beside::new("[build-dependencies]\nleaf={path='leaf'}\n");
        package(&b.app.join("leaf"), "leaf", "");
        let toml = b.app.join("leaf/Cargo.toml");
        let text = fs::read_to_string(&toml).unwrap();
        write(&toml, &text.replace("[workspace]\n", ""));
        write(&b.app.join("leaf/src/lib.rs"), "");
        write(&b.app.join("src/lib.rs"), "");
        // When it runs, both compiles have ended. It goes on until the file is gone.
        let script = "fn main() {
            std::fs::write(\"runs\", \"\").unwrap();
            while std::path::Path::new(\"runs\").exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }";
        write(&b.app.join("build.rs"), script);
        let mut c = kiri(&b.app);
        c.arg("build").env("KIRI_NATIVE_METRICS", &b.log);
        c.stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        let other = compile_elsewhere(&b.app);
        let mut child = c.spawn().unwrap();
        let runs = b.app.join("runs");
        eventually("no script", || runs.exists());
        assert_eq!(b.count("library_published"), 0);
        match interrupt {
            // From a terminal it goes to all of them.
            true => kill(&[-(child.id() as i32)], libc::SIGINT),
            false => kill(
                &[child_of(&child, true).expect("it runs").parse().unwrap()],
                libc::SIGKILL,
            ),
        }
        child.wait().unwrap();
        fs::remove_file(runs).unwrap();
        drop(other);
        b.settle(1);
        assert_eq!(b.count("library_published"), 2, "{:?}", b.reasons());
    }
}
/// Nothing is lost because a test writes into its package or the target is deleted, and a
/// session does not wait for ever.
#[test]
fn a_project_that_is_deleted_after_the_build_is_stored() {
    let b = Beside::new("");
    // Long enough to check the inputs of the last compile.
    let main = "fn main() { std::thread::sleep(std::time::Duration::from_secs(1)); }";
    write(&b.app.join("src/main.rs"), main);
    write(&b.app.join("src/lib.rs"), "");
    let other = compile_elsewhere(&b.app);
    b.run(&["run"]);
    fs::remove_dir_all(&b.app).unwrap();
    drop(other);
    b.settle(1);
    assert_eq!(b.count("library_published"), 2, "{:?}", b.reasons());
}
#[test]
fn the_reason_names_a_file_that_is_missing() {
    let b = Beside::new("[dependencies]\nleaf={path='leaf'}\n");
    package(&b.app.join("leaf"), "leaf", "[lib]\nproc-macro=true\n");
    let toml = b.app.join("leaf/Cargo.toml");
    let text = fs::read_to_string(&toml).unwrap();
    write(&toml, &text.replace("[workspace]\n", ""));
    let leaf = "extern crate proc_macro; use proc_macro::TokenStream; #[proc_macro] pub fn delete(_: TokenStream) -> TokenStream { std::fs::remove_file(\"src/gone.rs\").unwrap(); TokenStream::new() }";
    write(&b.app.join("leaf/src/lib.rs"), leaf);
    write(&b.app.join("src/gone.rs"), "");
    write(&b.app.join("src/lib.rs"), "mod gone; leaf::delete!();");
    b.run(&["build"]);
    b.settle(1);
    let named = |r: &String| r.contains("src/gone.rs: No such file");
    assert!(b.reasons().iter().any(named), "{:?}", b.reasons());
}
#[test]
fn what_was_built_is_stored_though_others_go_on() {
    let b = Beside::new("[dependencies]\nleaf={path='leaf'}\n");
    package(&b.app.join("leaf"), "leaf", "[lib]\nproc-macro=true\n");
    let text = fs::read_to_string(b.app.join("leaf/Cargo.toml")).unwrap();
    write(
        &b.app.join("leaf/Cargo.toml"),
        &text.replace("[workspace]\n", ""),
    );
    let leaf = "extern crate proc_macro; use proc_macro::TokenStream; #[proc_macro] pub fn one(_: TokenStream) -> TokenStream { \"1\".parse().unwrap() }";
    write(&b.app.join("leaf/src/lib.rs"), leaf);
    let lib = "#[test] fn t() { std::thread::sleep(std::time::Duration::from_secs(2)); std::fs::write(\"out.db\", \"\").unwrap(); assert_eq!(leaf::one!(), 1); }";
    write(&b.app.join("src/lib.rs"), lib);
    let _other = compile_elsewhere(&b.app);
    let start = Instant::now();
    b.run(&["test", "--lib"]);
    fs::remove_dir_all(b.app.join("target")).unwrap();
    b.settle(1);
    assert_eq!(b.count("library_published"), 2, "{:?}", b.reasons());
    assert!(start.elapsed() < Duration::from_secs(30));
}
/// Results that wait hold open files, and compiles need some too.
#[test]
fn many_results_fit_a_low_limit_of_files() {
    let b = Beside::new("");
    let names: Vec<_> = (0..120).map(|n| format!("l{n}")).collect();
    let text = format!("[workspace]\nmembers={names:?}\nresolver='2'\n");
    write(&b.app.join("Cargo.toml"), &text);
    for n in &names {
        let text = format!("[package]\nname='{n}'\nversion='0.1.0'\nedition='2021'\n");
        write(&b.app.join(n).join("Cargo.toml"), &text);
        write(&b.app.join(n).join("src/lib.rs"), "");
    }
    let _other = compile_elsewhere(&b.app);
    let mut c = kiri(&b.app);
    // Each compile that runs needs a few files as well.
    c.args(["build", "-j4"]).env("KIRI_NATIVE_METRICS", &b.log);
    c.stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            let mut few = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut few);
            few.rlim_cur = 256;
            libc::setrlimit(libc::RLIMIT_NOFILE, &few);
            Ok(())
        });
    }
    assert!(c.status().unwrap().success());
    b.settle(1);
    assert_eq!(b.count("library_published"), 120, "{:?}", b.reasons());
}

/// Without a session a compile is Cargo's own.
#[test]
fn a_build_needs_no_session() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    write(&app.join("build.rs"), "fn main() {}");
    write(&app.join("src/lib.rs"), "");
    let log = app.join("events");
    // Kiri's folder cannot be made there.
    let temporary = app.join("tmp");
    let uid = unsafe { libc::geteuid() };
    write(&temporary.join(format!("kiri-runner-{uid}")), "");
    let mut c = cargo(&app, &log);
    c.arg("build").env("TMPDIR", &temporary);
    assert!(c.status().unwrap().success());
    assert!(!log.exists());
}

/// Kiri's own lines for the user.
fn told(stderr: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(stderr);
    let all = text.lines().filter(|l| l.starts_with("kiri: "));
    all.map(str::to_owned).collect()
}
#[test]
fn a_build_says_why_it_had_no_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let app = dir.join("app");
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    // Nothing can be made below a file: a store, and what `kiri` shares with the session.
    let file = dir.join(format!("tmp/kiri-runner-{}", unsafe { libc::geteuid() }));
    write(&file, "");
    let store = file.join("store");
    let run = |more: &[(&str, &Path)]| {
        let out = kiri(&app).arg("build").envs(more.to_vec()).output();
        let out = out.unwrap();
        assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
        told(&out.stderr)
    };
    for (more, path) in [
        (("KIRI_LOCAL_STORE", &*store), &*store),
        (("TMPDIR", file.parent().unwrap()), &*file),
    ] {
        let _ = fs::remove_dir_all(app.join("target"));
        let said = run(&[more]);
        assert_eq!(said.len(), 1, "{said:?}");
        let start = "kiri: this build ran without the cache: ";
        let why = said[0].strip_prefix(start).expect("why");
        assert!(why.starts_with(path.to_str().unwrap()), "{why}");
        assert!(run(&[more, ("KIRI", Path::new("off"))]).is_empty());
    }
    // One that works, also if everything is fresh.
    for _ in 0..2 {
        assert_eq!(run(&[]), [""; 0]);
    }
}
#[test]
fn an_address_that_cannot_work_is_told_once() {
    let known = "; use file://, grpc://, grpcs:// or reapi+unix://";
    let relative = "is a relative path; write it from /, as in";
    for (url, why) in [
        (
            "grcp://host:1",
            format!("unknown address \"grcp://host:1\"{known}"),
        ),
        ("host:1", format!("unknown address \"host:1\"{known}")),
        (
            "file://cache",
            format!("\"file://cache\" {relative} file:///a/path"),
        ),
        ("grpc://a b", "\"grpc://a b\" is not an address".into()),
    ] {
        let b = Beside::new("");
        write(&b.app.join("src/lib.rs"), "");
        write(&b.app.join("build.rs"), "fn main() {}");
        let line = format!("KIRI_STORE_URL is not used: {why}");
        let build = |mut c: Command, ci: &str| {
            let _ = fs::remove_dir_all(b.app.join("target"));
            let _ = fs::remove_file(&b.log);
            c.arg("build").env("KIRI_STORE_URL", url).env("CI", ci);
            c.env("KIRI_REMOTE", "on");
            let out = c.env("KIRI_NATIVE_METRICS", &b.log).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            eventually("the session does not end", || b.count("session") == 1);
            // Its workers are not asked either.
            assert_eq!(b.count("library_remote_declined"), 0);
            told(&out.stderr)
        };
        for hits in [0, 2] {
            // Everything else is as if there was no shared store.
            assert_eq!(build(kiri(&b.app), ""), [format!("kiri: {line}")]);
            assert_eq!(b.count("library_hit"), hits);
            let all = events(&b.log);
            let errors = all.iter().filter(|e| e["phase"] == "library_store_error");
            let errors: Vec<_> = errors.map(|e| e["reason"].as_str().unwrap()).collect();
            assert!(
                errors.len() == 1 && errors[0].starts_with(&line),
                "{errors:?}"
            );
        }
        let none = [format!("kiri: {line}. This build has no store")];
        assert_eq!(build(kiri(&b.app), "true"), none);
        // Without a `kiri` command a compile tells it.
        assert_eq!(build(with_wrapper("cargo", &b.app, &b.log), "true"), none);
    }
}
/// It may be there later, so it is asked again.
#[test]
fn a_store_that_is_not_there_is_no_wrong_address() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    let mut c = kiri(&b.app);
    c.arg("build").env("KIRI_STORE_URL", "grpc://127.0.0.1:1");
    let said = told(&c.output().unwrap().stderr);
    let start = "kiri: shared store problem, compiling instead: no answer: ";
    assert!(said.len() == 1 && said[0].starts_with(start), "{said:?}");
}
/// The session reads the certificates that this machine trusts, before it says a word.
#[test]
fn a_store_over_tls_that_hangs_up_costs_seconds() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("grpcs://{}", server.local_addr().unwrap());
    std::thread::spawn(move || server.incoming().for_each(drop));
    for hits in [0, 1] {
        let _ = fs::remove_file(&b.log);
        let mut c = kiri(&b.app);
        c.env_remove("SSL_CERT_FILE").env_remove("SSL_CERT_DIR");
        c.arg("build").env("KIRI_STORE_URL", &url);
        let start = Instant::now();
        let out = c.env("KIRI_NATIVE_METRICS", &b.log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(start.elapsed() < Duration::from_secs(20), "{out:?}");
        // The second time its own store has everything, so it asks nobody.
        let said = told(&out.stderr);
        let start = "kiri: shared store problem, compiling instead: no answer: ";
        let right = |s: &String| s.starts_with(start) && !s.contains("certificates");
        assert!(said.len() == 1 - hits && said.iter().all(right), "{said:?}");
        b.settle(1);
        assert_eq!(b.count("library_hit"), hits);
    }
}
/// A certificate for 127.0.0.1 that only those trust who are told to, and its key.
fn certificate(dir: &Path, name: &str) -> [PathBuf; 2] {
    let files = ["pem", "key"].map(|e| dir.join(name).with_extension(e));
    let config = dir.join("openssl.cnf");
    let text = "[req]\ndistinguished_name=n\nx509_extensions=e\nprompt=no\n[n]\nCN=kiri\n\
                [e]\nsubjectAltName=IP:127.0.0.1\n";
    write(&config, text);
    let mut c = Command::new("openssl");
    c.args([
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
    ]);
    c.arg("-config").arg(config);
    let out = c.arg("-out").arg(&files[0]).arg("-keyout").arg(&files[1]);
    let out = out.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    files
}
/// What a store has, by digest, and how often it was called.
#[derive(Default)]
struct Shelf {
    results: BTreeMap<String, proto::ActionResult>,
    objects: BTreeMap<String, Vec<u8>>,
    calls: usize,
    /// The entries that somebody asked for.
    asked: BTreeSet<String>,
    /// So many more answers with contents, and then none.
    until: Option<usize>,
    /// How long each 64 KiB of something large take.
    pause: Duration,
    /// Of these something comes twice a second, and the end never does.
    held: BTreeSet<String>,
    /// Small ones, for which no answer ever comes.
    never: BTreeSet<String>,
    /// Whether it loses those as soon as somebody asks for them.
    loses: bool,
    /// What was sent to it and is too large for one message.
    sent: Vec<String>,
    silent: Silent,
}
/// A question for an entry that is not there, which gets no answer. Until somebody has given it
/// up, what is large comes as if it were held, so that something moves on the line.
#[derive(Default, PartialEq)]
enum Silent {
    #[default]
    No,
    /// The next one.
    Next,
    Asked,
}
/// Dropped with the question.
struct GivenUp(Arc<Mutex<Shelf>>);
impl Drop for GivenUp {
    fn drop(&mut self) {
        self.0.lock().unwrap().silent = Silent::No;
    }
}
impl Shelf {
    fn large(&self) -> BTreeSet<String> {
        let large = self
            .objects
            .iter()
            .filter(|(_, data)| data.len() > 10 << 20);
        large.map(|(hash, _)| hash.clone()).collect()
    }
}
/// Contents that are too large for one answer.
struct Large(Arc<Mutex<Shelf>>);
fn named(resource: &str) -> String {
    let hash = |part: &&str| part.len() == 64;
    resource.split('/').find(hash).unwrap().into()
}
type Later<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;
impl tonic::server::ServerStreamingService<proto::Read> for Large {
    type Response = proto::Chunk;
    type ResponseStream =
        std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<proto::Chunk, Status>> + Send>>;
    type Future = std::future::Ready<Result<tonic::Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, q: tonic::Request<proto::Read>) -> Self::Future {
        let all = Arc::clone(&self.0);
        let mut shelf = self.0.lock().unwrap();
        let name = named(&q.into_inner().resource);
        let Some(data) = shelf.objects.get(&name) else {
            return std::future::ready(Err(Status::not_found("")));
        };
        let held = shelf.held.contains(&name);
        let parts: Vec<_> = data.chunks(1 << 16).map(<[u8]>::to_vec).collect();
        if held && shelf.loses {
            shelf.objects.remove(&name);
        }
        let last = parts.len() - 1;
        let parts = futures_util::stream::iter(parts.into_iter().enumerate());
        let parts = parts.then(move |(n, data)| {
            let all = Arc::clone(&all);
            async move {
                let silent = || all.lock().unwrap().silent != Silent::No;
                let pause = match held || silent() {
                    true => Duration::from_millis(500),
                    false => all.lock().unwrap().pause,
                };
                tokio::time::sleep(pause).await;
                if held && n == last {
                    std::future::pending::<()>().await;
                }
                Ok(proto::Chunk { data })
            }
        });
        std::future::ready(Ok(tonic::Response::new(Box::pin(parts))))
    }
}
impl tonic::server::ClientStreamingService<proto::Write> for Large {
    type Response = proto::Written;
    type Future = Later<Result<tonic::Response<proto::Written>, Status>>;
    fn call(&mut self, q: tonic::Request<tonic::Streaming<proto::Write>>) -> Self::Future {
        let shelf = Arc::clone(&self.0);
        Box::pin(async move {
            let parts: Vec<_> = q.into_inner().try_collect().await?;
            let data = parts
                .iter()
                .flat_map(|p| p.data.clone())
                .collect::<Vec<_>>();
            let committed = data.len() as i64;
            let name = named(&parts[0].resource);
            let mut shelf = shelf.lock().unwrap();
            shelf.sent.push(name.clone());
            shelf.objects.insert(name, data);
            Ok(tonic::Response::new(proto::Written { committed }))
        })
    }
}
/// What is there, and how long the answer takes.
struct Entry<F>(F);
impl<I, O, F> tonic::server::UnaryService<I> for Entry<F>
where
    O: Send + 'static,
    F: FnMut(I) -> (Option<O>, Option<(Duration, GivenUp)>),
{
    type Response = O;
    type Future = Later<Result<tonic::Response<O>, Status>>;
    fn call(&mut self, q: tonic::Request<I>) -> Self::Future {
        let (found, silent) = (self.0)(q.into_inner());
        Box::pin(async move {
            if let Some((time, _given_up)) = silent {
                tokio::time::sleep(time).await;
            }
            found.map(tonic::Response::new).ok_or(Status::not_found(""))
        })
    }
}
/// None: it is not there.
struct Answer<F>(F);
impl<I, O, F: FnMut(I) -> Option<O>> tonic::server::UnaryService<I> for Answer<F> {
    type Response = O;
    type Future = std::future::Ready<Result<tonic::Response<O>, Status>>;
    fn call(&mut self, q: tonic::Request<I>) -> Self::Future {
        let answer = (self.0)(q.into_inner()).ok_or(Status::not_found(""));
        std::future::ready(answer.map(tonic::Response::new))
    }
}
fn store_over_tls([certificate, key]: &[PathBuf; 2]) -> (Runtime, String, Arc<Mutex<Shelf>>) {
    use hyper::{body::Incoming, server::conn::http2, service::service_fn, Request};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::TlsAcceptor;
    use tonic::{codec::ProstCodec, server::Grpc};

    let certificate = CertificateDer::from_pem_file(certificate).unwrap();
    let key = PrivateKeyDer::from_pem_file(key).unwrap();
    #[allow(deprecated)] // The newer way needs a larger library for the same.
    let config = ServerConfig::builder();
    let mut config = config
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tls = TlsAcceptor::from(Arc::new(config));
    let shelf = Arc::<Mutex<Shelf>>::default();

    let answer = |q: Request<Incoming>, shelf: Arc<Mutex<Shelf>>| async move {
        let hash = |d: Option<proto::Digest>| d.unwrap().hash;
        let has = || shelf.lock().unwrap();
        has().calls += 1;
        let hangs = q.uri().path().ends_with("/BatchReadBlobs") && {
            let left = &mut has().until;
            let hangs = *left == Some(0);
            *left = left.map(|n| n.saturating_sub(1));
            hangs
        };
        if hangs {
            std::future::pending::<()>().await;
        }
        macro_rules! reply {
            ($f:expr) => {
                Grpc::new(ProstCodec::default()).unary(Answer($f), q).await
            };
        }
        let method = q.uri().path().rsplit('/').next().unwrap().to_owned();
        let answer = match &*method {
            "GetActionResult" => {
                let asked = |q: proto::Get| {
                    let entry = hash(q.action);
                    let mut has = has();
                    has.asked.insert(entry.clone());
                    let found = has.results.get(&entry).cloned();
                    let silent = found.is_none() && has.silent == Silent::Next;
                    if silent {
                        has.silent = Silent::Asked;
                    }
                    (
                        found,
                        silent.then(|| (Duration::MAX, GivenUp(Arc::clone(&shelf)))),
                    )
                };
                Grpc::new(ProstCodec::default())
                    .unary(Entry(asked), q)
                    .await
            }
            "UpdateActionResult" => reply!(|q: proto::Update| {
                let result = q.result.unwrap();
                has().results.insert(hash(q.action), result.clone());
                Some(result)
            }),
            "FindMissingBlobs" => reply!(|mut q: proto::Many| {
                q.digests.retain(|d| !has().objects.contains_key(&d.hash));
                Some(proto::Missing { digests: q.digests })
            }),
            "BatchUpdateBlobs" => reply!(|q: proto::BatchUpdate| {
                let put = |i: proto::WriteItem| {
                    has().objects.insert(hash(i.digest.clone()), i.data);
                    let (digest, status) = (i.digest, None);
                    proto::WriteStatus { digest, status }
                };
                let items = q.items.into_iter().map(put).collect();
                Some(proto::BatchUpdateResponse { items })
            }),
            "BatchReadBlobs" => {
                let read = |q: proto::Many| {
                    let has = has();
                    let get = |d: &proto::Digest| {
                        Some(proto::ReadItem {
                            data: has.objects.get(&d.hash)?.clone(),
                            digest: Some(d.clone()),
                            ..Default::default()
                        })
                    };
                    let items = q.digests.iter().map(get).collect::<Option<_>>();
                    let any =
                        |some: &BTreeSet<String>| q.digests.iter().any(|d| some.contains(&d.hash));
                    // Something small comes late.
                    let late = any(&has.held).then_some(Duration::from_secs(2));
                    let late = any(&has.never).then_some(Duration::MAX).or(late);
                    let found = items.map(|items| proto::BatchReadResponse { items });
                    (found, late.map(|time| (time, GivenUp(Arc::clone(&shelf)))))
                };
                Grpc::new(ProstCodec::default()).unary(Entry(read), q).await
            }
            "Read" => {
                let large = Large(Arc::clone(&shelf));
                Grpc::new(ProstCodec::default())
                    .server_streaming(large, q)
                    .await
            }
            "Write" => {
                let large = Large(Arc::clone(&shelf));
                Grpc::new(ProstCodec::default())
                    .client_streaming(large, q)
                    .await
            }
            _ => Status::unimplemented(method).into_http(),
        };
        Ok::<_, std::convert::Infallible>(answer)
    };
    let rt = Runtime::new().unwrap();
    let server = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"));
    let server = server.unwrap();
    let url = format!("grpcs://{}", server.local_addr().unwrap());
    let given = Arc::clone(&shelf);
    rt.spawn(async move {
        while let Ok((line, _)) = server.accept().await {
            let (tls, shelf) = (tls.clone(), Arc::clone(&given));
            tokio::spawn(async move {
                let Ok(line) = tls.accept(line).await else {
                    return;
                };
                let answer = service_fn(|q| answer(q, Arc::clone(&shelf)));
                let serve = http2::Builder::new(TokioExecutor::new());
                let _ = serve.serve_connection(TokioIo::new(line), answer).await;
            });
        }
    });
    (rt, url, shelf)
}
#[test]
fn a_store_over_tls_needs_a_certificate_that_is_trusted() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    let dir = b.app.parent().unwrap();
    let good = certificate(dir, "good");
    let other = certificate(dir, "other");
    let (_rt, url, shelf) = store_over_tls(&good);
    // Each build comes from a machine of its own.
    let build = |machine: &str, trusted: &Path| {
        let _ = fs::remove_file(&b.log);
        let mut c = kiri(&b.app);
        c.arg("build").env("KIRI_STORE_URL", &url);
        c.env("SSL_CERT_FILE", trusted).env_remove("SSL_CERT_DIR");
        c.env("XDG_CACHE_HOME", dir.join(machine));
        let out = c.env("KIRI_NATIVE_METRICS", &b.log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        b.settle(1);
        (told(&out.stderr), b.count("library_hit"))
    };
    let (said, hits) = build("first", &other[0]);
    assert!(
        said.len() == 1 && said[0].contains("certificate"),
        "{said:?}"
    );
    assert_eq!((hits, shelf.lock().unwrap().calls), (0, 0));
    assert_eq!(build("second", &good[0]), (vec![], 0));
    assert!(!shelf.lock().unwrap().results.is_empty());
    assert_eq!(build("third", &good[0]), (vec![], 1));
}
/// Builds in CI of a package with two more, each on a machine of its own.
struct Machines {
    b: Beside,
    shelf: Arc<Mutex<Shelf>>,
    url: String,
    trusted: PathBuf,
    _rt: Runtime,
}
/// The entry of the hint, and what it says.
type Hint = (String, serde_json::Value);
/// The record that each entry in it leads to.
fn led(hint: &Hint) -> BTreeMap<String, serde_json::Value> {
    let results = hint.1["results"].as_array().unwrap().iter();
    let led = results.map(|r| (r["entry"]["hash"].to_string(), r["record"].clone()));
    led.collect()
}
impl Machines {
    fn new() -> Self {
        let b = Beside::new("[dependencies]\nupper={path='upper'}\n");
        for (name, more) in [("upper", "leaf={path='../leaf'}"), ("leaf", "")] {
            let toml = b.app.join(name).join("Cargo.toml");
            package(&b.app.join(name), name, &format!("[dependencies]\n{more}"));
            let text = fs::read_to_string(&toml).unwrap();
            write(&toml, &text.replace("[workspace]\n", ""));
        }
        write(&b.app.join("src/lib.rs"), "pub use upper::VALUE;");
        write(&b.app.join("upper/src/lib.rs"), "pub use leaf::VALUE;");
        let good = certificate(b.app.parent().unwrap(), "good");
        let (_rt, url, shelf) = store_over_tls(&good);
        let [trusted, _] = good;
        let new = Self {
            b,
            shelf,
            url,
            trusted,
            _rt,
        };
        new.value(1);
        new
    }
    fn value(&self, n: u32) {
        let text = format!("pub const VALUE: u32 = {n};");
        write(&self.b.app.join("leaf/src/lib.rs"), &text);
    }
    fn command(&self, target: &str) -> Command {
        let mut c = kiri(&self.b.app);
        // Cargo compiles in another way with CI.
        c.arg("build")
            .env("CI", "true")
            .env("CARGO_INCREMENTAL", "0");
        c.env("KIRI_STORE_URL", &self.url);
        c.env("SSL_CERT_FILE", &self.trusted)
            .env_remove("SSL_CERT_DIR");
        c.env("KIRI_NATIVE_METRICS", &self.b.log);
        let beside = |n: &str| self.b.app.with_file_name(n);
        c.env("CARGO_TARGET_DIR", beside(target));
        c.env("XDG_CACHE_HOME", beside(&format!("cache-{target}")));
        c
    }
    /// With an empty target folder. How many commands were restored, how many bytes were here
    /// before that, and what `kiri` said.
    fn build(&self) -> (usize, u64, Vec<String>) {
        let _ = fs::remove_file(&self.b.log);
        for n in ["target", "cache-target"] {
            let _ = fs::remove_dir_all(self.b.app.with_file_name(n));
        }
        self.kept()
    }
    fn kept(&self) -> (usize, u64, Vec<String>) {
        let before = self.b.count("session");
        let out = self.command("target").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("a session does not end", || {
            self.b.count("session") > before
        });
        self.nothing_is_left("target");
        let session = events(&self.b.log).pop().unwrap();
        let early = session["early_bytes"].as_u64().unwrap();
        let mut said = told(&out.stderr);
        said.retain(|s| !s.contains(" to the store"));
        (self.b.count("library_hit"), early, said)
    }
    /// The command that compiles `package`, as the hint names it, and the large contents that it
    /// makes. The store is empty before and after.
    fn alone(&self, package: &str) -> (serde_json::Value, BTreeSet<String>) {
        let _ = fs::remove_file(&self.b.log);
        let out = self
            .command("target")
            .args(["-p", package])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("a session does not end", || self.b.count("session") == 1);
        let hint = self.hint().1;
        let took = hint["took"].as_array().unwrap();
        assert_eq!(took.len(), 1);
        let mut shelf = self.shelf.lock().unwrap();
        let large = shelf.large();
        shelf.results.clear();
        shelf.objects.clear();
        (took[0][0].clone(), large)
    }
    /// The next build is told that the leaf takes `leaf` milliseconds and each other an hour.
    fn say_times(&self, command: &serde_json::Value, leaf: u32) -> Hint {
        let (entry, mut hint) = self.hint();
        let all = hint["took"].as_array_mut().unwrap();
        let times = |t: &serde_json::Value| t[0] == *command;
        assert_eq!((all.len(), all.iter().filter(|t| times(t)).count()), (3, 1));
        for t in all {
            t[1] = if times(t) { leaf } else { 3_600_000 }.into();
        }
        self.say(&(entry.clone(), hint.clone()));
        (entry, hint)
    }
    /// What was fetched early goes with its session.
    fn nothing_is_left(&self, target: &str) {
        let cache = self.b.app.with_file_name(format!("cache-{target}"));
        let waiting = cache.join("kiri/waiting");
        eventually("something is left", || {
            fs::read_dir(&waiting).map_or(0, Iterator::count) == 0
        });
    }
    /// The library as rustc left it. Since 1.102 Cargo puts none beside the programs.
    fn made(&self) -> Vec<u8> {
        let mut folders = vec![self.b.app.with_file_name("target/debug")];
        let mut found = Vec::new();
        while let Some(folder) = folders.pop() {
            for e in fs::read_dir(folder).unwrap().flatten() {
                let name = e.file_name().into_string().unwrap();
                if e.file_type().unwrap().is_dir() {
                    folders.push(e.path());
                } else if name.starts_with("libapp-") && name.ends_with(".rlib") {
                    found.push(e.path());
                }
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        fs::read(&found[0]).unwrap()
    }
    fn hints(&self) -> Vec<Hint> {
        let shelf = self.shelf.lock().unwrap();
        let read = |hash: &str| Some(shelf.objects.get(hash)?.clone());
        let hint = |(entry, result): (&String, &proto::ActionResult)| {
            let record = read(&result.files.first()?.digest.as_ref()?.hash)?;
            let record: serde_json::Value = serde_json::from_slice(&record).ok()?;
            let file = record["files"].get(0)?;
            let text = read(file["contents"]["hash"].as_str()?)?;
            let text = (file["name"] == "hint").then(|| zstd::decode_all(&*text).unwrap())?;
            Some((entry.clone(), serde_json::from_slice(&text).unwrap()))
        };
        shelf.results.iter().filter_map(hint).collect()
    }
    fn hint(&self) -> Hint {
        let mut all = self.hints();
        assert_eq!(all.len(), 1);
        all.pop().unwrap()
    }
    /// Put `text` in place of what the hint says.
    fn replace(&self, entry: &str, text: Vec<u8>) {
        let mut shelf = self.shelf.lock().unwrap();
        let digest = |b: &Blob| proto::Digest {
            hash: b.hash.clone(),
            size: b.size as i64,
        };
        let at = |shelf: &Shelf| {
            let record = shelf.results[entry].files[0].digest.clone();
            record.unwrap().hash
        };
        let mut record: serde_json::Value =
            serde_json::from_slice(&shelf.objects[&at(&shelf)]).unwrap();
        let new = Blob::bytes(&text);
        record["files"][0]["contents"] = serde_json::to_value(&new).unwrap();
        shelf.objects.insert(new.hash, text);
        let record = serde_json::to_vec(&record).unwrap();
        let new = Blob::bytes(&record);
        let result = shelf.results.get_mut(entry).unwrap();
        result.files[0].digest = Some(digest(&new));
        shelf.objects.insert(new.hash, record);
    }
    fn say(&self, (entry, hint): &Hint) {
        let text = serde_json::to_vec(hint).unwrap();
        self.replace(entry, zstd::encode_all(&*text, 3).unwrap());
    }
}
/// A hint says how long its commands take, also if another request ran them.
#[test]
fn a_result_says_how_long_it_took() {
    let m = Machines::new();
    assert_eq!(m.build().0, 0);
    let first = m.hint();
    assert_eq!(first.1["took"].as_array().unwrap().len(), 3);
    // Another request, which finds everything.
    let other = || {
        let _ = fs::remove_file(&m.b.log);
        for n in ["target", "cache-target"] {
            let _ = fs::remove_dir_all(m.b.app.with_file_name(n));
        }
        let out = m.command("target").arg("--lib").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("a session does not end", || m.b.count("session") == 1);
        let (entry, hint) = m.hints().into_iter().find(|h| h.0 != first.0).unwrap();
        // It is as new again.
        m.shelf.lock().unwrap().results.remove(&entry);
        (m.b.count("library_hit"), hint["took"].clone())
    };
    assert_eq!(other(), (3, first.1["took"].clone()));
    // An older Kiri has stored no times, and a server may say anything.
    let all = |times: Option<proto::Times>| {
        let mut shelf = m.shelf.lock().unwrap();
        shelf
            .results
            .values_mut()
            .for_each(|r| r.times = times.clone());
    };
    for times in [None, Some(proto::Times::default())] {
        all(times);
        assert_eq!(other(), (3, serde_json::json!([])));
    }
}
#[test]
fn a_hint_brings_results_early_and_decides_nothing() {
    let m = Machines::new();
    assert_eq!(m.build(), (0, 0, vec![]));
    let (one, first) = (m.made(), m.hint());
    m.shelf.lock().unwrap().asked.clear();
    let (hits, early, said) = m.build();
    assert!(
        hits == 3 && early > 0 && said.is_empty(),
        "{early} {said:?}"
    );
    assert_eq!(m.made(), one);
    // The same as before is not stored again.
    assert_eq!(m.hint(), first);
    // A server that is full must see what was used.
    let shelf = m.shelf.lock().unwrap();
    let not_asked = |e: &&String| !shelf.asked.contains(*e);
    assert_eq!(shelf.results.keys().find(not_asked), None);
    assert!(shelf.results.len() >= 7);
    drop(shelf);

    // The hint of another source, in both directions. The first list of each command is that of
    // the hint, and it leads to nothing.
    m.value(2);
    assert_eq!(m.build().0, 0);
    let (two, second) = (m.made(), m.hint());
    assert!(two != one && second != first);
    m.value(1);
    let (hits, early, said) = m.build();
    assert!(
        hits == 3 && early > 0 && said.is_empty(),
        "{early} {said:?}"
    );
    assert_eq!(m.made(), one);
    m.value(2);
    m.say(&first);
    assert_eq!(m.build().0, 3);
    assert_eq!(m.made(), two);
}
/// Nothing is fetched that this source cannot use, and everything else is.
#[test]
fn after_an_edit_the_hint_brings_only_what_is_the_same() {
    let m = Machines::new();
    // Another one beside the others.
    let other = m.b.app.join("other");
    package(&other, "other", "");
    let toml = fs::read_to_string(other.join("Cargo.toml")).unwrap();
    write(
        &other.join("Cargo.toml"),
        &toml.replace("[workspace]\n", ""),
    );
    write(&other.join("src/lib.rs"), "pub const OTHER: u32 = 1;");
    let toml = m.b.app.join("Cargo.toml");
    let text = fs::read_to_string(&toml).unwrap() + "other={path='other'}\n";
    write(&toml, &text);
    assert_eq!(m.build().0, 0);
    // The list of what a command read comes all the same. It is short, and a library is not.
    let none_unused = || {
        let session = events(&m.b.log).pop().unwrap();
        let unused = session["early_unused"].as_u64().unwrap();
        let shelf = m.shelf.lock().unwrap();
        let lists = shelf.objects.values().filter(|o| o.starts_with(b"{"));
        let lists: usize = lists.map(|o| o.len()).sum();
        println!("{unused} bytes unused, all lists have {lists}");
        unused <= lists as u64
    };
    let (hits, all, _) = m.build();
    assert!(hits == 4 && none_unused(), "{hits}");
    // What stands on it is made of it, though its own files are the same.
    m.value(2);
    let (hits, early, _) = m.build();
    assert!(hits == 1 && none_unused(), "{hits}");
    assert!(0 < early && early < all, "{early} {all}");
    // A build of this source again has it all.
    assert!(m.build().0 == 4 && none_unused());
    // The one on top.
    write(
        &m.b.app.join("src/lib.rs"),
        "pub use upper::VALUE; pub fn f() {}",
    );
    let (hits, most, _) = m.build();
    assert!(hits == 3 && none_unused(), "{hits}");
    assert!(early < most, "{early} {most}");
    assert!(m.build().0 == 4 && none_unused());

    // What a build script makes. The library then finds something else in the same place.
    let script = |n: u32| {
        let made = format!("pub const OTHER: u32 = {n};");
        let text = format!(
            "fn main() {{ let out = std::env::var(\"OUT_DIR\").unwrap();
            std::fs::write(out + \"/made.rs\", \"{made}\").unwrap(); }}"
        );
        write(&other.join("build.rs"), &text);
    };
    script(2);
    let include = "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));";
    write(&other.join("src/lib.rs"), include);
    m.build();
    let whole = m.build();
    assert!(whole.0 == 5 && none_unused(), "{whole:?}");
    script(3);
    let (hits, some, _) = m.build();
    assert!(hits == 2 && none_unused(), "{hits}");
    assert!(0 < some && some < whole.1, "{some}");
    assert!(m.build().0 == 5 && none_unused());
    // Cargo gives what the manifest says to each command of the package.
    let toml = fs::read_to_string(other.join("Cargo.toml")).unwrap();
    let new = toml.replace("version='0.1.0'", "version='0.2.0'");
    assert_ne!(new, toml);
    write(&other.join("Cargo.toml"), &new);
    let (hits, some, _) = m.build();
    assert!(hits == 2 && none_unused(), "{hits}");
    assert!(0 < some && some < whole.1, "{some}");
}
#[test]
fn a_wrong_hint_costs_only_time() {
    let m = Machines::new();
    m.build();
    let (made, (entry, right)) = (m.made(), m.hint());
    let changed = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut hint = right.clone();
        change(&mut hint);
        (entry.clone(), hint)
    };
    let gone = serde_json::to_value(Blob::bytes(b"gone")).unwrap();
    // It names something that the store has dropped, for a command or for none.
    let dropped = changed(&|h| {
        let results = h["results"].as_array_mut().unwrap();
        results.iter_mut().for_each(|r| r["record"] = gone.clone());
    });
    let more = changed(&|h| {
        let contents = h["results"][0]["contents"].as_array_mut().unwrap();
        contents.insert(0, gone.clone());
    });
    // Every command is led to what belongs to another one.
    let mixed = changed(&|h| {
        let results = h["results"].as_array_mut().unwrap();
        let mut all: Vec<_> = results.iter().map(|r| r["record"].clone()).collect();
        all.rotate_left(1);
        let both = results.iter_mut().zip(all);
        both.for_each(|(r, other)| r["record"] = other);
    });
    // It would write elsewhere.
    let path = changed(&|h| h["results"][0]["record"]["hash"] = "../../../out".into());
    let huge = changed(&|h| h["results"][0]["record"]["size"] = (1u64 << 40).into());
    // It says that something was made of what there is not.
    let far = changed(&|h| {
        for r in h["results"].as_array_mut().unwrap() {
            r["files"] = serde_json::json!([1 << 20]);
            r["results"] = serde_json::json!([1 << 20]);
        }
    });
    for (what, hint) in [
        ("dropped", dropped),
        ("more", more),
        ("mixed", mixed),
        ("path", path),
        ("huge", huge),
        ("far", far),
    ] {
        m.say(&hint);
        let (hits, _, said) = m.build();
        assert!(hits == 3 && said.is_empty(), "{what}: {hits} {said:?}");
        assert!(m.made() == made, "{what}");
        // The next build has a right one.
        assert_eq!(
            led(&m.hint()),
            led(&(entry.clone(), right.clone())),
            "{what}"
        );
    }
    for text in [&b"nothing"[..], &[]] {
        m.replace(&entry, text.into());
        let (hits, _, said) = m.build();
        assert!(hits == 3 && said.is_empty(), "{hits} {said:?}");
        assert!(m.made() == made);
    }
    // What a command needs is gone too, so that one is compiled.
    let library = Blob::bytes(&made).hash;
    m.shelf.lock().unwrap().objects.remove(&library).unwrap();
    let (hits, _, said) = m.build();
    assert!(hits == 2 && said.is_empty(), "{hits} {said:?}");
    assert!(m.made() == made);
}
#[test]
fn a_store_that_hangs_during_the_hint_costs_seconds() {
    let m = Machines::new();
    m.build();
    let made = m.made();
    // The hint takes two answers.
    m.shelf.lock().unwrap().until = Some(2);
    let start = Instant::now();
    let (_, _, said) = m.build();
    let limit = Duration::from_secs(20);
    assert!(start.elapsed() < limit, "{:?}", start.elapsed());
    assert!(
        said.iter().any(|s| s.contains("shared store problem")),
        "{said:?}"
    );
    assert!(m.b.count("library_store_error") > 0);
    // The first that waits finds it out for all. It is not a line that is too slow for one.
    assert_eq!(m.b.count("library_skipped"), 0);
    assert!(m.made() == made);
}
/// On a line that is slow enough to give something up, and with something large to decide about.
#[test]
fn a_hint_that_lies_costs_only_time() {
    let m = Machines::new();
    write(&m.b.app.join("leaf/src/bytes"), &"kiri".repeat(3 << 20));
    let bytes = "pub static BYTES: &[u8] = include_bytes!(\"bytes\");";
    let text = format!("{bytes} pub const VALUE: u32 = 1;");
    write(&m.b.app.join("leaf/src/lib.rs"), &text);
    m.build();
    let (made, right) = (m.made(), m.hint());
    // 64 KB in this time, and two large files at once: about 10 MB a second.
    m.shelf.lock().unwrap().pause = Duration::from_millis(12);
    let times = |h: &mut serde_json::Value, ms: u64| {
        let all = h["took"].as_array_mut().unwrap();
        all.iter_mut().for_each(|t| t[1] = ms.into());
    };
    let each = |h: &mut serde_json::Value, of: &str, what: &dyn Fn(usize) -> serde_json::Value| {
        let all = h["results"].as_array_mut().unwrap();
        (0..).zip(all).for_each(|(n, r)| r[of] = what(n));
    };
    type Lie<'a> = (&'a str, &'a dyn Fn(&mut serde_json::Value));
    let lies: [Lie; 5] = [
        ("no time", &|h| times(h, 0)),
        ("for ever", &|h| times(h, u64::MAX)),
        ("in a circle", &|h| {
            times(h, 1);
            each(h, "results", &|n| serde_json::json!([n, (n + 1) % 6, 0]));
        }),
        ("of nothing", &|h| {
            times(h, 1);
            each(h, "results", &|_| serde_json::json!([usize::MAX]));
        }),
        ("large", &|h| {
            for r in h["results"].as_array_mut().unwrap() {
                let gone = serde_json::json!({"hash": "a".repeat(64), "size": u64::MAX / 2});
                r["contents"].as_array_mut().unwrap().push(gone);
            }
        }),
    ];
    let mut skipped = 0;
    for (what, lie) in lies {
        let (entry, mut hint) = right.clone();
        lie(&mut hint);
        m.say(&(entry, hint));
        let (hits, _, said) = m.build();
        let given_up = m.b.count("library_skipped");
        skipped += given_up;
        assert!(said.is_empty(), "{what}: {said:?}");
        assert_eq!(hits + given_up, 3, "{what}");
        assert!(m.made() == made, "{what}");
        // The next build has a right one.
        assert_eq!(led(&m.hint()), led(&right), "{what}");
    }
    assert!(skipped > 0, "nothing was decided");
}
/// It never sends one small object, on a line that is idle: from the beginning, or as soon as what
/// is large is given up.
#[test]
fn a_server_that_never_sends_something_small_costs_seconds() {
    for (is_idle, answers_again) in [(true, false), (true, true), (false, false), (false, true)] {
        let m = Machines::new();
        let size = if is_idle { 1 } else { 3 << 20 };
        write(&m.b.app.join("leaf/src/bytes"), &"kiri".repeat(size));
        let bytes = "pub static BYTES: &[u8] = include_bytes!(\"bytes\");";
        let text = format!("{bytes} pub const VALUE: u32 = 1;");
        write(&m.b.app.join("leaf/src/lib.rs"), &text);
        let (leaf, large) = m.alone("leaf");
        m.build();
        m.say_times(&leaf, if is_idle { 3_600_000 } else { 1 });
        let has_list = |o: &Vec<u8>| String::from_utf8_lossy(o).contains("leaf/src/bytes");
        let mut shelf = m.shelf.lock().unwrap();
        let lists = shelf.objects.iter().filter(|(_, o)| has_list(o));
        let lists = lists.map(|(n, _)| n.clone());
        shelf.never = lists.filter(|n| !large.contains(n)).collect();
        assert!(!shelf.never.is_empty());
        shelf.held = large;
        drop(shelf);
        // This one is new, and has to be stored.
        let text = "pub use upper::VALUE; pub const NEW: u32 = 2;";
        write(&m.b.app.join("src/lib.rs"), text);
        let shelf = Arc::clone(&m.shelf);
        let again = std::thread::spawn(move || {
            if answers_again {
                std::thread::sleep(Duration::from_secs(5));
                shelf.lock().unwrap().never.clear();
            }
        });
        let start = Instant::now();
        let (_, _, said) = m.build();
        let took = start.elapsed();
        again.join().unwrap();
        let (made, what) = (
            m.made(),
            format!("{is_idle} {answers_again} {took:?} {said:?}"),
        );
        assert!(took < Duration::from_secs(20), "{what}");
        let mut shelf = m.shelf.lock().unwrap();
        (shelf.held, shelf.never) = Default::default();
        drop(shelf);
        // What was made has been stored.
        let (hits, _, _) = m.build();
        // A library that it makes as quickly as it comes it may make.
        let all = hits + m.b.count("library_skipped");
        assert_eq!((all, m.b.count("library_miss")), (3, 0), "{what}");
        assert!(m.made() == made, "{what}");
        m.shelf.lock().unwrap().results.clear();
        m.build();
        assert!(m.made() == made, "{what}");
    }
}
/// Two commands wait on a connection that hangs, and give up one after the other. By then the
/// store can be back.
#[test]
fn a_store_that_is_back_is_not_lost_to_an_earlier_question() {
    let m = Machines::new();
    // What `other` is built on is restored first, so that its question comes later.
    let others = ["other", "first", "second", "third"];
    let needs = |name: &str| format!("[dependencies]\n{name}={{path='../{name}'}}");
    for (n, name) in others.iter().enumerate() {
        let needs = others.get(n + 1).map_or(String::new(), |n| needs(n));
        package(&m.b.app.join(name), name, &needs);
        let toml = m.b.app.join(name).join("Cargo.toml");
        let text = fs::read_to_string(&toml).unwrap();
        write(&toml, &text.replace("[workspace]\n", ""));
        write(&m.b.app.join(name).join("src/lib.rs"), "");
    }
    let toml = m.b.app.join("Cargo.toml");
    let text = fs::read_to_string(&toml).unwrap();
    let both = "[dependencies]\nother={path='other'}";
    write(&toml, &text.replace("[dependencies]", both));
    for name in ["leaf", "other"] {
        write(&m.b.app.join(name).join("src/bytes"), "kiri");
        let text = "pub const BYTES: &[u8] = include_bytes!(\"bytes\"); pub const VALUE: u32 = 1;";
        write(&m.b.app.join(name).join("src/lib.rs"), text);
    }
    m.build();
    let hint = m.hint().0;
    let mut shelf = m.shelf.lock().unwrap();
    // Each command asks for itself.
    shelf.results.remove(&hint);
    let has_list = |o: &Vec<u8>| String::from_utf8_lossy(o).contains("/src/bytes");
    let lists = shelf.objects.iter().filter(|(_, o)| has_list(o));
    shelf.never = lists.map(|(n, _)| n.clone()).collect();
    drop(shelf);
    let (_, _, said) = m.build();
    assert_eq!(m.b.count("library_store_error"), 2);
    // What they made instead is stored. Another one can run too: while the store is being taken
    // back, nobody asks it.
    let stored = events(&m.b.log).into_iter();
    let stored = stored.filter(|e| e["phase"] == "library_published");
    let stored: BTreeSet<_> = stored
        .map(|e| e["crate"].as_str().unwrap().to_owned())
        .collect();
    let both = ["leaf", "other"].map(str::to_owned).into();
    assert!(stored.is_superset(&both), "{stored:?} {said:?}");
    assert_eq!(m.b.count("library_local"), 0, "{said:?}");
}
/// The store has everything. On a slow line one library would come later than it is compiled.
#[test]
fn a_command_does_not_wait_for_what_it_makes_sooner() {
    let m = Machines::new();
    let large = |n: u32| {
        write(&m.b.app.join("leaf/src/bytes"), &"kiri".repeat(3 << 20));
        let bytes = "pub static BYTES: &[u8] = include_bytes!(\"bytes\");";
        let text = format!("{bytes} pub const VALUE: u32 = {n};");
        write(&m.b.app.join("leaf/src/lib.rs"), &text);
    };
    large(1);
    let (leaf, large_files) = m.alone("leaf");
    assert_eq!(m.build(), (0, 0, vec![]));
    let (made, hint) = (m.made(), m.hint());
    let stored = || {
        let shelf = m.shelf.lock().unwrap();
        let objects: Vec<_> = shelf.objects.keys().cloned().collect();
        (objects, shelf.results.len())
    };
    m.say_times(&leaf, 1);
    let before = stored();
    // Also if it gives up before it knows what it was to fetch: at the list of its inputs.
    let has_list = |o: &Vec<u8>| String::from_utf8_lossy(o).contains("leaf/src/bytes");
    let shelf = m.shelf.lock().unwrap();
    let lists = shelf.objects.iter().filter(|(_, o)| has_list(o));
    let lists: BTreeSet<_> = lists.map(|(n, _)| n.clone()).collect();
    drop(shelf);
    assert!(!lists.is_subset(&large_files));
    for held in [large_files.clone(), &large_files | &lists] {
        // That it ends shows that nobody waited.
        m.shelf.lock().unwrap().held = held;
        m.shelf.lock().unwrap().sent.clear();
        let (hits, _, said) = m.build();
        // Those above it find their results.
        assert!(hits == 2 && said.is_empty(), "{hits} {said:?}");
        let skipped = |e: &serde_json::Value| e["phase"] == "library_skipped";
        let skipped: Vec<_> = events(&m.b.log).into_iter().filter(skipped).collect();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["crate"], "leaf");
        assert!(skipped[0]["reason"].as_str().unwrap().contains("longer"));
        assert!(skipped[0]["left_bytes"].as_u64().unwrap() > 0);
        for other in ["library_miss", "library_store_error", "library_local"] {
            assert_eq!(m.b.count(other), 0, "{other}");
        }
        assert!(m.made() == made);
        // Nothing is stored again, and the next build is told of all that is there.
        assert_eq!(led(&m.hint()), led(&hint));
        assert_eq!(stored(), before);
        assert!(m.shelf.lock().unwrap().sent.is_empty());
    }
    m.shelf.lock().unwrap().held = large_files.clone();

    // The server loses some of it meanwhile. Then it is stored again.
    m.shelf.lock().unwrap().loses = true;
    m.build();
    assert_eq!(m.b.count("library_skipped"), 1);
    let now = stored().0;
    assert!(before.0.iter().all(|o| now.contains(o)));
    m.shelf.lock().unwrap().loses = false;

    // Without a hint, the store says how long it took.
    let mut held = m.shelf.lock().unwrap();
    let shelf = &mut *held;
    shelf.results.remove(&hint.0);
    let timed = shelf.results.values_mut().filter(|r| r.times.is_some());
    for r in timed {
        let record = &shelf.objects[&r.files[0].digest.as_ref().unwrap().hash];
        let record = String::from_utf8_lossy(record);
        let large = large_files.iter().any(|f| record.contains(f));
        let hour = Duration::from_secs(3600);
        r.times = Some(proto::Times::of(if large { Duration::ZERO } else { hour }));
    }
    drop(held);
    assert_eq!((m.build().0, m.b.count("library_skipped")), (2, 1));
    assert!(m.made() == made);

    // With workers it does not cost what it took here. About 1 MB a second, for 25 MB.
    let mut shelf = m.shelf.lock().unwrap();
    (shelf.held, shelf.pause) = (BTreeSet::new(), Duration::from_millis(60));
    drop(shelf);
    let _ = fs::remove_file(&m.b.log);
    for n in ["target", "cache-target"] {
        let _ = fs::remove_dir_all(m.b.app.with_file_name(n));
    }
    let out = m
        .command("target")
        .env("KIRI_REMOTE", "on")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    eventually("a session does not end", || m.b.count("session") == 1);
    assert_eq!(
        (m.b.count("library_hit"), m.b.count("library_skipped")),
        (3, 0)
    );

    // What has changed is a miss as always.
    large(2);
    assert_eq!(m.build().0, 0);
    assert!(m.made() != made);
    m.shelf.lock().unwrap().pause = Duration::ZERO;
    large(1);
    // This build runs nothing, and its hint is a new one. It still says how long all of it takes.
    let before = m.say_times(&leaf, 3_600_000);
    assert_eq!(m.build().0, 3);
    assert!(m.made() == made);
    let after = m.hint();
    assert_ne!(led(&after), led(&before));
    assert_eq!(after.1["took"], before.1["took"]);
    m.say_times(&leaf, 1);
    m.shelf.lock().unwrap().held = large_files;
    assert_eq!((m.build().0, m.b.count("library_skipped")), (2, 1));
}
/// On a slow line the next machine would not load it, so nobody waits until it is stored.
#[test]
fn a_build_does_not_wait_for_state_that_is_not_worth_a_load() {
    let m = Machines::new();
    // Something that takes a while to fetch, so that the speed is known.
    write(&m.b.app.join("leaf/src/bytes"), &"kiri".repeat(3 << 20));
    let bytes = "pub static BYTES: &[u8] = include_bytes!(\"bytes\");";
    let leaf = format!("{bytes} pub const VALUE: u32 = 1;");
    write(&m.b.app.join("leaf/src/lib.rs"), &leaf);
    // It is beside the program, which would get a new key if it were made again.
    let toml = m.b.app.join("Cargo.toml");
    let text = fs::read_to_string(&toml).unwrap();
    let text = text.replace("upper={path='upper'}", "");
    let text = text.replace("[workspace]", "[workspace]\nmembers=['upper', 'leaf']");
    write(&toml, &text);
    fs::remove_file(m.b.app.join("src/lib.rs")).unwrap();
    // State that nothing makes smaller, of a compile that takes a while.
    let mut random = vec![0; 4 << 20];
    let mut from = fs::File::open("/dev/urandom").unwrap();
    std::io::Read::read_exact(&mut from, &mut random).unwrap();
    fs::write(m.b.app.join("src/random"), random).unwrap();
    let edit = |n: u32| {
        let slow = "#[allow(long_running_const_eval)] const SLOW: u64 = { let (mut x, mut i) = (EDIT, 0); while i < 1_500_000 { x = x ^ (x << 1) ^ i; i += 1; } x };";
        let main = format!("static RANDOM: &[u8] = include_bytes!(\"random\"); const EDIT: u64 = {n}; {slow}\nfn main() {{ println!(\"{{}} {{}} {{}}\", EDIT, SLOW > 0, RANDOM[RANDOM.len() / 2] as u32 * 0); }}\n");
        write(&m.b.app.join("src/main.rs"), &main);
    };
    let build = |later: bool| {
        let _ = fs::remove_file(&m.b.log);
        for n in ["target", "cache-target"] {
            let _ = fs::remove_dir_all(m.b.app.with_file_name(n));
        }
        let mut c = m.command("target");
        c.arg("--workspace").env("CARGO_INCREMENTAL", "1");
        if later {
            c.env("KIRI_SAVE", "later");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("a session does not end", || m.b.count("session") == 1);
        let program = m.b.app.with_file_name("target/debug/app");
        let said = Command::new(program).output().unwrap().stdout;
        let mut all = events(&m.b.log);
        // That of the program.
        all.retain(|e| e["role"] == "bin" && e["crate"] == "app");
        (all, String::from_utf8(said).unwrap())
    };
    let named = |all: &[serde_json::Value], phase: &str| {
        let found = all.iter().find(|e| e["phase"] == phase);
        found.map(|e| e["reason"].as_str().unwrap_or_default().to_owned())
    };
    // Nobody knows the speed yet.
    edit(1);
    let (all, said) = build(false);
    assert!(named(&all, "state_stored").is_some(), "{all:?}");
    assert_eq!(said, "1 true 0\n");

    // About 600 KB a second.
    m.shelf.lock().unwrap().pause = Duration::from_millis(100);
    edit(2);
    let (all, said) = build(false);
    let why = named(&all, "state_not_stored").unwrap();
    assert!(why.starts_with("loading would take"), "{why}");
    // The result is there all the same.
    assert!(named(&all, "library_published").is_some(), "{all:?}");
    assert_eq!(said, "2 true 0\n");
    m.shelf.lock().unwrap().pause = Duration::ZERO;
    let (all, said) = build(false);
    assert!(named(&all, "library_hit").is_some(), "{all:?}");
    assert_eq!(said, "2 true 0\n");

    // The next machine goes on from older state.
    edit(3);
    let (all, said) = build(false);
    assert!(named(&all, "state_loaded").is_some(), "{all:?}");
    assert_eq!(said, "3 true 0\n");

    // Where nobody waits, it is stored on the same slow line.
    m.shelf.lock().unwrap().pause = Duration::from_millis(100);
    edit(4);
    let (all, said) = build(true);
    assert!(named(&all, "state_stored").is_some(), "{all:?}");
    assert_eq!(said, "4 true 0\n");
}
/// Each run of it would give other files, and all that is built on them a new key.
#[test]
fn what_a_build_script_made_is_waited_for() {
    let m = Machines::new();
    // To write this takes much less time than to fetch it, and nothing makes it smaller.
    let script = "use std::{env, fs, path::Path, time::SystemTime};
        fn main() {
            println!(\"cargo:rerun-if-changed=build.rs\");
            let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64 | 1;
            let out = env::var(\"OUT_DIR\").unwrap();
            fs::write(Path::new(&out).join(\"now\"), now.to_string()).unwrap();
            let mut n = now;
            let bytes = (0..1 << 20).flat_map(|_| {
                (n ^= n << 13, n ^= n >> 7, n ^= n << 17);
                n.to_le_bytes()
            });
            fs::write(Path::new(&out).join(\"bytes\"), bytes.collect::<Vec<_>>()).unwrap();
        }";
    write(&m.b.app.join("leaf/build.rs"), script);
    write(
        &m.b.app.join("leaf/src/lib.rs"),
        "pub const VALUE: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/now\"));",
    );
    m.build();
    let made = m.made();
    // About 2 MB a second.
    m.shelf.lock().unwrap().pause = Duration::from_millis(30);
    let (_, _, said) = m.build();
    assert!(said.is_empty(), "{said:?}");
    assert_eq!(m.b.count("script_hit"), 1);
    for other in ["script_published", "library_miss", "library_store_error"] {
        assert_eq!(m.b.count(other), 0, "{other}");
    }
    assert!(m.made() == made);
}
/// It may not be there, also if to make it was quicker than to wait for the answer.
#[test]
fn what_nobody_has_is_stored_after_a_question_that_was_given_up() {
    let m = Machines::new();
    let edit = |p: &str, from: &str, to: &str| {
        let text = fs::read_to_string(m.b.app.join(p)).unwrap();
        assert!(text.contains(from), "{text}");
        write(&m.b.app.join(p), &text.replace(from, to));
    };
    // Neither needs the other. One has something large, and the other a list that stays the
    // same after an edit, so that only the last question is open. What is larger still can be
    // there in pieces, and that would be one more question that nobody has an answer to.
    edit("upper/Cargo.toml", "leaf={path='../leaf'}", "");
    edit(
        "Cargo.toml",
        "upper={path='upper'}",
        "upper={path='upper'}\nleaf={path='leaf'}",
    );
    write(
        &m.b.app.join("src/lib.rs"),
        "pub use {leaf::BYTES, upper::VALUE};",
    );
    write(&m.b.app.join("leaf/src/bytes"), &"kiri".repeat(900 << 10));
    let bytes = "pub static BYTES: &[u8] = include_bytes!(\"bytes\");";
    write(&m.b.app.join("leaf/src/lib.rs"), bytes);
    write(
        &m.b.app.join("upper/src/lib.rs"),
        "mod part; pub use part::VALUE;",
    );
    let value = |n: u32| {
        let text = format!("pub const VALUE: u32 = {n};");
        write(&m.b.app.join("upper/src/part.rs"), &text);
    };
    value(1);
    let (upper, _) = m.alone("upper");
    m.build();
    // Less than the answer takes, and more than the list does.
    m.say_times(&upper, 2000);
    value(2);
    m.shelf.lock().unwrap().silent = Silent::Next;
    assert_eq!(m.build().0, 1);
    let skipped = |e: &serde_json::Value| e["phase"] == "library_skipped";
    let skipped: Vec<_> = events(&m.b.log).into_iter().filter(skipped).collect();
    assert_eq!(m.b.count("library_store_error"), 0);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["crate"], "upper");
    assert_eq!(m.build().0, 3);
    // The event doesn't say that the server has it.
    assert!(skipped[0]["reason"].as_str().unwrap().contains("answer"));
    assert!(skipped[0].get("left_bytes").is_none());
}
#[test]
fn what_is_here_is_not_fetched_from_the_server_again() {
    let m = Machines::new();
    m.build();
    let build = || {
        let _ = fs::remove_file(&m.b.log);
        let _ = fs::remove_dir_all(m.b.app.with_file_name("target"));
        // Without CI there is a local store too.
        let out = m.command("target").env_remove("CI").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("a session does not end", || m.b.count("session") == 1);
        let session = events(&m.b.log).pop().unwrap();
        assert!(session["early_bytes"].as_u64().unwrap() > 0);
        assert_eq!(m.b.count("library_hit"), 3);
    };
    let _ = fs::remove_dir_all(m.b.app.with_file_name("cache-target"));
    build();
    // From now on the server has no contents for anybody.
    m.shelf.lock().unwrap().until = Some(0);
    let calls = m.shelf.lock().unwrap().calls;
    build();
    assert_eq!(m.shelf.lock().unwrap().calls, calls);
}
#[test]
fn only_a_new_target_folder_has_a_hint() {
    let m = Machines::new();
    m.build();
    let before = m.hint();
    m.value(2);
    m.shelf.lock().unwrap().asked.clear();
    assert_eq!(m.kept().1, 0);
    assert!(!m.shelf.lock().unwrap().asked.contains(&before.0));
    assert_eq!(m.hint(), before);
}
#[test]
fn a_build_that_fails_or_ends_early_leaves_the_hint_as_it_is() {
    let m = Machines::new();
    m.build();
    let before = m.hint();
    write(&m.b.app.join("src/lib.rs"), "nothing");
    let (target, cache) = ("other", "cache-other");
    let mut c = m.command(target);
    c.env("CARGO_TARGET_DIR", m.b.app.with_file_name("target"));
    fs::remove_dir_all(m.b.app.with_file_name("target")).unwrap();
    assert!(!c.output().unwrap().status.success());
    m.nothing_is_left(target);
    assert_eq!(m.hint(), before);
    write(&m.b.app.join("src/lib.rs"), "pub use upper::VALUE;");

    // From a terminal it goes to all of them, while the contents are on their way.
    for n in ["target", cache] {
        fs::remove_dir_all(m.b.app.with_file_name(n)).unwrap();
    }
    m.shelf.lock().unwrap().until = Some(2);
    let mut c = m.command(target);
    c.env("CARGO_TARGET_DIR", m.b.app.with_file_name("target"));
    CommandExt::process_group(c.stderr(Stdio::null()), 0);
    let (mut child, session) = with_session(&mut c, &m.b.app);
    eventually("nothing is fetched", || {
        m.shelf.lock().unwrap().until == Some(0)
    });
    kill(&[-(child.id() as i32)], libc::SIGINT);
    assert!(!child.wait().unwrap().success());
    eventually("the session goes on", || !alive(&session.to_string()));
    m.nothing_is_left(target);
    m.shelf.lock().unwrap().until = None;
    assert_eq!(m.hint(), before);
}
#[test]
fn builds_at_the_same_time_each_have_a_hint() {
    let m = Machines::new();
    let both = |hits: usize| {
        let _ = fs::remove_file(&m.b.log);
        let all = ["one", "two"].map(|t| {
            for n in [t.to_owned(), format!("cache-{t}")] {
                let _ = fs::remove_dir_all(m.b.app.with_file_name(n));
            }
            m.command(t).stderr(Stdio::null()).spawn().unwrap()
        });
        for mut c in all {
            assert!(c.wait().unwrap().success());
        }
        eventually("a session does not end", || m.b.count("session") == 2);
        assert!(m.b.count("library_hit") >= hits);
        ["one", "two"].iter().for_each(|t| m.nothing_is_left(t));
    };
    both(0);
    assert_eq!(m.hints().len(), 2);
    both(6);
    let early = |e: serde_json::Value| Some(e["early_bytes"].as_u64()? > 0);
    let early: Vec<_> = events(&m.b.log).into_iter().filter_map(early).collect();
    assert_eq!(early, [true, true]);
}
/// It has compiled everything, and the test runs.
#[test]
fn a_build_says_that_its_session_ended_early() {
    let b = Beside::new("[[test]]\nname='t'\npath='t.rs'\nharness=false\n");
    let main = "fn main() {
        std::fs::write(\"runs\", \"\").unwrap();
        while std::path::Path::new(\"runs\").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }";
    write(&b.app.join("t.rs"), main);
    let runs = b.app.join("runs");
    for killed in [false, true] {
        let mut c = kiri(&b.app);
        let child = c
            .args(["test", "--test", "t"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        eventually("it does not run", || runs.exists());
        if killed {
            let session = child_of(&child, false).expect("it runs");
            kill(&[session.parse().unwrap()], libc::SIGKILL);
            eventually("the session stays", || !alive(&session));
        }
        fs::remove_file(&runs).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let line = "kiri: this build ran without the cache: the session ended early";
        assert_eq!(told(&out.stderr), if killed { vec![line] } else { vec![] });
    }
}

#[test]
fn one_session_serves_the_whole_build_and_then_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let app = dir.join("app");
    // `leaf` as if from crates.io, which Cargo does not compile incrementally.
    package(&app, "app", "[dependencies]\nleaf='0.1'\n");
    let vendored = format!(
        "[source.crates-io]\nreplace-with='here'\n[source.here]\ndirectory='{}'\n",
        dir.join("vendor").display()
    );
    write(&app.join(".cargo/config.toml"), &vendored);
    write(&app.join("src/main.rs"), "fn main() { leaf::f() }");
    let leaf = dir.join("vendor/leaf");
    package(&leaf, "leaf", "");
    write(&leaf.join("src/lib.rs"), "pub fn f() {}");
    write(&leaf.join(".cargo-checksum.json"), r#"{"files":{}}"#);
    // Who started Cargo, and which session each compile sees.
    let bin = dir.join("bin");
    let sysroot = Command::new("rustc").args(["--print", "sysroot"]).output();
    let sysroot = String::from_utf8(sysroot.unwrap().stdout).unwrap();
    let real = |tool| format!("{}/bin/{tool}", sysroot.trim());
    script(
        &bin.join("cargo"),
        &format!(
            "#!/bin/sh\n{2} >> {0}/parent\nexec {1} \"$@\"\n",
            dir.display(),
            real("cargo"),
            if cfg!(target_os = "macos") {
                "ps -o comm= -p $PPID"
            } else {
                "readlink /proc/$PPID/exe"
            }
        ),
    );
    script(
        &bin.join("rustc"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in *--out-dir*) test -S \"$KIRI_SESSION\" && echo \"$KIRI_SESSION\" >> {0}/compiles;; esac\nexec {1} \"$@\"\n",
            dir.display(),
            real("rustc")
        ),
    );
    let store = dir.join("store");
    fs::create_dir(&store).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    // Some versions of Cargo compile `app` in another way when CI is set, so the second
    // build may have to compile it again. The third finds everything.
    for (run, ci, compiles) in [(1, Some("true"), 2..=2), (2, None, 0..=1), (3, None, 0..=0)] {
        let log = dir.join(format!("events{run}"));
        let _ = fs::remove_dir_all(app.join("target"));
        let _ = fs::remove_file(dir.join("compiles"));
        let temporary = dir.join("tmp");
        let _ = fs::create_dir(&temporary);
        let mut build = kiri(&app);
        if let Some(ci) = ci {
            build.env("CI", ci);
        }
        let status = build
            .arg("build")
            .env("PATH", &path)
            .env("RUSTC", bin.join("rustc"))
            .env("KIRI_STORE_URL", format!("file://{}", store.display()))
            .env("KIRI_NATIVE_METRICS", &log)
            .env("TMPDIR", &temporary)
            .status()
            .unwrap();
        assert!(status.success());
        if run == 3 {
            // The session needs no name to come to its end.
            fs::remove_dir_all(&temporary).unwrap();
        }
        // With CI set, everything is in the store when the command returns.
        if ci.is_some() {
            let saved = events(&log);
            let leaf =
                |e: &&serde_json::Value| e["phase"] == "library_published" && e["crate"] == "leaf";
            assert_eq!(saved.iter().filter(leaf).count(), 1);
        }
        let session = || events(&log).into_iter().find(|e| e["phase"] == "session");
        eventually("the session does not end", || session().is_some());
        let session = session().unwrap();
        assert_eq!(session["served"], 2, "leaf and app");
        let pid = session["pid"].to_string();
        eventually("the session process stays", || !alive(&pid));
        let seen = fs::read_to_string(dir.join("compiles")).unwrap_or_default();
        let seen: Vec<_> = seen.lines().collect();
        assert!(compiles.contains(&seen.len()), "run {run}: {seen:?}");
        assert_eq!(session["restored"], 2 - seen.len());
        for endpoint in &seen {
            assert_eq!(*endpoint, seen[0]);
            eventually("the session leaves files", || !Path::new(endpoint).exists());
        }
        let parent = fs::read_to_string(dir.join("parent")).unwrap();
        for p in parent.lines() {
            let real = |p: &str| Path::new(p).canonicalize().unwrap();
            assert_eq!(real(p), real(KIRI));
        }
    }
    // Switched off, this is plain Cargo.
    let log = dir.join("events-off");
    fs::remove_dir_all(app.join("target")).unwrap();
    let status = kiri(&app)
        .arg("build")
        .env("KIRI", "off")
        .env("KIRI_STORE_URL", format!("file://{}", store.display()))
        .env("KIRI_NATIVE_METRICS", &log)
        .status()
        .unwrap();
    assert!(status.success() && !log.exists());
}

const SLEEPER: &str = r#"fn main() {
    let mut c = std::process::Command::new("sleep").arg("600").spawn().unwrap();
    std::fs::write("ids.new", format!("{} {}", std::process::id(), c.id())).unwrap();
    std::fs::rename("ids.new", "ids").unwrap();
    c.wait().unwrap();
}"#;

#[test]
fn a_signal_to_kiri_alone_ends_everything() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    package(
        &dir,
        "sleeper",
        "[[test]]\nname='t'\npath='t.rs'\nharness=false\n",
    );
    write(&dir.join("t.rs"), SLEEPER);
    let mut child = kiri(&dir)
        .args(["test", "--test", "t"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ids = dir.join("ids");
    eventually("the test does not start", || ids.exists());
    let ids = fs::read_to_string(ids).unwrap();
    let ids: Vec<_> = ids.split(' ').collect();
    assert!(ids.iter().all(|p| alive(p)));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    eventually("processes stay", || !ids.iter().any(|p| alive(p)));
}

/// It cannot pass that signal on.
/// Start this `kiri` command and find its session. A build can be over before `ps` answers, so
/// Cargo waits until then.
fn with_session(c: &mut Command, app: &Path) -> (Child, i32) {
    let (bin, go) = (app.with_file_name("bin"), app.with_file_name("go"));
    let _ = fs::remove_file(&go);
    let (wait, path) = (go.display(), std::env::var("PATH").unwrap());
    script(
        &bin.join("cargo"),
        &format!(
            "#!/bin/sh\nwhile [ ! -e '{wait}' ]; do sleep 0.02; done\nPATH='{path}'\nexec cargo \"$@\"\n"
        ),
    );
    let path = format!("{}:{path}", bin.display());
    let mut child = c.env("PATH", path).spawn().unwrap();
    let mut session = None;
    eventually("no session", || {
        let ended = child.try_wait().unwrap();
        assert!(ended.is_none(), "`kiri` ended at once: {ended:?}");
        session = child_of(&child, false);
        session.is_some()
    });
    write(&go, "");
    (child, session.unwrap().parse().unwrap())
}
/// The Cargo or the session that this `kiri` started.
fn child_of(kiri: &Child, cargo: bool) -> Option<String> {
    let mut all = Command::new("ps");
    all.args(["-ax", "-o", "pid=,ppid=,comm="]);
    let all = String::from_utf8(all.output().unwrap().stdout).unwrap();
    let kiri = kiri.id().to_string();
    let mut all = all
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>());
    let name = if cargo { "cargo" } else { "kiri" };
    let found = all.find(|p| p[1] == kiri && p[2].ends_with(name));
    Some(found?[0].to_owned())
}
fn kill(pids: &[i32], sig: i32) {
    for p in pids {
        unsafe { libc::kill(*p, sig) };
    }
}
/// `kiri test` with nothing to compile, and the processes of its test, which runs until they
/// are killed.
fn long_test(dir: &Path) -> (Child, Vec<i32>) {
    let test = "[[test]]\nname='t'\npath='t.rs'\nharness=false\n";
    package(dir, "sleeper", test);
    write(&dir.join("t.rs"), SLEEPER);
    let start = |more: &[&str]| {
        let mut c = kiri(dir);
        c.args(["test", "--test", "t"]).args(more);
        c.env("CI", "true").stderr(Stdio::null()).spawn().unwrap()
    };
    assert!(start(&["--no-run"]).wait().unwrap().success());
    let child = start(&[]);
    let ids = dir.join("ids");
    eventually("the test does not start", || ids.exists());
    let ids = fs::read_to_string(ids).unwrap();
    (child, ids.split(' ').map(|p| p.parse().unwrap()).collect())
}
#[test]
fn cargo_ends_with_kiri_when_everything_is_fresh() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, ids) = long_test(tmp.path());
    let (cargo, session) = (
        child_of(&child, true).expect("it runs"),
        child_of(&child, false).expect("it runs"),
    );
    child.kill().unwrap();
    child.wait().unwrap();
    eventually("Cargo stays", || !alive(&cargo));
    eventually("the session stays", || !alive(&session));
    kill(&ids, libc::SIGKILL);
}
/// The session hangs, as it can when a store does.
#[test]
fn a_signal_ends_kiri_while_it_waits_for_the_store() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let tmp = tempfile::tempdir().unwrap();
        let (mut child, ids) = long_test(tmp.path());
        let cargo = child_of(&child, true).expect("it runs");
        let session = [child_of(&child, false).expect("it runs").parse().unwrap()];
        kill(&session, libc::SIGSTOP);
        kill(&ids, libc::SIGKILL);
        eventually("Cargo stays", || !alive(&cargo));
        sleep(Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none(), "it did not wait");
        kill(&[child.id() as i32], sig);
        eventually("kiri stays", || child.try_wait().unwrap().is_some());
        assert_eq!(child.wait().unwrap().signal(), Some(sig));
        kill(&session, libc::SIGKILL);
    }
}
/// Someone cleans up temporary files during a build.
#[test]
fn a_session_without_a_name_is_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (app, log) = (dir.join("app"), dir.join("events"));
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    let clean = "fn main() {
        let session = std::env::var(\"KIRI_SESSION\").unwrap();
        let all = std::path::Path::new(&session).parent().unwrap();
        // Again, if Kiri has put something new into it meanwhile.
        while all.exists() {
            let _ = std::fs::remove_dir_all(all);
        }
    }";
    write(&app.join("build.rs"), clean);
    let temporary = dir.join("tmp");
    fs::create_dir(&temporary).unwrap();
    let mut build = kiri(&app);
    build.arg("build").env("TMPDIR", &temporary);
    build.env("CI", "true").env("KIRI_NATIVE_METRICS", &log);
    assert!(build.status().unwrap().success());
    // The script and the library, one in each session, and `kiri` waited for both.
    let stored = events(&log);
    let stored = stored.iter().filter(|e| e["phase"] == "library_published");
    assert_eq!(stored.count(), 2);
    eventually("a session does not end", || sessions(&log).len() == 2);
}
#[test]
fn cargo_ends_when_kiri_is_killed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    package(&dir, "stuck", "");
    write(&dir.join("src/lib.rs"), "");
    let wait = "fn main() { std::fs::write(\"started\", \"\").unwrap(); std::thread::sleep(std::time::Duration::from_secs(20)); }";
    write(&dir.join("build.rs"), wait);
    let mut child = kiri(&dir)
        .arg("build")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = dir.join("started");
    eventually("the script does not start", || started.exists());
    let cargo = child_of(&child, true).expect("it runs");
    assert!(alive(&cargo));
    child.kill().unwrap();
    child.wait().unwrap();
    let killed = Instant::now();
    eventually("Cargo stays", || !alive(&cargo));
    assert!(
        killed.elapsed() < Duration::from_secs(10),
        "Cargo ended by itself"
    );
}

/// A build that was killed leaves its last compile behind, which then has another parent. A session
/// for that one would never end.
#[test]
fn a_compile_that_is_left_behind_starts_no_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    write(&dir.join("one.rs"), "");
    let temporary = dir.join("tmp");
    fs::create_dir(&temporary).unwrap();
    let compile = |script: &str, name: &str| {
        let mut shell = Command::new("sh");
        for (k, v) in kiri(&dir).env("TMPDIR", &temporary).get_envs() {
            match v {
                Some(v) => shell.env(k, v),
                None => shell.env_remove(k),
            };
        }
        // Like a build in a terminal, it has a group of its own.
        shell.process_group(0).current_dir(&dir);
        shell.args(["-c", script, KIRI, name]);
        assert!(shell.status().unwrap().success());
        let made = dir.join(format!("lib{name}.rlib"));
        eventually("it does not compile", || made.exists());
    };
    let rustc = "\"$0\" rustc --crate-name \"$1\" --crate-type lib --out-dir . one.rs";
    // Each session is named after the process and the start of its owner.
    let look = "ls \"$TMPDIR\"/kiri-runner-* | grep -c -e -";
    compile(&format!("{rustc} && {look} > seen"), "with");
    assert_eq!(fs::read_to_string(dir.join("seen")).unwrap().trim(), "1");
    let left =
        format!("me=$$; (while kill -0 $me 2>/dev/null; do sleep 0.05; done; exec {rustc}) &");
    compile(&left, "without");
    let none = |c: &mut Command| c.env("TMPDIR", &temporary).output().unwrap().stdout == b"0\n";
    eventually("a session stays", || {
        none(Command::new("sh").args(["-c", look]))
    });
}

const TALK: &str = r#"
extern "C" { fn signal(s: i32, f: extern "C" fn(i32)) -> usize; }
use std::sync::atomic::*;
static HITS: AtomicU32 = AtomicU32::new(0);
extern "C" fn hit(_: i32) { HITS.fetch_add(1, Ordering::SeqCst); }
fn main() {
    use std::io::IsTerminal;
    unsafe { signal(2, hit) };
    println!("terminal {} {}", std::io::stdin().is_terminal(), std::io::stderr().is_terminal());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    println!("got {}", line.trim());
    while HITS.load(Ordering::SeqCst) == 0 { std::thread::sleep(std::time::Duration::from_millis(5)); }
    std::thread::sleep(std::time::Duration::from_millis(200));
    println!("interrupts {}", HITS.load(Ordering::SeqCst));
    std::process::exit(42);
}"#;

#[test]
fn a_program_keeps_the_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    package(&dir, "talk", "");
    write(&dir.join("src/main.rs"), TALK);
    let (mut master, mut slave) = (0, 0);
    let null = std::ptr::null_mut();
    assert_eq!(0, unsafe {
        libc::openpty(&mut master, &mut slave, null, null.cast(), null.cast())
    });
    let (master, slave) = unsafe { (fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut cmd = kiri(&dir);
    cmd.arg("run")
        .env("TERM", "xterm")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    let mut keys = master.try_clone().unwrap();
    let (mut screen, mut all) = (BufReader::new(master), String::new());
    let mut until = |what: &str| {
        while !all.contains(what) {
            let mut bytes = Vec::new();
            match screen.read_until(b'\n', &mut bytes) {
                Ok(n) if n > 0 => all += &String::from_utf8_lossy(&bytes),
                _ => panic!("no {what:?} in {all}"),
            }
        }
        all.clone()
    };
    // Cargo's colours show that it sees a terminal too.
    assert!(until("terminal true true").contains("\u{1b}["));
    keys.write_all(b"hello\n").unwrap();
    until("got hello");
    keys.write_all(b"\x03").unwrap();
    until("interrupts 1");
    assert_eq!(child.wait().unwrap().code(), Some(42));
}

#[test]
fn a_project_keeps_its_own_wrapper() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    package(&dir, "own", "");
    write(&dir.join("src/lib.rs"), "");
    let own = dir.join("own.sh");
    script(&own, "#!/bin/sh\necho x >> own.log\nexec \"$@\"\n");
    let config = format!("[build]\nrustc-wrapper='{}'\n", own.display());
    write(&dir.join(".cargo/config.toml"), &config);
    let out = kiri(&dir).arg("build").output().unwrap();
    assert!(out.status.success());
    assert!(&dir.join("own.log").exists());
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(err.matches("kiri: ").count(), 1, "{err}");
}

/// A wrapper of the project's may start Kiri for each compile. `kiri` still has the session,
/// so in CI it waits until everything is stored.
#[test]
fn a_projects_own_wrapper_can_hand_on_to_kiri() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    let own = app.with_file_name("own.sh");
    script(&own, &format!("#!/bin/sh\nexec '{KIRI}' \"$@\"\n"));
    let log = app.with_file_name("events");
    let mut build = kiri(&app);
    build.arg("build").env("RUSTC_WRAPPER", &own);
    build.env("KIRI_NATIVE_METRICS", &log).env("CI", "true");
    assert!(build.status().unwrap().success());
    let stored = events(&log)
        .into_iter()
        .any(|e| e["phase"] == "library_published");
    assert!(stored, "`kiri` did not wait");
    eventually("the session does not end", || !sessions(&log).is_empty());
    assert_eq!(sessions(&log)[0].0, 1);
}

/// Whatever leads to Kiri is Kiri, wherever the wrapper is set.
#[test]
fn kiri_knows_itself_as_the_wrapper() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let app = dir.join("app");
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    fs::create_dir(dir.join("bin")).unwrap();
    let link = dir.join("bin/linked");
    std::os::unix::fs::symlink(KIRI, &link).unwrap();
    let link = link.to_str().unwrap();
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", dir.join("bin").display());
    let other = env!("CARGO_BIN_EXE_cargo-kiri");
    let config = app.join(".cargo/config.toml");
    let mut runs = 0;
    let mut check = |set: &dyn Fn(&mut Command), from: &str| {
        runs += 1;
        let log = dir.join(format!("events{runs}"));
        let mut c = kiri(&app);
        c.arg("build").env("PATH", &path);
        c.env("CARGO_TARGET_DIR", dir.join(format!("target{runs}")));
        c.env("KIRI_NATIVE_METRICS", &log);
        set(&mut c);
        let out = c.output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            out.status.success() && !err.contains("kiri: "),
            "{from}: {err}"
        );
        let session = || events(&log).into_iter().find(|e| e["phase"] == "session");
        eventually("the session does not end", || session().is_some());
        assert_eq!(session().unwrap()["served"], 1, "{from}");
    };
    for w in [KIRI, link, "linked", "../bin/linked", other] {
        for k in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
            check(&|c| _ = c.env(k, w), &format!("{k}={w}"));
        }
        let setting = format!("build.rustc-wrapper='{w}'");
        check(&|c| _ = c.args(["--config", &setting]), &setting);
        write(&config, &setting);
        check(&|_| (), &format!("a file with {setting}"));
        fs::remove_file(&config).unwrap();
    }
}

/// Whoever reads Kiri's output to its end must not wait for uploads.
#[test]
fn the_session_lets_go_of_the_callers_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    package(&dir, "pipe", "");
    write(&dir.join("src/lib.rs"), "");
    let slow = dir.join("slow.py");
    // A store that accepts connections and never answers.
    write(
        &slow,
        "import socket,time\ns=socket.socket(socket.AF_UNIX)\ns.bind('s')\ns.listen(99)\nprint(flush=True)\ntime.sleep(600)\n",
    );
    let mut store = Command::new("python3")
        .arg(&slow)
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    store.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    let url = format!("reapi+unix://{}/s", dir.display());
    let start = Instant::now();
    let out = kiri(&dir)
        .arg("build")
        .env("KIRI_STORE_URL", url)
        .env("CARGO_INCREMENTAL", "0")
        .output()
        .unwrap();
    let took = start.elapsed();
    store.kill().unwrap();
    store.wait().unwrap();
    assert!(out.status.success());
    assert!(took < Duration::from_secs(20), "{took:?}");
}

/// Both ways to start Kiri, on a target folder that stays.
#[test]
fn only_what_changed_is_compiled_and_tests_always_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let app = dir.join("app");
    package(&app, "app", "[dependencies]\nleaf={path='../leaf'}\n");
    let test =
        "#[test] fn input() { assert_eq!(std::fs::read_to_string(\"input\").unwrap(), leaf::f()) }";
    write(&app.join("src/lib.rs"), test);
    package(&dir.join("leaf"), "leaf", "");
    let leaf = |text| write(&dir.join("leaf/src/lib.rs"), text);
    leaf("pub fn f() -> &'static str { \"one\" }");
    let mut runs = 0;
    let mut test = |input: &str, code, served| {
        fs::write(app.join("input"), input).unwrap();
        runs += 1;
        let log = dir.join(format!("events{runs}"));
        let mut c = if runs % 2 == 0 {
            let mut c = Command::new(env!("CARGO_BIN_EXE_cargo-kiri"));
            c.arg("kiri");
            c
        } else {
            Command::new(KIRI)
        };
        let clean = kiri(&app);
        c.current_dir(&app);
        for (k, v) in clean.get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        let out = c
            .args(["test", "--lib"])
            .env("KIRI_STORE_URL", format!("file://{}/store", dir.display()))
            .env("KIRI_NATIVE_METRICS", &log)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let verdict = if code == 0 { "ok" } else { "FAILED" };
        assert!(
            text.contains(&format!("test input ... {verdict}")),
            "{out:?}"
        );
        assert_eq!(out.status.code(), Some(code));
        // Without a compile there is no session.
        let ended = || served == 0 || !sessions(&log).is_empty();
        eventually("the session does not end", ended);
        let found: u64 = sessions(&log).iter().map(|s| s.0).sum();
        assert_eq!(found, served, "run {runs}");
    };
    test("one", 0, 2);
    test("one", 0, 0);
    test("two", 101, 0);
    // Cargo compares times.
    sleep(Duration::from_millis(1100));
    leaf("pub fn f() -> &'static str { \"two\" }");
    test("two", 0, 2);
    test("one", 101, 0);
}

/// Without rustup, Cargo names the compiler `rustc`, which is a Cargo command too.
/// Many build scripts ask for its version the way Cargo does, through the wrapper.
#[test]
fn a_build_script_can_ask_for_the_compilers_version() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    let script = r#"
        use std::{env::var_os, process::Command};
        fn main() {
            let asked = Command::new(var_os("RUSTC_WRAPPER").unwrap())
                .arg(var_os("RUSTC").unwrap()).arg("--version").output().unwrap();
            assert!(asked.status.success() && asked.stdout.starts_with(b"rustc 1."), "{asked:?}");
        }"#;
    write(&app.join("build.rs"), script);
    write(&app.join("src/lib.rs"), "");
    let out = kiri(&app)
        .arg("build")
        .env("RUSTC", "rustc")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// After a check Cargo changes the time of metadata, also of what rustc took from an earlier
/// compile because nothing in it changed.
#[test]
fn a_check_that_changes_no_metadata_is_stored() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    let leaf = app.with_file_name("leaf");
    package(&app, "app", "[dependencies]\nleaf={path='../leaf'}\n");
    package(&leaf, "leaf", "");
    let log = app.join("events");
    let check = |edit: &str| {
        write(
            &leaf.join("src/lib.rs"),
            &format!("pub fn f() {{}}\n{edit}"),
        );
        write(
            &app.join("src/lib.rs"),
            &format!("pub fn g() {{ leaf::f() }}\n{edit}"),
        );
        let _ = fs::remove_file(&log);
        let mut c = kiri(&app);
        c.arg("check").env("CI", "true");
        // CI turns it off, and the case needs it.
        c.env("CARGO_INCREMENTAL", "1")
            .env("KIRI_NATIVE_METRICS", &log);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let results = events(&log).into_iter().filter_map(|e| {
            let phase = e["phase"].as_str()?.strip_prefix("library_")?.to_owned();
            let name = e["crate"].as_str()?.to_owned();
            (phase != "miss").then(|| (name, phase, e["reason"].to_string()))
        });
        let mut results: Vec<_> = results.collect();
        results.sort();
        results
    };
    let all = |phase: &str| ["app", "leaf"].map(|n| (n.into(), phase.into(), "null".into()));
    assert_eq!(check(""), all("published"));
    sleep(Duration::from_millis(1100)); // Cargo compares times.
    assert_eq!(check("// Nothing changes.\n"), all("published"));
    fs::remove_dir_all(app.join("target")).unwrap();
    assert_eq!(check("// Nothing changes.\n"), all("hit"));
}
/// Nobody can have a result made with a library that no store knows. After an edit that does
/// not show in the library, its users are found although it was compiled.
#[test]
fn users_of_a_new_library_are_not_looked_up() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    let leaf = app.with_file_name("leaf");
    package(&app, "app", "[dependencies]\nleaf={path='../leaf'}\n");
    write(&app.join("src/lib.rs"), "pub fn g() -> u32 { leaf::f() }");
    package(&leaf, "leaf", "");
    let log = app.join("events");
    let check = |source: &str, ci: &str| {
        write(&leaf.join("src/lib.rs"), source);
        let _ = (fs::remove_file(&log), sleep(Duration::from_millis(1100)));
        let mut c = kiri(&app);
        c.arg("check").env("CI", ci);
        c.env("CARGO_INCREMENTAL", "1")
            .env("KIRI_NATIVE_METRICS", &log);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let new = |e: &serde_json::Value| {
            (e["phase"] == "library_miss").then(|| e["new_input"].is_boolean())
        };
        let all = events(&log);
        let of = |name: &str| all.iter().filter(|e| e["crate"] == name).find_map(new);
        // None: found.
        (of("leaf"), of("app"))
    };
    let (one, two) = (
        "pub fn f() -> u32 { 1 }\n",
        "pub fn f() -> u32 { 2 }\npub fn h() {}\n",
    );
    // Whether the store has the library so soon is not certain.
    assert!(matches!(check(one, "true"), (Some(false), Some(_))));
    let remark = format!("{one}// A remark.\n");
    assert_eq!(check(&remark, "true"), (Some(false), None));
    // Without CI results wait for other builds, so the store does not have the library yet.
    let other = compile_elsewhere(&app);
    assert_eq!(check(two, "false"), (Some(false), Some(true)));
    drop(other);
    assert_eq!(check(one, "true"), (None, None));
}
/// What one branch fetches from the shared store does not replace what leads to the other's.
#[test]
fn copies_of_two_branches_stay_together() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "mod outer;");
    let build = |branch: &str, local: &str| {
        let _ = fs::remove_dir_all(b.app.join("target"));
        let _ = fs::remove_dir_all(b.app.join("src/outer"));
        let _ = fs::remove_file(&b.log);
        write(&b.app.join("src/outer.rs"), &format!("mod {branch};"));
        write(&b.app.join(format!("src/outer/{branch}.rs")), "");
        let at = |name: &str| format!("file://{}", b.app.with_file_name(name).display());
        let mut c = kiri(&b.app);
        c.arg("build").env("CI", "true");
        c.env("KIRI_NATIVE_METRICS", &b.log)
            .env("KIRI_LOCAL_STORE", b.app.with_file_name(local))
            .env("KIRI_STORE_URL", at("shared"));
        assert!(c.status().unwrap().success());
        let hit = |e: &serde_json::Value| {
            let tier = e["tier"].as_str().unwrap_or_default().to_owned();
            (e["phase"] == "library_hit").then(|| (tier, e["other_list"] == true))
        };
        events(&b.log).iter().find_map(hit)
    };
    let from = |tier: &str, other| Some((tier.to_owned(), other));
    assert_eq!((build("one", "first"), build("two", "first")), (None, None));
    assert_eq!(build("one", "second"), from("shared", true));
    assert_eq!(build("two", "second"), from("shared", false));
    assert_eq!(build("one", "second"), from("local", true));
    assert_eq!(build("two", "second"), from("local", false));
}
/// With nothing set, results are kept in the user's cache folder, up to a size.
#[test]
fn edits_do_not_push_out_the_dependencies() {
    use cargo_kiri::worker::limit::trim;
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "[dependencies]\nleaf={path='../leaf'}\n");
    package(&app.with_file_name("leaf"), "leaf", "");
    // Poorly compressible, and larger than what an edit adds.
    let table: Vec<_> = (0..60_000u32)
        .map(|i| i.wrapping_mul(2654435761).to_string())
        .collect();
    let table = format!(
        "pub static T: [u32; {}] = [{}];",
        table.len(),
        table.join(",")
    );
    write(&app.with_file_name("leaf").join("src/lib.rs"), &table);
    let source = |n: u32| {
        format!(
            "pub fn f() -> u32 {{ leaf::T[{n}] }}\npub static OWN: [u8; 100_000] = [{}; 100_000];",
            n % 250
        )
    };
    let store = app.join("cache/kiri/store");
    // Which of the two crates are restored.
    let build = |n: u32, empty: bool| {
        // The root file changes, so every edit also has its own input list.
        write(&app.join("src/lib.rs"), &source(n));
        if empty {
            let _ = fs::remove_dir_all(app.join("target"));
        }
        let log = app.join("events");
        let _ = fs::remove_file(&log);
        let out = kiri(&app)
            .arg("build")
            .env("CARGO_INCREMENTAL", "0")
            .env("CI", "true")
            .env("KIRI_NATIVE_METRICS", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let hits = events(&log)
            .into_iter()
            .filter(|e| e["phase"] == "library_hit");
        let mut hits: Vec<_> = hits
            .map(|e| e["crate"].as_str().unwrap().to_owned())
            .collect();
        hits.sort();
        hits
    };
    let size = || -> u64 {
        let files = fs::read_dir(store.join("objects")).unwrap();
        files.map(|f| f.unwrap().metadata().unwrap().len()).sum()
    };
    assert!(build(0, true).is_empty());
    let first = size();
    for n in 1..=8 {
        sleep(Duration::from_millis(1100)); // Cargo compares times.
        assert!(build(n, false).is_empty(), "edit {n}");
    }
    // Room for the first build and two edits.
    let edit = (size() - first) / 8;
    let limit = first + 2 * edit + edit / 2;
    trim(&store, size(), 0).unwrap();
    assert!(size() > limit, "small enough already");
    trim(&store, limit, limit).unwrap();
    assert!(size() <= limit, "{} > {limit}", size());
    // The last edit, and the branch before it.
    assert_eq!(build(8, true), ["app", "leaf"]);
    assert_eq!(build(7, true), ["app", "leaf"]);
    // An old one is compiled again; its dependency is not.
    assert_eq!(build(1, true), ["leaf"]);
    assert_eq!(build(1, true), ["app", "leaf"]);
    // An object that is gone is a miss, and is stored again.
    for f in fs::read_dir(store.join("objects")).unwrap() {
        fs::remove_file(f.unwrap().path()).unwrap();
    }
    assert!(build(1, true).is_empty());
    assert_eq!(build(1, true), ["app", "leaf"]);
}

#[test]
fn ci_with_a_shared_store_keeps_no_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    let kept = |ci: &str| {
        let _ = fs::remove_dir_all(app.join("target"));
        // Nothing answers there. What is kept here does not depend on it.
        let mut build = kiri(&app);
        build.arg("build").env("CI", ci);
        build.env("KIRI_STORE_URL", "grpc://127.0.0.1:1");
        let out = build.env("KIRI_STORE_INSTANCE", "main").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        app.join("cache/kiri/store").exists()
    };
    assert!(!kept("true"));
    kept("false");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !app.join("cache/kiri/store").exists() {
        assert!(Instant::now() < deadline, "no local store");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_wrapper_can_be_named_on_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    write(&app.join("src/lib.rs"), "");
    let setting = "build.rustc-wrapper='/usr/bin/env'";
    write(&app.join("extra.toml"), setting);
    let notice = |args: &[&str]| {
        let out = kiri(&app).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stderr)
            .contains("a compiler wrapper of its own (/usr/bin/env)")
    };
    assert!(notice(&["build", "--config", setting]));
    assert!(notice(&["build", "--config", "extra.toml"]));
    assert!(notice(&["build", "--config=extra.toml"]));
    // An option comes first, and its value has a slash, like the path of a compiler.
    assert!(notice(&["--config=./extra.toml", "build"]));
    // Only a test's name.
    assert!(!notice(&["test", "rustc-wrapper"]));
}

/// An edit on an empty target goes on from the state in the store. When the store gets too
/// large, state goes before the results.
#[test]
#[cfg(target_os = "linux")]
fn state_goes_before_results() {
    use cargo_kiri::worker::limit::trim;
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    let store = app.join("cache/kiri/store");
    let build = |edit: u32, slow: u32| {
        // All of these change.
        let functions: String = (0..3000)
            .map(|n| format!("pub fn f{n}(x: u32) -> u32 {{ x + {n} + {edit} }}\n"))
            .collect();
        // Seconds on any machine: that of a compile that is done in a moment is not stored.
        // Most of the compile, unless the state has it. The second is twice as long, so that it
        // is clear on any machine that the state of the first left much to do.
        let steps = 4_000_000 * slow;
        let slow = format!("#[allow(long_running_const_eval)] pub const SLOW: u64 = {{ let (mut x, mut i) = ({slow}, 0); while i < {steps} {{ x = x ^ (x << 1) ^ i; i += 1; }} x }};\n");
        // Four more files, so that a change of this one leaves the state nearly as good.
        let others: String = (0..4).map(|n| format!("mod m{n};\n")).collect();
        for n in 0..4 {
            write(&app.join(format!("src/m{n}.rs")), "");
        }
        write(&app.join("src/lib.rs"), &(others + &functions + &slow));
        let _ = fs::remove_dir_all(app.join("target"));
        let log = app.join("events");
        let _ = fs::remove_file(&log);
        let out = kiri(&app)
            .arg("build")
            .env("CARGO_INCREMENTAL", "1")
            .env("CI", "true")
            .env("KIRI_NATIVE_METRICS", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let phases = events(&log)
            .into_iter()
            .map(|e| e["phase"].as_str().unwrap().to_owned());
        phases
            .filter(|p| p.starts_with("state") || p == "library_hit")
            .collect::<Vec<_>>()
    };
    let size = || -> u64 {
        let files = fs::read_dir(store.join("objects")).unwrap();
        files.map(|f| f.unwrap().metadata().unwrap().len()).sum()
    };
    assert_eq!(build(1, 1), ["state_not_loaded", "state_stored"]);
    // That is near enough, so it is not stored again.
    assert_eq!(build(2, 1), ["state_loaded", "state_not_stored"]);
    // One file changed here too, but the state left most of the work, so the next one is spared.
    assert_eq!(build(2, 2), ["state_loaded", "state_stored"]);
    assert_eq!(build(3, 2), ["state_loaded", "state_not_stored"]);
    // The state of the first build leads nowhere now, so it goes before anything else.
    fs::remove_dir_all(store.join("entries")).unwrap();
    fs::create_dir(store.join("entries")).unwrap();
    assert_eq!(build(4, 2), ["state_not_loaded", "state_stored"]);
    let both = size();
    trim(&store, 0, both).unwrap();
    assert!(size() < both);
    assert_eq!(build(4, 2), ["library_hit"]);
    // Enough for the latest result, but not for its state too.
    trim(&store, 0, size() / 2).unwrap();
    assert_eq!(build(4, 2), ["library_hit"]);
    assert_eq!(build(5, 2), ["state_not_loaded", "state_stored"]);
    assert_eq!(build(6, 2)[0], "state_loaded");
}

/// A changed linker can make another program, but rustc is done with its state before it links.
#[test]
fn state_does_not_depend_on_the_linker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (app, linker, log) = (dir.join("app"), dir.join("linker"), dir.join("events"));
    package(&app, "app", "");
    // Seconds on any machine: that of a compile that is done in a moment is not stored.
    let slow = "#[allow(long_running_const_eval)] const SLOW: u64 = { let (mut x, mut i) = (1, 0); while i < 1_500_000 { x = x ^ (x << 1) ^ i; i += 1; } x };";
    let main = format!("{slow}\nfn main() {{ println!(\"{{SLOW}}\"); }}\n");
    write(&app.join("src/main.rs"), &main);
    let build = |comment: &str, plain: bool| {
        script(&linker, &format!("#!/bin/sh\n# {comment}\nexec cc \"$@\""));
        let _ = fs::remove_dir_all(app.join("target"));
        let _ = fs::remove_file(&log);
        let mut c = kiri(&app);
        c.arg("build")
            .env("CI", "true")
            .env("CARGO_INCREMENTAL", "1");
        c.env("RUSTFLAGS", format!("-Clinker={}", linker.display()));
        c.env("KIRI_NATIVE_METRICS", &log);
        // It names files of rustc on macOS, and those get other names in every build.
        c.env("CARGO_PROFILE_DEV_DEBUG", "0");
        if plain {
            c.env("KIRI", "off");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let events = if plain { vec![] } else { events(&log) };
        let phases = events
            .iter()
            .map(|e| e["phase"].as_str().unwrap().to_owned());
        let wanted = |p: &String| p.starts_with("state") || p == "library_hit";
        let program = fs::read(app.join("target/debug/app")).unwrap();
        (phases.filter(wanted).collect::<Vec<_>>(), program)
    };
    assert_eq!(build("one", false).0, ["state_not_loaded", "state_stored"]);
    let (phases, program) = build("two", false);
    assert_eq!(phases, ["state_loaded", "state_not_stored"]);
    assert!(program == build("two", true).1);
    // Each linker has its own result.
    assert_eq!(build("one", false).0, ["library_hit"]);
}

/// A build script runs in the folder of its package, and the session somewhere else.
#[test]
fn a_tool_in_the_folder_of_the_package_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    write(
        &app.join("build.rs"),
        r#"fn main() {
            println!("cargo::rerun-if-changed=build.rs");
            let said = std::process::Command::new("cmake").output().unwrap().stdout;
            println!("cargo::rustc-env=SAID={}", String::from_utf8(said).unwrap().trim());
        }"#,
    );
    write(
        &app.join("src/main.rs"),
        "fn main() { print!(env!(\"SAID\")) }",
    );
    let path = std::env::var_os("PATH").unwrap();
    let path = std::iter::once("tools".into()).chain(std::env::split_paths(&path));
    let path = std::env::join_paths(path).unwrap();
    // Not in the package either, where a file that changes during the run counts.
    let log = tmp.path().join("events");
    let build = |says: &str| {
        let tool = app.join("tools/cmake");
        script(&tool, &format!("#!/bin/sh\necho {says}\n"));
        let _ = fs::remove_dir_all(app.join("target"));
        let _ = fs::remove_file(&log);
        let mut c = kiri(&app);
        c.args(["run", "-q"]).env("PATH", &path).env("CI", "true");
        c.env("XDG_CACHE_HOME", tmp.path().join("cache"));
        let out = c.env("KIRI_NATIVE_METRICS", &log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let hit = events(&log).iter().any(|e| e["phase"] == "script_hit");
        (String::from_utf8(out.stdout).unwrap(), hit)
    };
    assert_eq!(build("one"), ("one".into(), false));
    assert_eq!(build("one"), ("one".into(), true));
    assert_eq!(build("two"), ("two".into(), false));
    assert_eq!(build("one"), ("one".into(), true));
}
/// A script can name a source by a way through its OUT_DIR, which a replay brings back.
#[test]
fn a_source_that_a_path_through_out_dir_leads_to_counts() {
    // How it names the file, after it may have made a link to it.
    let ways = [
        ("", "out.join(up)"),
        (
            "symlink(&value, out.join(\"link\")).unwrap();",
            "out.join(\"link\")",
        ),
        ("symlink(&value, out.join(\"link\")).unwrap();", "out"),
    ];
    for (link, named) in ways {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().canonicalize().unwrap().join("app");
        package(&app, "app", "");
        let text = r#"#![allow(unused)]
            use std::{env::var, fs, os::unix::fs::symlink, path::{Path, PathBuf}};
            fn main() {
                let (dir, out) = (var("CARGO_MANIFEST_DIR").unwrap(), var("OUT_DIR").unwrap());
                let (dir, out) = (Path::new(&dir), Path::new(&out));
                let mut up: PathBuf = out.strip_prefix(dir).unwrap().iter().map(|_| "..").collect();
                up.push("value.in");
                let value = dir.join("value.in");
                LINK
                println!("cargo::rerun-if-changed={}", NAMED.display());
                println!("cargo::rustc-env=SAID={}", fs::read_to_string(value).unwrap());
            }"#;
        let text = text.replace("LINK", link).replace("NAMED", named);
        write(&app.join("build.rs"), &text);
        write(
            &app.join("src/main.rs"),
            "fn main() { print!(env!(\"SAID\")) }",
        );
        // Not in the package either, where a file that changes during the run counts.
        let log = tmp.path().join("events");
        let build = |value: &str| {
            write(&app.join("value.in"), value);
            let _ = fs::remove_dir_all(app.join("target"));
            let _ = fs::remove_file(&log);
            let mut c = kiri(&app);
            c.args(["run", "-q"]).env("CI", "true");
            c.env("XDG_CACHE_HOME", tmp.path().join("cache"));
            let out = c.env("KIRI_NATIVE_METRICS", &log).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let events = events(&log);
            let hit = events.iter().any(|e| e["phase"] == "script_hit");
            (String::from_utf8(out.stdout).unwrap(), hit, events)
        };
        let expect = |value: &str, stored: bool| {
            let (said, hit, events) = build(value);
            assert_eq!((&*said, hit), (value, stored), "{named}: {events:?}");
        };
        expect("1", false);
        expect("1", true);
        expect("2", false);
        expect("1", true);
    }
}
/// A file that another package names with a space in its path, and one in a declared folder below
/// a folder that is marked as a cache.
#[test]
fn a_script_sees_changes_in_unusual_places() {
    let named = "println!(\"cargo::rerun-if-changed=build.rs\"); let p = std::env::var(\"DEP_UP_CONF\").unwrap();";
    let marked = "println!(\"cargo::rerun-if-changed=data\"); let p = \"data/cache/value\";";
    for (place, script) in [("my conf/value", named), ("app/data/cache/value", marked)] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let (app, value, log) = (dir.join("app"), dir.join(place), dir.join("events"));
        package(&app, "app", "[dependencies]\nup={path='../up'}\n");
        let up = "[package]\nname='up'\nversion='0.1.0'\nedition='2021'\nlinks='up'\n";
        write(&dir.join("up/Cargo.toml"), up);
        write(&dir.join("up/src/lib.rs"), "");
        let conf = format!(
            "fn main() {{ println!(\"cargo::rerun-if-changed=build.rs\"); println!(\"cargo::metadata=conf={}\"); }}",
            // Only the first case may find the file by this.
            dir.join("my conf/value").display()
        );
        write(&dir.join("up/build.rs"), &conf);
        let text = format!(
            "fn main() {{ {script} println!(\"cargo::rustc-env=SAID={{}}\", std::fs::read_to_string(p).unwrap()); }}"
        );
        write(&app.join("build.rs"), &text);
        write(
            &app.join("src/main.rs"),
            "fn main() { print!(env!(\"SAID\")) }",
        );
        write(&app.join("data/cache/CACHEDIR.TAG"), "");
        let expect = |text: &str, stored: usize| {
            write(&value, text);
            let _ = fs::remove_dir_all(app.join("target"));
            let _ = fs::remove_file(&log);
            let mut c = kiri(&app);
            c.args(["run", "-q"]).env("CI", "true");
            c.env("XDG_CACHE_HOME", dir.join("cache"));
            let out = c.env("KIRI_NATIVE_METRICS", &log).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let events = events(&log);
            let hits = events.iter().filter(|e| e["phase"] == "script_hit").count();
            let said = String::from_utf8(out.stdout).unwrap();
            assert_eq!((&*said, hits), (text, stored), "{place}: {events:?}");
        };
        expect("1", 0);
        expect("1", 2);
        expect("2", 1);
        expect("1", 2);
    }
}
/// A script that declares nothing depends on its package: also on what links in it lead to, but
/// not on another package in one of its folders. And one that writes to its package is not stored,
/// also if the lookup has just listed that.
#[test]
fn a_script_that_declares_nothing_depends_on_its_package() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (app, log) = (dir.join("app"), dir.join("events"));
    package(&app, "app", "");
    write(&app.join("src/main.rs"), "fn main() {}");
    write(
        &app.join("build.rs"),
        "fn main() {
            if std::fs::read_to_string(\"data/writes\").unwrap() == \"yes\" {
                std::fs::write(\"data/value\", \"written\").unwrap();
            }
        }",
    );
    write(&dir.join("outside/value"), "1");
    std::os::unix::fs::symlink(dir.join("outside"), app.join("data-link")).unwrap();
    package(&app.join("data/other"), "other", "");
    package(&dir.join("far"), "far", "");
    std::os::unix::fs::symlink(dir.join("far"), app.join("data/far")).unwrap();
    let restored = |file: &Path, text: &str| {
        write(file, text);
        let _ = fs::remove_dir_all(app.join("target"));
        let _ = fs::remove_file(&log);
        let mut c = kiri(&app);
        c.arg("build")
            .env("CI", "true")
            .env("XDG_CACHE_HOME", dir.join("cache"));
        let out = c.env("KIRI_NATIVE_METRICS", &log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        events(&log).iter().any(|e| e["phase"] == "script_hit")
    };
    let (value, writes) = (app.join("data/value"), app.join("data/writes"));
    write(&writes, "no");
    assert!(!restored(&value, "1"));
    assert!(restored(&value, "1"));
    assert!(!restored(&value, "2"), "a file");
    assert!(restored(&value, "1"));
    assert!(!restored(&dir.join("outside/value"), "2"), "behind a link");
    assert!(restored(&dir.join("outside/value"), "1"));
    for other in [app.join("data/other"), dir.join("far")] {
        let source = other.join("src/lib.rs");
        assert!(restored(&source, "// Another package."), "{other:?}");
    }
    assert!(!restored(&writes, "yes"));
    assert_eq!(fs::read_to_string(&value).unwrap(), "written");
    assert!(
        !restored(&value, "1"),
        "stored though it wrote to its package"
    );
}
/// The same for a linker: the compiler driver looks for one in PATH and after `-B`.
#[test]
fn a_linker_in_the_folder_of_the_package_counts() {
    for flags in ["", "-Clink-arg=-Btools"] {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().canonicalize().unwrap().join("app");
        package(&app, "app", "");
        write(&app.join("src/main.rs"), "fn main() {}");
        let path = std::env::var_os("PATH").unwrap();
        let more = flags.is_empty().then(|| "tools".into());
        let path = more.into_iter().chain(std::env::split_paths(&path));
        let path = std::env::join_paths(path).unwrap();
        let log = app.join("events");
        let hit = |comment: &str| {
            // By its full path: rustc puts folders in front of PATH, and `ld` would be this one.
            let text = format!("#!/bin/sh\n# {comment}\nexec /usr/bin/ld \"$@\"\n");
            script(&app.join("tools/ld"), &text);
            let _ = fs::remove_dir_all(app.join("target"));
            let _ = fs::remove_file(&log);
            let mut c = kiri(&app);
            c.arg("build").env("PATH", &path).env("CI", "true");
            c.env("RUSTFLAGS", flags).env("KIRI_NATIVE_METRICS", &log);
            let out = c.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            events(&log).iter().any(|e| e["phase"] == "library_hit")
        };
        let hits = ["one", "one", "two", "one"].map(hit);
        assert_eq!(hits, [false, true, false, true], "{flags}");
    }
}
/// A project with state whose compiler can be another one after its build script has run.
struct Replaced {
    _tmp: tempfile::TempDir,
    app: PathBuf,
    sys: PathBuf,
    /// With the real toolchain's Cargo. That of rustup names its libraries for rustc.
    path: std::ffi::OsString,
}
impl Replaced {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let (app, sys) = (dir.join("app"), dir.join("sys"));
        let real = Command::new("rustc").args(["--print", "sysroot"]).output();
        let real = String::from_utf8(real.unwrap().stdout).unwrap();
        let real = Path::new(real.trim());
        fs::create_dir_all(sys.join("bin")).unwrap();
        fs::create_dir(sys.join("lib")).unwrap();
        fs::copy(real.join("bin/rustc"), sys.join("bin/rustc")).unwrap();
        for e in fs::read_dir(real.join("lib")).unwrap() {
            let (from, to) = (e.as_ref().unwrap().path(), sys.join("lib"));
            let to = to.join(e.unwrap().file_name());
            // rustc looks for its folder around this one.
            match from.to_string_lossy().contains("rustc_driver") {
                true => drop(fs::copy(from, to).unwrap()),
                false => std::os::unix::fs::symlink(from, to).unwrap(),
            }
        }
        // As another build of the same version has.
        write(&sys.join("lib/part"), "one");
        package(&app, "app", "");
        let part = sys.join("lib/part");
        let replace = format!("fn main() {{ println!(\"cargo::rerun-if-changed=replace\"); if std::path::Path::new(\"replace\").exists() {{ std::fs::write({part:?}, \"two\").unwrap(); }} }}");
        write(&app.join("build.rs"), &replace);
        let path = std::env::var_os("PATH").unwrap();
        let path = [real.join("bin")]
            .into_iter()
            .chain(std::env::split_paths(&path));
        let path = std::env::join_paths(path).unwrap();
        Self {
            _tmp: tmp,
            app,
            sys,
            path,
        }
    }
    /// What happened with the library and with its state.
    fn build(&self, edit: u32, replace: bool) -> Vec<(String, String)> {
        let app = &self.app;
        // Seconds on any machine: that of a compile that is done in a moment is not stored.
        let slow = "#[allow(long_running_const_eval)] pub const SLOW: u64 = { let (mut x, mut i) = (1, 0); while i < 4_000_000 { x = x ^ (x << 1) ^ i; i += 1; } x };";
        let source = format!("{slow}\npub fn f() -> u32 {{ {edit} }}\n");
        write(&app.join("src/lib.rs"), &source);
        if replace {
            write(&app.join("replace"), "");
        }
        // The compile has to begin after the last change of its sources.
        sleep(Duration::from_millis(50));
        let _ = fs::remove_dir_all(app.join("target"));
        let log = app.join("events");
        let _ = fs::remove_file(&log);
        let out = kiri(app)
            .arg("build")
            .env("RUSTC", self.sys.join("bin/rustc"))
            .env("PATH", &self.path)
            // The Cargo that runs this test did the same.
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("DYLD_FALLBACK_LIBRARY_PATH")
            .env("CARGO_INCREMENTAL", "1")
            .env("CI", "true")
            .env("KIRI_NATIVE_METRICS", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = |e: &serde_json::Value, k: &str| e[k].as_str().unwrap_or_default().to_owned();
        let of = events(&log).into_iter().filter(|e| e["crate"] == "app");
        of.map(|e| (text(&e, "phase"), text(&e, "reason")))
            .filter(|(p, _)| p.starts_with("state") || p == "library_local")
            .collect()
    }
}
/// Its state is of the new compiler, and the build knows it by the old one's name.
#[test]
fn a_compiler_that_is_replaced_during_the_build_leaves_no_state() {
    let project = Replaced::new();
    let all = project.build(1, true);
    let local = ("library_local".into(), "the compiler changed".into());
    assert!(all.contains(&local), "{all:?}");
    let stored = |p: &str| all.iter().any(|(phase, _)| phase == p);
    assert!(
        !stored("state_stored") && !stored("state_not_stored"),
        "{all:?}"
    );
}
/// The old one's state is there, and the new one must not go on from it.
#[test]
fn a_compiler_that_is_replaced_during_the_build_gets_no_state() {
    let project = Replaced::new();
    let all = project.build(1, false);
    let phases: Vec<_> = all.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(phases, ["state_not_loaded", "state_stored"], "{all:?}");
    let all = project.build(2, true);
    let local = ("library_local".into(), "the compiler changed".into());
    assert_eq!(all, [local]);
}

/// Cargo compiles a crate as soon as the libraries below it have metadata, so it can be done
/// while one of them still makes code.
#[test]
fn state_counts_the_sources_of_a_library_that_is_not_done() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().canonicalize().unwrap();
    let below = |n| format!("[dependencies]\n{n} = {{ path = \"../{n}\" }}");
    package(&ws.join("low"), "low", "");
    package(&ws.join("mid"), "mid", &below("low"));
    package(&ws.join("high"), "high", &below("mid"));
    let code: String = (0..4000)
        .map(|n| {
            format!("pub fn f{n}(x: u64) -> String {{ format!(\"{{x}} {{:?}}\", vec![x; {n}]) }}\n")
        })
        .collect();
    write(&ws.join("low/src/more.rs"), "");
    write(&ws.join("low/src/lib.rs"), &format!("mod more;\n{code}"));
    for n in ["mid", "high"] {
        write(&ws.join(n).join("src/lib.rs"), "pub fn f() {}\n");
    }
    let log = ws.join("events");
    let build = || {
        let _ = fs::remove_file(&log);
        let out = kiri(&ws.join("high"))
            .arg("build")
            .env("CARGO_INCREMENTAL", "1")
            .env("CI", "true")
            .env("KIRI_NATIVE_METRICS", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        events(&log)
    };
    let first = |events: &[serde_json::Value], n: &str, phase: &str| {
        let is = |e: &serde_json::Value| {
            e["crate"] == n && e["phase"].as_str().unwrap().starts_with(phase)
        };
        events
            .iter()
            .position(is)
            .unwrap_or_else(|| panic!("no {phase} of {n}: {events:?}"))
    };
    let files = |all: &[serde_json::Value], n| all[first(all, n, "state_not_st")]["files"].clone();
    let all = build();
    let done = |n| first(&all, n, "library_published");
    assert!(done("high") < done("low"));
    assert_eq!([files(&all, "mid"), files(&all, "high")], [3, 4], "{all:?}");
    // The target came from another machine, and Cargo finds the libraries fresh.
    fs::remove_dir_all(ws.join("high/cache")).unwrap();
    write(&ws.join("high/src/lib.rs"), "pub fn g() {}\n");
    let all = build();
    assert!(!all.iter().any(|e| e["crate"] == "low"));
    assert_eq!(files(&all, "high"), 4, "{all:?}");
}

/// The macro writes a file into OUT_DIR for rustc, during the compile.
#[test]
fn an_event_names_the_file_that_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "[dependencies]\nmakes = { path = \"makes\" }");
    write(&app.join("build.rs"), "fn main() {}");
    write(&app.join("src/lib.rs"), "makes::file!();");
    write(
        &app.join("makes/Cargo.toml"),
        "[package]\nname = \"makes\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
    );
    write(
        &app.join("makes/src/lib.rs"),
        r#"#[proc_macro]
        pub fn file(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            std::fs::write(std::env::var("OUT_DIR").unwrap() + "/made", "x").unwrap();
            "pub const X: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/made\"));".parse().unwrap()
        }"#,
    );
    // Not in the package, whose files must not change.
    let log = tmp.path().join("events");
    let out = kiri(&app)
        .env("XDG_CACHE_HOME", tmp.path())
        .arg("build")
        .env("CARGO_INCREMENTAL", "1")
        .env("CI", "true")
        .env("KIRI_NATIVE_METRICS", &log)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = events(&log);
    let of_app = |phase: &str| {
        let mut found = events.iter().filter(|e| e["phase"] == phase);
        found.find(|e| e["crate"] == "app").cloned()
    };
    let reason = of_app("library_local").unwrap()["reason"].to_string();
    assert!(
        reason.contains("source changed during compilation: "),
        "{reason}"
    );
    assert!(reason.contains("/out/made"), "{reason}");
}

/// It has no results, and never answers whoever asks for contents.
fn store_whose_contents_hang() -> (tokio::runtime::Runtime, String) {
    use hyper::{service::service_fn, Response};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0");
    let server = rt.block_on(server).unwrap();
    let url = format!("grpc://{}", server.local_addr().unwrap());
    rt.spawn(async move {
        while let Ok((line, _)) = server.accept().await {
            let answer = service_fn(|q: hyper::Request<hyper::body::Incoming>| async move {
                if !q.uri().path().ends_with("/GetActionResult") {
                    std::future::pending::<()>().await;
                }
                Response::builder()
                    .header("content-type", "application/grpc")
                    .header("grpc-status", "5")
                    .body(String::new())
            });
            let serve = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
            tokio::spawn(serve.serve_connection(TokioIo::new(line), answer));
        }
    });
    (rt, url)
}
#[test]
fn a_session_that_is_lost_while_it_saves_is_told() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    let (_rt, url) = store_whose_contents_hang();
    let mut c = kiri(&b.app);
    c.arg("build").env("CI", "true").env("KIRI_STORE_URL", url);
    let mut child = c.stderr(Stdio::piped()).spawn().unwrap();
    let said = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut said = said.map(|l| l.unwrap()).filter(|l| l.starts_with("kiri: "));
    assert_eq!(said.next().unwrap(), "kiri: saving 1 result to the store");
    let session = child_of(&child, false).expect("it saves");
    kill(&[session.parse().unwrap()], libc::SIGKILL);
    let rest: Vec<_> = said.collect();
    let line = "kiri: the session ended before everything was saved";
    assert_eq!(rest, [line]);
    assert!(child.wait().unwrap().success());
}
/// The build is over at once, and whatever happens to its results, `kiri finish` tells it once.
#[test]
fn what_is_saved_later_is_waited_for_by_kiri_finish() {
    #[derive(PartialEq, Debug)]
    enum Meanwhile {
        Nothing,
        Ended,
        Killed,
    }
    let finish = |b: &Beside| {
        let out = kiri(&b.app).arg("finish").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        told(&out.stderr)
    };
    for case in [Meanwhile::Nothing, Meanwhile::Ended, Meanwhile::Killed] {
        let b = Beside::new("");
        write(&b.app.join("src/lib.rs"), "");
        let (_rt, url) = store_whose_contents_hang();
        let mut c = kiri(&b.app);
        c.arg("build").env("CI", "true").env("KIRI_STORE_URL", url);
        c.env("KIRI_SAVE", "later")
            .env("KIRI_NATIVE_METRICS", &b.log);
        let (mut child, session) = with_session(c.stderr(Stdio::piped()), &b.app);
        let mut said = Vec::new();
        child.stderr.take().unwrap().read_to_end(&mut said).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(b.count("session"), 0, "it waited");
        let line = "kiri: saving 1 result to the store; `kiri finish` waits for that";
        assert_eq!(told(&said), [line]);
        match case {
            Meanwhile::Nothing => {}
            Meanwhile::Ended => eventually("it stays", || !alive(&session.to_string())),
            Meanwhile::Killed => kill(&[session], libc::SIGKILL),
        }
        let last = finish(&b);
        if case == Meanwhile::Killed {
            let line = "kiri: the session ended before everything was saved";
            assert_eq!(last, [line]);
        } else {
            let lost = |l: &String| l.starts_with("kiri: 1 result was not stored: ");
            assert!(last.iter().any(lost), "{case:?}: {last:?}");
            assert_eq!(b.count("session"), 1, "it did not wait");
        }
        assert!(finish(&b).is_empty(), "{case:?}: told twice");
    }
}
/// Of two builds, one ends before the next begins, or both still save at the end.
#[test]
fn what_two_builds_lose_is_told_for_each() {
    for between in [true, false] {
        let b = Beside::new("");
        let (_rt, url) = store_whose_contents_hang();
        let mut said = Vec::new();
        for turn in 1..=2 {
            write(&b.app.join("src/lib.rs"), &format!("// {turn}"));
            let mut c = kiri(&b.app);
            c.env("CI", "true").env("KIRI_STORE_URL", &url);
            c.env("KIRI_SAVE", "later");
            c.env("KIRI_NATIVE_METRICS", &b.log);
            said.extend(told(&c.arg("build").output().unwrap().stderr));
            if between {
                eventually("it stays", || b.count("session") == turn);
            }
        }
        said.extend(told(&kiri(&b.app).arg("finish").output().unwrap().stderr));
        assert_eq!(b.count("session"), 2);
        let lost = said
            .iter()
            .filter(|l| l.contains("1 result was not stored: "));
        assert_eq!(lost.count(), 2, "{said:#?}");
    }
}
/// In CI the next step may write into the sources at once.
#[test]
fn what_changes_after_a_build_in_ci_does_not_lose_its_results() {
    let b = Beside::new("");
    // Kiri needs a moment to read this one, of which only the compiler tells.
    let input = b.app.join("input");
    let large = fs::File::create(&input).unwrap();
    large.set_len(2_000_000_000).unwrap();
    write(&b.app.join("src/lib.rs"), "");
    let rustc = Command::new("rustup").args(["which", "rustc"]).output();
    let rustc = rustc.ok().filter(|o| o.status.success());
    let rustc = rustc.map(|o| String::from_utf8(o.stdout).unwrap());
    let rustc = rustc.unwrap_or("rustc".into());
    let tells = b.app.with_file_name("tells");
    let text = format!(
        "#!/bin/sh\n'{}' \"$@\" || exit\nfor d; do case $d in */deps|*/out) \
         for f in \"$d\"/app-*.d; do [ -e \"$f\" ] && sed 's#: src/lib.rs#: src/lib.rs input#' \"$f\" > \"$f.new\" && echo input: >> \"$f.new\" && mv \"$f.new\" \"$f\"; done;; esac; done\nexit 0\n",
        rustc.trim()
    );
    script(&tells, &text);
    let run = |arg| {
        let mut c = kiri(&b.app);
        c.arg(arg).env("CI", "true").env("KIRI_SAVE", "later");
        c.env("KIRI_LOCAL_STORE", b.app.with_file_name("store"));
        c.env("RUSTC", &tells);
        let out = c.env("KIRI_NATIVE_METRICS", &b.log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    run("build");
    write(&input, "new");
    run("finish");
    assert_eq!(b.count("library_published"), 1, "{:?}", events(&b.log));
}
#[test]
fn after_kiri_finish_everything_is_in_the_store() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "pub fn f() {}");
    let run = |args: &[&str]| {
        let mut c = kiri(&b.app);
        c.args(args).env("CI", "true").env("KIRI_SAVE", "later");
        c.env("KIRI_LOCAL_STORE", b.app.with_file_name("store"));
        let out = c.env("KIRI_NATIVE_METRICS", &b.log).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        told(&out.stderr)
    };
    run(&["build"]);
    assert!(run(&["finish"]).is_empty());
    assert_eq!(b.count("library_published"), 1);
    fs::remove_dir_all(b.app.join("target")).unwrap();
    run(&["build"]);
    assert!(run(&["finish"]).is_empty());
    assert_eq!(b.count("library_hit"), 1);
}
/// A session that has stored everything may still tidy Kiri's own store.
#[test]
fn kiri_finish_does_not_wait_for_a_session_that_tidies_up() {
    let b = Beside::new("");
    write(&b.app.join("src/lib.rs"), "");
    // Too large, and whoever takes this lock waits until somebody reads it.
    let own = b.app.with_file_name("cache/kiri/store");
    write(&own.join("objects/large"), "");
    let large = fs::File::options()
        .write(true)
        .open(own.join("objects/large"));
    large.unwrap().set_len(20_000_000_000).unwrap();
    let lock = own.join("lock");
    let made = Command::new("mkfifo").arg(&lock).status();
    assert!(made.unwrap().success());
    let run = |arg| {
        let mut c = kiri(&b.app);
        c.arg(arg).env("CI", "true").env("KIRI_SAVE", "later");
        c.env("XDG_CACHE_HOME", b.app.with_file_name("cache"));
        c.env("KIRI_LOCAL_STORE", b.app.with_file_name("store"));
        c.env("KIRI_NATIVE_METRICS", &b.log).stderr(Stdio::piped());
        c.spawn().unwrap()
    };
    assert!(run("build").wait().unwrap().success());
    eventually("it is not stored", || b.count("session") == 1);
    let mut finish = run("finish");
    let start = Instant::now();
    let mut ended = false;
    while !ended && start.elapsed() < Duration::from_secs(20) {
        sleep(Duration::from_millis(20));
        ended = finish.try_wait().unwrap().is_some();
    }
    // Lets the session end, which was still there.
    fs::read(&lock).unwrap();
    let out = finish.wait_with_output().unwrap();
    assert!(ended && told(&out.stderr).is_empty(), "{ended} {out:?}");
}
/// Also if nothing is left to save when Cargo ends.
#[test]
fn what_is_lost_before_the_end_is_told_in_ci() {
    let b = Beside::new("");
    let test = "#[test] fn t() {
        while !std::path::Path::new(\"../go\").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }";
    write(&b.app.join("src/lib.rs"), test);
    let (_rt, url) = store_whose_contents_hang();
    let mut c = kiri(&b.app);
    c.args(["test", "--lib"]).env("CI", "true");
    c.env("KIRI_STORE_URL", url)
        .env("KIRI_NATIVE_METRICS", &b.log);
    let child = c.stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
    eventually("it is not lost", || !b.reasons().is_empty());
    write(&b.app.with_file_name("go"), "");
    let out = child.unwrap().wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let said = told(&out.stderr);
    let lost = |l: &&String| l.starts_with("kiri: 1 result was not stored: ");
    assert_eq!(said.iter().filter(lost).count(), 1, "{said:#?}");
}
#[test]
fn kiri_finish_does_not_wait_for_a_build_that_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("app");
    let (mut child, ids) = long_test(&dir);
    let out = kiri(&dir).arg("finish").output().unwrap();
    let line = "kiri: a build still runs, and its results are not waited for";
    assert_eq!(told(&out.stderr), [line]);
    kill(&ids, libc::SIGKILL);
    child.wait().unwrap();
}
/// Also in CI, where `kiri` waits until everything is stored.
#[test]
fn a_store_whose_contents_hang_costs_seconds() {
    let b = Beside::new("members=['l*']\n");
    for n in 0..8 {
        let toml = format!("[package]\nname='l{n}'\nversion='0.1.0'\nedition='2021'\n");
        write(&b.app.join(format!("l{n}/Cargo.toml")), &toml);
        let text = format!("pub fn f() -> u8 {{ {n} }}");
        write(&b.app.join(format!("l{n}/src/lib.rs")), &text);
    }
    write(&b.app.join("src/lib.rs"), "");
    let (_rt, url) = store_whose_contents_hang();
    let mut c = kiri(&b.app);
    c.args(["build", "--workspace"]).env("CI", "true");
    c.env("KIRI_STORE_URL", url)
        .env("KIRI_NATIVE_METRICS", &b.log);
    let mut c = c.stderr(Stdio::piped()).spawn().unwrap();
    let said = std::io::BufReader::new(c.stderr.take().unwrap());
    let mut said = std::io::BufRead::lines(said).map(|l| l.unwrap());
    assert!(said.any(|l| l.contains("Finished")));
    // How long the build takes depends on the machine.
    let end = Instant::now();
    said.for_each(drop);
    assert!(c.wait().unwrap().success());
    let took = end.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert_eq!(b.count("library_miss"), 9);
    let given_up = b.reasons().iter().any(|r| r == "no answer");
    assert!(given_up, "{:?}", b.reasons());
}

/// Reading a toolchain takes time, and a new machine does not know it.
#[test]
fn the_session_looks_at_the_compiler_before_the_first_compile() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    looks_at_the_compiler(&dir, &dir);
}
/// Cargo can be quicker than `kiri`. While others start sessions, `kiri` waits.
#[test]
fn a_question_before_the_session_runs_is_not_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let temporary = dir.join("tmp");
    let sessions = temporary.join(format!("kiri-runner-{}", unsafe { libc::geteuid() }));
    fs::create_dir_all(&sessions).unwrap();
    let turn = fs::File::create(sessions.join("starting")).unwrap();
    turn.lock().unwrap();
    std::thread::scope(|s| {
        s.spawn(|| looks_at_the_compiler(&dir, &temporary));
        // Longer than a Cargo that does not wait takes to ask.
        sleep(Duration::from_secs(2));
        drop(turn);
    });
}
/// A socket without a session would stay.
#[test]
fn nothing_stays_if_cargo_does_not_start() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = kiri(tmp.path());
    c.arg("build")
        .env("PATH", "/nowhere")
        .env("TMPDIR", tmp.path());
    let out = c.output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("could not start Cargo"), "{said}");
    let folder = format!("kiri-runner-{}", unsafe { libc::geteuid() });
    let left = fs::read_dir(tmp.path().join(folder)).unwrap();
    let left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["starting"]);
}
fn looks_at_the_compiler(dir: &Path, temporary: &Path) {
    let digests = dir.join("cache/kiri/digests");
    // Asks like Cargo does when it starts, and then takes long to get ready.
    script(
        &dir.join("cargo"),
        &format!(
            "#!/bin/sh\n\"$RUSTC_WRAPPER\" \"$RUSTC\" -vV\nfor i in $(seq 600); do\n\
             [ -n \"$(find {digests:?} -type f ! -name '*.turn')\" ] && exit; sleep .1\ndone\nexit 1\n"
        ),
    );
    let sysroot = Command::new("rustc").args(["--print", "sysroot"]).output();
    let sysroot = String::from_utf8(sysroot.unwrap().stdout).unwrap();
    let mut c = kiri(dir);
    c.env("TMPDIR", temporary);
    let mut path = vec![dir.to_owned()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    c.arg("build")
        .env("PATH", std::env::join_paths(path).unwrap());
    c.env("RUSTC", Path::new(sysroot.trim()).join("bin/rustc"));
    let out = c.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("\nhost: "));
}

/// The answer that each command gave which ran in one build, by its crate or package.
type Whys = std::collections::BTreeMap<String, String>;
fn whys(log: &Path) -> Whys {
    let ran = events(log).into_iter().filter(|e| {
        let phase = e["phase"].as_str().unwrap();
        phase.ends_with("_published") && e["crate"] != "build_script_build"
    });
    let why = ran.map(|e| {
        let name = e["crate"].as_str().or(e["package"].as_str()).unwrap();
        let kind = if e["package"].is_null() {
            ""
        } else {
            " script"
        };
        let mut why = e["why"].as_str().unwrap().to_owned();
        if let Some(names) = e["changed"].as_array() {
            let names: Vec<_> = names.iter().map(|n| n.as_str().unwrap()).collect();
            assert_eq!(e["changes"], names.len());
            why = names.join(", ");
        }
        (format!("{name}{kind}"), why)
    });
    why.collect()
}
/// Builds the same project again and again.
struct Again {
    b: Beside,
    env: Vec<(&'static str, String)>,
}
impl Again {
    fn new(more: &str) -> Self {
        let b = Beside::new(more);
        let env = vec![];
        Self { b, env }
    }
    fn write(&self, name: &str, text: &str) {
        write(&self.b.app.join(name), text);
    }
    /// In an empty target, so that every command that Kiri knows is asked for.
    fn build(&self, args: &[&str]) -> Whys {
        self.b.settle(
            events(&self.b.log)
                .iter()
                .filter(|e| e["phase"] == "session")
                .count(),
        );
        let _ = fs::remove_file(&self.b.log);
        let mut c = kiri(&self.b.app);
        c.args(args).envs(self.env.iter().map(|(k, v)| (k, v)));
        c.env("KIRI_NATIVE_METRICS", &self.b.log);
        c.env("XDG_CACHE_HOME", self.b.app.with_file_name("cache"));
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        eventually("the session does not end", || self.b.count("session") == 1);
        whys(&self.b.log)
    }
    fn set(&mut self, name: &'static str, value: &str) {
        self.env.retain(|(k, _)| *k != name);
        self.env.push((name, value.into()));
    }
    /// The files where Kiri remembers things.
    fn memory(&self) -> Vec<PathBuf> {
        let dir = self.b.app.with_file_name("cache/kiri/digests");
        let all = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
        all.filter(|p| p.is_file()).collect()
    }
}
fn is<const N: usize>(all: [(&str, &str); N]) -> Whys {
    all.map(|(k, v)| (k.into(), v.into())).into()
}
/// `app` uses `low`, a file, a module and a variable, and has a build script.
fn everything() -> Again {
    let mut a = Again::new("[dependencies]\nlow = { path = 'low' }");
    a.write(
        "low/Cargo.toml",
        "[package]\nname='low'\nversion='0.1.0'\nedition='2021'\n",
    );
    a.write("low/src/lib.rs", "pub fn f() -> u32 { 1 }");
    let main = "mod part; pub const T: &str = include_str!(\"text\"); pub const V: Option<&str> = option_env!(\"SOME_VARIABLE\"); pub fn g() -> u32 { low::f() + part::P }";
    a.write("src/lib.rs", main);
    a.write("src/part.rs", "pub const P: u32 = 1;");
    a.write("src/text", "one");
    a.write("data", "one");
    a.write(
        "build.rs",
        "fn main() { println!(\"cargo:rerun-if-changed=data\"); }",
    );
    a.set("SOME_VARIABLE", "secret-one");
    a
}
#[test]
fn an_event_names_the_input_that_changed() {
    let mut a = everything();
    let new = "new command";
    let first = is([("app", new), ("app script", new), ("low", new)]);
    assert_eq!(a.build(&["build"]), first);
    assert_eq!(a.build(&["build"]), is([]));
    a.write("src/part.rs", "pub const P: u32 = 2;");
    assert_eq!(a.build(&["build"]), is([("app", "src/part.rs")]));
    // It is restored, and still what the next one is compared with.
    a.write("src/part.rs", "pub const P: u32 = 1;");
    assert_eq!(a.build(&["build"]), is([]));
    a.write("src/text", "two");
    assert_eq!(a.build(&["build"]), is([("app", "src/text")]));
    a.set("SOME_VARIABLE", "secret-two");
    assert_eq!(a.build(&["build"]), is([("app", "variable SOME_VARIABLE")]));
    a.write("low/src/lib.rs", "pub fn f() -> u32 { 2 }");
    let both = is([("app", "library low"), ("low", "src/lib.rs")]);
    assert_eq!(a.build(&["build"]), both);
    // The file that it names now is new, but not what changed.
    let main = a.b.app.join("src/lib.rs");
    let text = fs::read_to_string(&main).unwrap();
    a.write("src/more.rs", "");
    a.write("src/lib.rs", &format!("mod more; {text}"));
    assert_eq!(a.build(&["build"]), is([("app", "src/lib.rs")]));
    a.write("data", "two");
    assert_eq!(a.build(&["build"]), is([("app script", "data")]));

    let told = fs::read_to_string(&a.b.log).unwrap();
    let kept = a.memory().into_iter().map(|p| fs::read(p).unwrap());
    let kept = kept.map(|b| String::from_utf8_lossy(&b).into_owned());
    let kept: Vec<_> = kept.collect();
    assert!(kept.iter().any(|t| t.contains("variable SOME_VARIABLE")));
    // Variables are often written as a list of their bytes.
    let bytes = b"secret-".map(|b| b.to_string()).join(",");
    let secret = |t: &String| t.contains("secret-") || t.contains(&bytes);
    assert!(!secret(&told) && !kept.iter().any(secret));
}
/// The list of installed packages is one of these files too.
#[test]
fn an_event_names_the_tool_that_a_build_script_can_find() {
    let mut a = everything();
    let tools = a.b.app.with_file_name("tools");
    let tool = tools.join("ninja");
    fs::create_dir(&tools).unwrap();
    write(&tool, "one");
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths([tools].into_iter().chain(std::env::split_paths(&path)));
    a.set("PATH", path.unwrap().to_str().unwrap());
    a.build(&["build"]);
    write(&tool, "two");
    assert_eq!(
        a.build(&["build"]),
        is([("app script", tool.to_str().unwrap())])
    );
    assert_eq!(a.build(&["build"]), is([]));
}
#[test]
fn an_event_names_a_file_that_a_macro_can_read() {
    let a = Again::new("[dependencies]\nmakes = { path = 'makes' }");
    a.write(
        "makes/Cargo.toml",
        "[package]\nname='makes'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
    );
    let makes = "#[proc_macro] pub fn page(_: proc_macro::TokenStream) -> proc_macro::TokenStream { format!(\"{:?}\", std::fs::read_to_string(\"page\").unwrap()).parse().unwrap() }";
    a.write("makes/src/lib.rs", makes);
    a.write("src/lib.rs", "pub const PAGE: &str = makes::page!();");
    a.write("page", "one");
    a.build(&["build"]);
    a.write("page", "two");
    assert_eq!(a.build(&["build"]), is([("app", "page")]));
    a.write("another", "");
    assert_eq!(a.build(&["build"]), is([("app", "another")]));
    // With another comment rustc can make the same macro, and then `app` is restored.
    let more =
        "#[proc_macro] pub fn more(t: proc_macro::TokenStream) -> proc_macro::TokenStream { t }";
    a.write("makes/src/lib.rs", &format!("{makes} {more}"));
    let both = is([("app", "library makes"), ("makes", "src/lib.rs")]);
    assert_eq!(a.build(&["build"]), both);
}
#[test]
fn an_event_tells_why_nothing_was_restored() {
    let mut a = everything();
    a.build(&["build"]);
    // Another profile is another command.
    let all = |why| is([("app", why), ("app script", why), ("low", why)]);
    assert_eq!(a.build(&["build", "--release"]), all("new command"));
    let store = a.b.app.with_file_name("cache/kiri/store");
    fs::remove_dir_all(&store).unwrap();
    assert_eq!(a.build(&["build"]), all("result gone"));
    for damage in [|p: &Path| fs::write(p, "{"), |p: &Path| fs::remove_file(p)] {
        fs::remove_dir_all(&store).unwrap();
        a.memory().iter().for_each(|p| damage(p).unwrap());
        assert_eq!(a.build(&["build"]), all("new command"));
    }
    // Such a machine is thrown away.
    a.set("CI", "true");
    a.set("KIRI_LOCAL_STORE", store.to_str().unwrap());
    fs::remove_dir_all(&store).unwrap();
    a.memory().iter().for_each(|p| fs::remove_file(p).unwrap());
    assert_eq!(a.build(&["build"]), all("not kept"));
    let kept = a.memory().into_iter().map(|p| fs::read(p).unwrap());
    let seen = |b: Vec<u8>| String::from_utf8_lossy(&b).contains("\"seen\"");
    assert!(!kept.into_iter().any(seen));
}

/// `app` uses `mid`, and that uses `low`.
fn chain() -> Again {
    let a = Again::new("[dependencies]\nmid = { path = 'mid' }");
    for (name, more) in [
        ("low", ""),
        ("mid", "[dependencies]\nlow = { path = '../low' }"),
    ] {
        let text = format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{more}");
        a.write(&format!("{name}/Cargo.toml"), &text);
    }
    a.write("low/src/lib.rs", "pub fn f() -> u32 { 1 }");
    a.write("mid/src/lib.rs", "pub fn f() -> u32 { low::f() }");
    let app = "pub fn f() -> u32 { mid::f() } #[test] fn t() { assert!(f() > 0) }";
    a.write("src/lib.rs", app);
    a
}
/// What Kiri says, and stdout. The target stays, as people have it.
fn says(a: &Again, args: &[&str]) -> (Vec<String>, String) {
    let mut c = kiri(&a.b.app);
    c.args(args).envs(a.env.iter().map(|(k, v)| (k, v)));
    // Otherwise a crate can end before those that it uses: it only waits for their metadata.
    c.env("CARGO_BUILD_JOBS", "1");
    c.env("XDG_CACHE_HOME", a.b.app.with_file_name("cache"));
    let out = c.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    (told(&out.stderr), String::from_utf8(out.stdout).unwrap())
}
#[test]
fn a_verbose_build_tells_why_each_crate_was_compiled() {
    let a = chain();
    let new = |name| format!("kiri: compiled {name}: new command in this folder");
    assert_eq!(says(&a, &["build", "-v"]).0, ["low", "mid", "app"].map(new));
    let edit = |n: u32| {
        // Cargo compares times.
        sleep(Duration::from_millis(1100));
        a.write("low/src/lib.rs", &format!("pub fn f() -> u32 {{ {n} }}"));
    };
    let mut changed = vec![
        "kiri: compiled low: src/lib.rs changed",
        "kiri: compiled mid: library low changed",
        "kiri: compiled app: library mid changed",
    ];
    edit(2);
    let (said, stdout) = says(&a, &["build", "--verbose"]);
    assert_eq!(
        (said, &*stdout),
        (changed.iter().map(|s| s.to_string()).collect(), "")
    );
    assert!(says(&a, &["build", "-v"]).0.is_empty());
    says(&a, &["test", "--lib"]);
    edit(3);
    // A test program holds what is below its libraries too.
    changed[2] = "kiri: compiled app (test): library low and 1 more changed";
    assert_eq!(says(&a, &["test", "-v", "--lib"]).0, changed);
}
#[test]
fn nobody_is_told_why_without_asking() {
    let a = chain();
    let more =
        "[dependencies]\nmid = { path = 'mid' }\n[[test]]\nname='t'\npath='t.rs'\nharness=false\n";
    package(&a.b.app, "app", more);
    a.write(
        "t.rs",
        "fn main() { println!(\"{:?}\", std::env::args().nth(1)) }",
    );
    assert!(says(&a, &["build"]).0.is_empty());
    // This one is for the test.
    let (said, stdout) = says(&a, &["test", "--test", "t", "--", "-v"]);
    assert!(said.is_empty(), "{said:?}");
    assert!(stdout.contains("Some(\"-v\")"), "{stdout}");
}
#[test]
fn a_verbose_build_tells_what_is_not_known_or_not_stored() {
    let mut a = chain();
    a.set("RUSTFLAGS", "-Csave-temps");
    let why = |name| format!("kiri: compiled {name}: not stored: argument -Csave-temps");
    assert_eq!(says(&a, &["build", "-v"]).0, ["low", "mid", "app"].map(why));
    a.set("RUSTFLAGS", "");
    a.set("CI", "true");
    let store = a.b.app.with_file_name("store").display().to_string();
    a.set("KIRI_LOCAL_STORE", &store);
    let (said, _) = says(&a, &["build", "-v"]);
    let line = "kiri: with CI set, Kiri does not remember inputs, so it cannot say why something was compiled";
    let said: Vec<_> = said
        .iter()
        .filter(|l| !l.contains(" to the store"))
        .collect();
    assert_eq!(said, [line]);
}

/// Cargo with workers that are not there, and one processor if `alone`.
#[cfg(target_os = "linux")]
fn without_workers(dir: &Path, alone: bool) -> Command {
    let mut c = kiri(dir);
    c.env("KIRI_STORE_URL", "grpc://127.0.0.1:1")
        .env("KIRI_NATIVE_METRICS", dir.join("events"))
        .env("KIRI_REMOTE", "on");
    if alone {
        let first = || unsafe {
            let mut all: libc::cpu_set_t = std::mem::zeroed();
            let size = std::mem::size_of_val(&all);
            libc::sched_getaffinity(0, size, &mut all);
            let cpu = (0..libc::CPU_SETSIZE as usize).find(|n| libc::CPU_ISSET(*n, &all));
            let mut one: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu.unwrap(), &mut one);
            match libc::sched_setaffinity(0, size, &one) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        };
        unsafe { c.pre_exec(first) };
    }
    c
}
/// A workspace of this many crates, and a compiler that notes when it starts and ends.
#[cfg(target_os = "linux")]
fn slow_crates(dir: &Path, crates: usize) -> PathBuf {
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers=['unit*']\nresolver='2'\n",
    );
    for n in 0..crates {
        let text = format!("[package]\nname='unit{n}'\nversion='0.1.0'\nedition='2021'\n");
        write(&dir.join(format!("unit{n}/Cargo.toml")), &text);
        write(&dir.join(format!("unit{n}/src/lib.rs")), "");
    }
    let rustc = Command::new("rustup").args(["which", "rustc"]).output();
    let rustc = rustc.ok().filter(|o| o.status.success());
    let rustc = rustc.map(|o| String::from_utf8(o.stdout).unwrap());
    let (rustc, log) = (rustc.unwrap_or("rustc".into()), dir.join("log"));
    let slow = dir.join("slow");
    let text = format!(
        "#!/bin/sh\ncase \" $* \" in *' --out-dir '*) ;; *) exec '{0}' \"$@\";; esac\n\
         echo + >> '{1}'\nsleep 0.3\n'{0}' \"$@\"\ncode=$?\necho - >> '{1}'\nexit $code\n",
        rustc.trim(),
        log.display()
    );
    script(&slow, &text);
    slow
}
/// How many ran, and how many at once.
#[cfg(target_os = "linux")]
fn at_once(dir: &Path) -> (usize, usize) {
    let (mut all, mut now, mut most) = (0, 0, 0);
    for l in fs::read_to_string(dir.join("log")).unwrap().lines() {
        match l {
            "+" => (all, now) = (all + 1, now + 1),
            _ => now -= 1,
        }
        most = most.max(now);
    }
    (all, most)
}

/// Cargo counts a command that waits for a worker as one that runs, so it is told to start more
/// than there are processors.
#[cfg(target_os = "linux")]
#[test]
fn what_runs_here_with_workers_takes_turns() {
    let processors = std::thread::available_parallelism().unwrap().get();
    let jobs = 32.max(2 * processors);
    let tmp = tempfile::tempdir().unwrap();
    let dir = &tmp.path().join("ws");
    let slow = slow_crates(dir, jobs);
    let mut build = without_workers(dir, false);
    build.args(["build", "-j", &jobs.to_string()]);
    let done = build.env("RUSTC", slow).output().unwrap();
    assert!(done.status.success(), "{done:?}");
    let (all, most) = at_once(dir);
    assert!(
        all == jobs && most <= processors,
        "{all} ran, {most} at once"
    );
}

/// It has the only turn, and its own compiles need none.
#[cfg(target_os = "linux")]
#[test]
fn a_build_script_that_builds_does_not_wait_for_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = &tmp.path().join("outer");
    package(dir, "outer", "exclude=['inner']\n");
    write(&dir.join("src/lib.rs"), "");
    package(&dir.join("inner"), "inner", "");
    write(&dir.join("inner/src/lib.rs"), "");
    write(
        &dir.join("build.rs"),
        "fn main() {\n    let cargo = std::env::var(\"CARGO\").unwrap();\n    \
         let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
         let done = std::process::Command::new(cargo).arg(\"build\").current_dir(\"inner\")\
         .env(\"CARGO_TARGET_DIR\", out).status();\n    assert!(done.unwrap().success());\n}\n",
    );
    let mut build = without_workers(dir, true);
    std::os::unix::process::CommandExt::process_group(&mut build, 0);
    let mut build = build.arg("build").spawn().unwrap();
    let start = Instant::now();
    let ended = loop {
        match build.try_wait().unwrap() {
            Some(status) => break status.success(),
            None if start.elapsed() > Duration::from_secs(60) => {
                // Also what the build script started.
                unsafe { libc::kill(-(build.id() as i32), libc::SIGKILL) };
                build.wait().unwrap();
                break false;
            }
            None => sleep(Duration::from_millis(50)),
        }
    };
    assert!(ended, "the build stands still or fails");
}

/// With workers Cargo starts more commands than there are processors, unless the user named a
/// number.
#[cfg(target_os = "linux")]
#[test]
fn cargo_gets_more_jobs_with_workers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = &tmp.path().join("app");
    package(dir, "app", "");
    write(&dir.join("src/lib.rs"), "");
    let own = dir.join("own");
    script(
        &own.join("cargo"),
        "#!/bin/sh\nfor a; do echo \"$a\"; done > arguments\n",
    );
    let path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(own.clone()).chain(std::env::split_paths(&path)));
    let path = path.unwrap();
    let given = |change: &dyn Fn(&mut Command)| {
        let mut c = without_workers(dir, true);
        c.env("PATH", &path);
        change(&mut c);
        if c.get_args().next().is_none() {
            c.arg("build");
        }
        assert!(c.status().unwrap().success());
        fs::read_to_string(dir.join("arguments")).unwrap()
    };
    let ours = "--config\nbuild.jobs=48\n";
    assert_eq!(given(&|_| ()), format!("build\n{ours}"));
    let after = given(&|c| {
        c.args(["-q", "clippy", "--", "-j2"]);
    });
    assert_eq!(after, format!("-q\nclippy\n{ours}--\n-j2\n"));
    let no = |what: &str, change: &dyn Fn(&mut Command)| {
        let given = given(change);
        assert!(!given.contains(ours), "{what}: {given}");
    };
    no("argument", &|c| {
        c.args(["build", "-j2"]);
    });
    no("setting", &|c| {
        c.args(["build", "--config", "build.jobs=2"]);
    });
    no("variable", &|c| {
        c.env("CARGO_BUILD_JOBS", "2");
    });
    no("documentation", &|c| {
        c.arg("doc");
    });
    no("no workers", &|c| {
        c.env_remove("KIRI_REMOTE");
    });
    no("a folder", &|c| {
        c.env("KIRI_STORE_URL", "file:///tmp/none");
    });
    no("below a turn", &|c| {
        c.env("KIRI_TURN", "1");
    });
    write(&dir.join(".cargo/config.toml"), "[build]\njobs = 2\n");
    no("file", &|_| ());
}

/// They share the tokens of one processor, though Cargo has many.
#[cfg(target_os = "linux")]
#[test]
fn what_cargo_starts_too_much_of_shares_the_processors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = &tmp.path().join("ws");
    let slow = slow_crates(dir, 12);
    // Whether another token is free. This script has the only one.
    write(
        &dir.join("unit0/build.rs"),
        r#"use std::{env::var, fs, process::Command};
fn main() {
    let flags = var("CARGO_MAKEFLAGS").unwrap();
    let from = flags.rsplit('=').next().unwrap().split(',').next().unwrap();
    let take = format!("timeout 1 head -c 1 <&{from} | wc -c");
    let taken = Command::new("sh").args(["-c", &take]).output().unwrap();
    let taken = String::from_utf8(taken.stdout).unwrap();
    fs::write("../seen", format!("{} {}", var("NUM_JOBS").unwrap(), taken.trim())).unwrap();
}
"#,
    );
    let mut build = without_workers(dir, true);
    let done = build.arg("build").env("RUSTC", slow).output().unwrap();
    assert!(done.status.success(), "{done:?}");
    // The build script is a crate too.
    assert_eq!(at_once(dir), (13, 1));
    assert_eq!(fs::read_to_string(dir.join("seen")).unwrap(), "1 0");
}

/// An edit moves the lines of all doctests below it, and rustdoc tells only the line.
#[test]
fn doctests_of_the_last_build_stay_in_a_small_store() {
    use cargo_kiri::worker::limit::trim;
    // Kiri makes links to the toolchain, which is not on the disk of temporary files everywhere.
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    package(&app, "app", "");
    let store = app.join("cache/kiri/store");
    let doctests = "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn a() {}\n\
                    /// ```\n/// assert_eq!(2, 2);\n/// ```\npub fn b() {}\n";
    // How many doctests are restored, and how many are stored. Prints why they ran.
    let test = || {
        let log = app.join("events");
        let _ = fs::remove_file(&log);
        let mut test = kiri(&app);
        test.args(["test", "--doc", "-v"]).env("CI", "true");
        let out = test.env("KIRI_NATIVE_METRICS", &log).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("2 passed"), "{out:?}");
        eprintln!("{:#?}", told(&out.stderr));
        let all = events(&log);
        ["library_hit", "library_published"].map(|phase| {
            let doctest = |e: &&serde_json::Value| e["crate"] == "rust_out" && e["phase"] == phase;
            all.iter().filter(doctest).count()
        })
    };
    // They begin on line `n`.
    let edit = |n: usize| {
        sleep(Duration::from_millis(1100)); // Cargo compares times.
        write(
            &app.join("src/lib.rs"),
            &format!("{}{doctests}", "\n".repeat(n)),
        );
    };
    let size = || -> u64 {
        let files = fs::read_dir(store.join("objects")).unwrap();
        files.map(|f| f.unwrap().metadata().unwrap().len()).sum()
    };
    let mut first = 0;
    for n in 0..=3 {
        edit(n);
        assert_eq!(test(), [0, 0], "line {n}, just compiled");
        assert_eq!(test(), [0, 2], "line {n}");
        if n == 0 {
            first = size();
        }
    }
    let limit = first + first / 2;
    assert!(size() > limit, "{} is small enough already", size());
    trim(&store, limit, limit).unwrap();
    edit(3);
    assert_eq!(test(), [2, 0]);
    edit(0);
    test();
    assert_eq!(test(), [0, 2], "an old one is still there");
}
