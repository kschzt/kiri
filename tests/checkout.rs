//! Real Cargo in a private, unconfigured user environment. No SDK or server.
use anyhow::{ensure, Result};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::Command,
};

fn invoke(root: &Path, cache: &Path, op: &str, code: i32) -> Result<String> {
    Ok(run(root, cache, op, code, &["--verbose"])?.0)
}

fn run(root: &Path, cache: &Path, op: &str, code: i32, flags: &[&str]) -> Result<(String, String)> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-kiri"));
    cmd.current_dir(root)
        .env_clear()
        .args(["kiri", "local"])
        .arg(cache)
        .arg(op)
        .args(flags)
        .env("KIRI_SENTINEL", "not-for-the-compiler");
    for key in ["PATH", "HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("CARGO_HOME", root.parent().unwrap().join("empty-home"));
    let out = cmd.output()?;
    let log = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.code() == Some(code),
        "unexpected local status: {log}"
    );
    Ok((log.into_owned(), String::from_utf8(out.stdout)?))
}

// Only filenames in this build's library event count, never a cache-wide glob.
fn verify_rlib(report: &str, source: &Path, target: &Path) -> Result<std::path::PathBuf> {
    let mut found = None;
    for line in report.lines() {
        let msg: serde_json::Value = serde_json::from_str(line)?;
        if msg["reason"] != "compiler-artifact"
            || msg["target"]["name"] != "diskprobe"
            || msg["target"]["src_path"].as_str().map(Path::new) != Some(source)
            || msg["target"]["kind"] != serde_json::json!(["lib"])
            || msg["profile"]["test"] != false
        {
            continue;
        }
        for name in msg["filenames"].as_array().into_iter().flatten() {
            let Some(path) = name.as_str().map(Path::new) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "rlib") {
                ensure!(
                    path.is_absolute() && path.canonicalize()?.starts_with(target),
                    "reported library outside selected target: {path:?}"
                );
                let meta = path.metadata()?;
                ensure!(meta.is_file() && meta.len() > 0, "not a library: {path:?}");
                found = Some(path.to_owned());
            }
        }
    }
    found.ok_or_else(|| anyhow::anyhow!("Cargo did not report an rlib for {source:?}"))
}

