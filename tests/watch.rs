//! The part of a remote run that is on the worker.
#![cfg(target_os = "linux")]
use std::{
    collections::BTreeSet, ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::Path, process::Command,
};

/// The names in this part of what was seen.
fn part(dir: &Path, name: &str) -> Vec<Vec<u8>> {
    let seen = fs::read(dir.join("seen")).unwrap();
    let mut names = seen.split(|b| *b == 0).map(<[u8]>::to_vec);
    while let Some(part) = names.next() {
        let all: Vec<_> = names.by_ref().take_while(|n| !n.is_empty()).collect();
        if part == name.as_bytes() {
            return all;
        }
    }
    panic!("no part {name}")
}
fn watch(dir: &Path, script: &str) -> (i32, BTreeSet<Vec<u8>>) {
    let done = Command::new(env!("CARGO_BIN_EXE_kiri"))
        .args([
            OsStr::new("--watch"),
            dir.as_ref(),
            "".as_ref(),
            "".as_ref(),
        ])
        .args(["/bin/sh", "-c", script])
        .current_dir(dir.join("package"))
        .status()
        .unwrap();
    let code = done.code().unwrap();
    assert_eq!(part(dir, "code"), [code.to_string().into_bytes()]);
    (code, part(dir, "looked").into_iter().collect())
}

#[test]
fn lists_what_a_program_looks_for() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    fs::create_dir(dir.join("out")).unwrap();
    fs::create_dir(dir.join("package")).unwrap();
    fs::write(dir.join("package/here"), "").unwrap();
    let script = "cat here gone; echo ../* >/dev/null; test -d ../out/; /bin/sh -c 'test -e deeper/x' & wait; exit 3";
    let (code, looked) = watch(&dir, script);
    assert_eq!(code, 3);
    let has = |name: &str| looked.contains(dir.join("package").join(name).as_os_str().as_bytes());
    for name in ["here", "gone", "deeper/x", "../out"] {
        assert!(
            has(name),
            "{name} is not in {:?}",
            looked.iter().map(|p| OsStr::from_bytes(p))
        );
    }
    let (_, top) = watch(&dir, "echo /* >/dev/null; test -d /");
    assert!(top.contains(&b"/"[..]) && top.contains(&b"//"[..]));
    // It listed the one and not the other.
    assert!(looked.contains(dir.join("").as_os_str().as_bytes()));
    assert!(!looked.contains(dir.join("out/").as_os_str().as_bytes()));
    assert_eq!(watch(&dir, "kill -9 $$").0, 137);
    // In this order; the first was started by whoever watches.
    watch(&dir, "/bin/cat here; :");
    let real = |p: &str| {
        fs::canonicalize(p)
            .unwrap()
            .into_os_string()
            .into_encoded_bytes()
    };
    let own = env!("CARGO_BIN_EXE_kiri").as_bytes().to_vec();
    let (sh, cat) = (real("/bin/sh"), real("/bin/cat"));
    let expected = [&sh, &own, &cat, &sh].map(Vec::clone);
    assert_eq!(part(&dir, "started"), expected);
}
#[test]
fn lists_what_it_cannot_compare() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    for d in ["out", "package"] {
        fs::create_dir(dir.join(d)).unwrap();
    }
    fs::write(dir.join("package/here"), "").unwrap();
    let texts = |list: &str| {
        let list = part(&dir, list).into_iter();
        list.map(|n| String::from_utf8(n).unwrap())
            .collect::<Vec<_>>()
    };
    let package = |name: &str| dir.join("package").join(name).to_str().unwrap().to_owned();
    // What is gone again changed nothing.
    let script = "echo x >new; echo y >>here; echo z >short; rm short; cat here >/dev/null";
    watch(&dir, script);
    let changed = ["/dev/null".into(), package("here"), package("new")];
    assert_eq!(texts("changed"), changed);
    assert!(texts("strange").is_empty(), "{:?}", texts("strange"));
    // Which system this is, and in which groups the user is.
    for script in ["uname", "groups"] {
        watch(&dir, script);
        assert!(texts("strange")[0].contains("system call"), "{script}");
    }
    // The run ends with what a worker cannot answer.
    let script = "test -e /proc/nothing; test -e /proc/version; echo >late";
    let (code, looked) = watch(&dir, script);
    assert!(code == 137 && !dir.join("package/late").exists());
    assert!(looked.contains(&b"/proc/version"[..]));
    assert!(texts("strange")[0].contains("/proc/version"));
    assert_eq!(texts("gone"), ["/proc/nothing"]);
    // Nobody waits for the first, and the second holds the output of the program.
    watch(&dir, "sleep 9 >/dev/null 2>&1 &");
    assert!(texts("strange")[0].contains("in the background"));
    watch(&dir, "sleep 0.1 &");
    assert!(texts("strange").is_empty(), "{:?}", texts("strange"));
    fs::write(dir.join("package/options"), "-O2 -march=native").unwrap();
    for script in ["true -march=native; echo", "/bin/true @options"] {
        watch(
            &dir,
            &format!("/bin/sh -c '/bin/{script}'").replace("/bin//bin", "/bin"),
        );
        assert!(texts("strange")[0].contains("processor"), "{script}");
    }
    // The user's machine does not know the link.
    let (_, looked) = watch(&dir, "ln -s ../out link; test -e link/x");
    assert!(looked.contains(package("../out/x").as_bytes()));
    // About itself, by its number.
    let (_, looked) = watch(&dir, "test -e /proc/$$/exe; test -e /proc/1/exe");
    for p in ["/proc/self/exe", "/proc/1/exe"] {
        assert!(looked.contains(p.as_bytes()), "{p}");
    }
}
/// The kernel takes away what a process has open a moment before it says that it has ended.
#[test]
fn who_ends_after_the_first_program_is_not_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    for d in ["out", "package"] {
        fs::create_dir(dir.join(d)).unwrap();
    }
    for _ in 0..150 {
        let several = "for i in 1 2 3 4; do /bin/sh -c ':; exit' & done";
        assert_eq!(watch(&dir, several).0, 0);
        let strange = part(&dir, "strange");
        let strange: Vec<_> = strange.iter().map(|s| OsStr::from_bytes(s)).collect();
        assert!(strange.is_empty(), "{strange:?}");
    }
}
