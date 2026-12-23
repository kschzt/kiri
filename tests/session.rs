//! One session for each build, from start to finish, with the installed program.
#![cfg(unix)]
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::{
            fs::PermissionsExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const KIRI: &str = env!("CARGO_BIN_EXE_kiri");

fn write(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}
fn script(p: &Path, text: &str) {
    write(p, text);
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
    package(
        tmp.path(),
        "sleeper",
        "[[test]]\nname='t'\npath='t.rs'\nharness=false\n",
    );
    write(&tmp.path().join("t.rs"), SLEEPER);
    let mut child = kiri(tmp.path())
        .args(["test", "--test", "t"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ids = tmp.path().join("ids");
    eventually("the test does not start", || ids.exists());
    let ids = fs::read_to_string(ids).unwrap();
    let ids: Vec<_> = ids.split(' ').collect();
    assert!(ids.iter().all(|p| alive(p)));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    eventually("processes stay", || !ids.iter().any(|p| alive(p)));
}

/// It cannot pass that signal on.
/// The Cargo or the session that this `kiri` started.
fn child_of(kiri: &Child, cargo: bool) -> String {
    let mut all = Command::new("ps");
    all.args(["-ax", "-o", "pid=,ppid=,comm="]);
    let all = String::from_utf8(all.output().unwrap().stdout).unwrap();
    let kiri = kiri.id().to_string();
    let mut all = all
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>());
    let found = all.find(|p| p[1] == kiri && p[2].ends_with("cargo") == cargo);
    found.expect("it runs")[0].to_owned()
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
    let (cargo, session) = (child_of(&child, true), child_of(&child, false));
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
        let cargo = child_of(&child, true);
        let session = [child_of(&child, false).parse().unwrap()];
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
        std::fs::remove_dir_all(std::path::Path::new(&session).parent().unwrap()).unwrap();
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
    package(tmp.path(), "stuck", "");
    write(&tmp.path().join("src/lib.rs"), "");
    let wait = "fn main() { std::fs::write(\"started\", \"\").unwrap(); std::thread::sleep(std::time::Duration::from_secs(20)); }";
    write(&tmp.path().join("build.rs"), wait);
    let mut child = kiri(tmp.path())
        .arg("build")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = tmp.path().join("started");
    eventually("the script does not start", || started.exists());
    let cargo = child_of(&child, true);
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
    package(tmp.path(), "talk", "");
    write(&tmp.path().join("src/main.rs"), TALK);
    let (mut master, mut slave) = (0, 0);
    let null = std::ptr::null_mut();
    assert_eq!(0, unsafe {
        libc::openpty(&mut master, &mut slave, null, null.cast(), null.cast())
    });
    let (master, slave) = unsafe { (fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut cmd = kiri(tmp.path());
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
    package(tmp.path(), "own", "");
    write(&tmp.path().join("src/lib.rs"), "");
    let own = tmp.path().join("own.sh");
    script(&own, "#!/bin/sh\necho x >> own.log\nexec \"$@\"\n");
    let config = format!("[build]\nrustc-wrapper='{}'\n", own.display());
    write(&tmp.path().join(".cargo/config.toml"), &config);
    let out = kiri(tmp.path()).arg("build").output().unwrap();
    assert!(out.status.success());
    assert!(tmp.path().join("own.log").exists());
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
    package(tmp.path(), "pipe", "");
    write(&tmp.path().join("src/lib.rs"), "");
    let slow = tmp.path().join("slow.py");
    // A store that accepts connections and never answers.
    write(
        &slow,
        "import socket,time\ns=socket.socket(socket.AF_UNIX)\ns.bind('s')\ns.listen(99)\nprint(flush=True)\ntime.sleep(600)\n",
    );
    let mut store = Command::new("python3")
        .arg(&slow)
        .current_dir(tmp.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    store.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    let url = format!("reapi+unix://{}/s", tmp.path().display());
    let start = Instant::now();
    let out = kiri(tmp.path())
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
    let build = |edit: u32| {
        // All of it changes: the state of a compile that is done in a moment is not stored.
        let functions: String = (0..3000)
            .map(|n| format!("pub fn f{n}(x: u32) -> u32 {{ x + {n} + {edit} }}\n"))
            .collect();
        write(&app.join("src/lib.rs"), &functions);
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
    assert_eq!(build(1), ["state_stored"]);
    assert_eq!(build(2), ["state_loaded", "state_stored"]);
    // The state of the first build leads nowhere now, so it goes before anything else.
    let both = size();
    trim(&store, 0, both).unwrap();
    assert!(size() < both);
    assert_eq!(build(2), ["library_hit"]);
    // Enough for the latest result, but not for its state too.
    trim(&store, 0, size() / 2).unwrap();
    assert_eq!(build(2), ["library_hit"]);
    assert_eq!(build(3), ["state_stored"]);
    assert_eq!(build(4)[0], "state_loaded");
}