#[test]
fn unrelated_or_stale_rlib_does_not_qualify() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let target = base.join("selected");
    let source = base.join("src/lib.rs");
    let stale = target.join("debug/libdiskprobe.rlib");
    fs::create_dir_all(stale.parent().unwrap())?;
    fs::write(&stale, b"leftover")?;
    let event = |src: &Path, file: &Path| {
        serde_json::json!({"reason": "compiler-artifact", "profile": {"test": false},
            "target": {"name": "diskprobe", "kind": ["lib"], "src_path": src},
            "filenames": [file]})
        .to_string()
    };
    let wrong = base.join("other/libdiskprobe.rlib");
    fs::create_dir(wrong.parent().unwrap())?;
    fs::write(&wrong, b"other target")?;
    for report in [
        event(&base.join("other/lib.rs"), &stale),
        event(&source, &target.join("missing.rlib")),
        event(&source, &wrong),
    ] {
        ensure!(verify_rlib(&report, &source, &target).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires unprivileged user, host Cargo"]
fn checkout_dirty_retained_and_fallback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("project");
    let cache = base.join("cache");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='diskprobe'\nversion='0.1.0'\nedition='2021'\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        r#"mod leaf;
        #[test] fn check() {
            assert!(std::env::var_os("KIRI_SENTINEL").is_none());
            assert!(std::fs::metadata("fail-now").is_err());
            assert_eq!(leaf::value(), 1);
        }"#,
    )?;
    let leaf = root.join("src/leaf.rs");
    let original = "pub fn value() -> u32 { 1 }";
    fs::write(&leaf, original)?;
    fs::write(root.join(".env"), "ignored")?;
    ensure!(fs::read_dir(&cache)?.next().is_none());
    let test = |code| invoke(&root, &cache, "test", code);
    let cold = test(0)?;
    let entries = fs::read_dir(&cache)?.collect::<std::io::Result<Vec<_>>>()?;
    ensure!(entries.len() == 1, "expected one initial target: {cold}");
    let target = entries[0].path();
    ensure!(
        cold.lines()
            .any(|l| l == format!("KIRI local cold target={target:?}")),
        "{cold}"
    );
    fs::write(root.join(".env"), "also ignored")?;
    let warm = test(0)?;
    ensure!(
        warm.contains("local retained") && warm.contains("Fresh diskprobe"),
        "{warm}"
    );
    fs::write(root.join("fail-now"), "")?;
    let note = "Reusing the target directory, not a test result.";
    let (quiet, harness) = run(&root, &cache, "test", 101, &[])?;
    ensure!(
        quiet.contains("local retained") && !quiet.contains(note),
        "{quiet}"
    );
    ensure!(harness.contains("test check ... FAILED"), "{harness}");
    let (runtime, harness) = run(&root, &cache, "test", 101, &["--verbose"])?;
    ensure!(
        runtime.contains("local retained") && runtime.contains("Fresh diskprobe"),
        "{runtime}"
    );
    ensure!(runtime.contains(note) && harness.contains("test check ... FAILED"));
    ensure!(!cold.contains(note));
    fs::remove_file(root.join("fail-now"))?;
    let old = leaf.metadata()?.modified()?;
    fs::write(&leaf, original.replace('1', "2"))?;
    fs::File::open(&leaf)?.set_modified(old)?;
    ensure!(test(101)?.contains("local cold"));
    fs::write(&leaf, original)?;
    ensure!(test(0)?.contains("local retained"));
    fs::remove_file(&leaf)?;
    test(101)?;
    fs::write(&leaf, original)?;
    let (build, report) = run(
        &root,
        &cache,
        "build",
        0,
        &["--verbose", "--message-format=json"],
    )?;
    // The upstream runner uses --nocapture. Preserve both sides of the layout
    // diagnosis even on success, before the fixture's temporary cache is removed.
    eprintln!(
        "initial target={target:?} legacy debug/libdiskprobe.rlib={}\n{build}{report}",
        target.join("debug/libdiskprobe.rlib").is_file()
    );
    ensure!(
        build
            .lines()
            .any(|l| l == format!("KIRI local retained target={target:?}")),
        "build did not retain the initial target"
    );
    ensure!(!build.contains(note));
    let source = root.join("src/lib.rs");
    let artifact = verify_rlib(&report, &source, &target)?;
    // Model an incomplete output, not a live crash. All fixture processes have exited.
    fs::File::create(&artifact)?;
    ensure!(artifact.metadata()?.len() == 0);
    // Reclaim just the reported target; neither the private parent nor other keys.
    fs::remove_dir_all(&target)?;
    let (rebuilt, report) = run(&root, &cache, "build", 0, &["--message-format=json"])?;
    ensure!(
        rebuilt
            .lines()
            .any(|l| l == format!("KIRI local cold target={target:?}")),
        "{rebuilt}"
    );
    verify_rlib(&report, &source, &target)?;
    let (_, verdict) = run(&root, &cache, "test", 0, &[])?;
    ensure!(
        verdict.lines().any(|l| l == "test check ... ok"),
        "{verdict}"
    );
    let check_reason = |code, reason: &str| -> Result<String> {
        let log = invoke(&root, &cache, "check", code)?;
        let prefix = format!("KIRI local uncached reason={reason} target=");
        ensure!(log.lines().any(|line| line.starts_with(&prefix)), "{log}");
        Ok(log)
    };
    let asset = root.join("src/private-project-name.txt");
    fs::write(&asset, "not a Rust source")?;
    check_reason(0, "nonstandard-source")?;
    fs::remove_file(asset)?;
    // Kiri cannot read this as Rust text, but Cargo need not read an unused module.
    let unreadable_text = root.join("src/private_project_name.rs");
    fs::write(&unreadable_text, [0xff])?;
    check_reason(0, "identity-unavailable")?;
    fs::remove_file(unreadable_text)?;
    fs::write(root.join("build.rs"), "fn main() {}")?;
    check_reason(0, "build-script")?;
    fs::write(
        root.join("build.rs"),
        "compile_error!(\"must execute\"); fn main() {}",
    )?;
    ensure!(check_reason(101, "build-script")?.contains("error: must execute"));
    fs::write(root.join("Cargo.toml"), "not valid toml")?;
    check_reason(101, "metadata-unavailable")?;
    let alias = base.join("alias");
    symlink(&cache, &alias)?;
    invoke(&root, &alias, "build", 1)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o755))?;
    invoke(&root, &cache, "build", 1)?;
    Ok(())
}
