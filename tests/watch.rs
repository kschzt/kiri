//! The part of a remote build script run that is on the worker.
#![cfg(target_os = "linux")]
use std::{
    collections::BTreeSet, ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::Path, process::Command,
};

fn watch(dir: &Path, script: &str) -> (i32, BTreeSet<Vec<u8>>) {
    let list = dir.join("list");
    let done = Command::new(env!("CARGO_BIN_EXE_kiri"))
        .arg("--watch-build-script")
        .args([&dir.join("archive"), &list, &dir.join("asked")])
        .args(["/bin/sh", "-c", script])
        .env("OUT_DIR", dir.join("out"))
        .current_dir(dir.join("package"))
        .status()
        .unwrap();
    let looked = fs::read(list).unwrap();
    let looked = looked.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
    (done.code().unwrap(), looked)
}

#[test]
fn lists_what_a_script_looks_for() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    fs::create_dir(dir.join("out")).unwrap();
    fs::create_dir(dir.join("package")).unwrap();
    fs::write(dir.join("package/here"), "").unwrap();
    let script = "cat here gone; ls .. >/dev/null; test -d ../out/; /bin/sh -c 'test -e deeper/x' & wait; exit 3";
    let (code, looked) = watch(&dir, script);
    assert_eq!(code, 3);
    assert!(!dir.join("archive").exists());
    let has = |name: &str| looked.contains(dir.join("package").join(name).as_os_str().as_bytes());
    for name in ["here", "gone", "deeper/x", "../", "../out"] {
        assert!(
            has(name),
            "{name} is not in {:?}",
            looked.iter().map(|p| OsStr::from_bytes(p))
        );
    }
    // It did not list that one.
    assert!(!has("../out/"));
    assert_eq!(watch(&dir, "kill -9 $$").0, 137);
    assert_eq!(watch(&dir, "echo 1 >\"$OUT_DIR/made\"").0, 0);
    assert!(dir.join("archive").is_file());
}
