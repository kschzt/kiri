//! Host-trust checkout oracle: no dependencies or server.
#![cfg(target_os = "linux")]

#[path = "common/libtest.rs"]
mod libtest;

use anyhow::{ensure, Context, Result};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

// Each test leaves an independent execution witness, including the failing one.
// Keep the admitted source free of external compile-time input markers.
const MAIN: &str = r#"
fn main() {}
#[cfg(test)] fn ran(name: &str) { std::fs::write(format!("runs/{name}"), "ran").unwrap(); }
#[cfg(not(feature="alternate"))] #[test] fn default_case() { ran("default_case"); }
#[cfg(feature="alternate")] #[test] fn alternate_case() { ran("alternate_case"); }
#[cfg(debug_assertions)] #[test] fn debug_case() { ran("debug_case"); }
#[cfg(not(debug_assertions))] #[test] fn release_case() { ran("release_case"); assert!(!cfg!(feature="alternate")); }
#[test] fn payload() { ran("payload"); assert_eq!(INPUT, "good"); }
"#;

struct Trial<'a> {
    root: &'a Path,
    cache: &'a Path,
}

impl Trial<'_> {
    // Run identical selection against a brand new plain target and the persistent
    // Kiri cache. Assert both against the fixture, not just against each other:
    // a compile error and a failing libtest both return 101.
    fn compare(
        &self,
        flags: &[&str],
        expected: &[(&str, &str)],
        error: Option<&str>,
        class: &str,
    ) -> Result<String> {
        let entries = || {
            fs::read_dir(self.cache)?
                .map(|e| Ok(e?.file_name()))
                .collect::<std::io::Result<std::collections::BTreeSet<_>>>()
        };
        let before = entries()?;
        let plain_target = tempfile::tempdir()?;
        let runs = self.root.join("runs");
        let mut selection = String::new();
        for kiri in [false, true] {
            fs::create_dir(&runs)?;
            let mut cmd = if kiri {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-kiri"));
                cmd.args(["kiri", "local"]);
                if class.starts_with("cargo-owned ") {
                    cmd.arg("--cargo-owned");
                }
                cmd.arg(self.cache).arg("test");
                cmd
            } else {
                let mut cmd = Command::new("cargo");
                cmd.args(["test", "--offline", "--target-dir"])
                    .arg(plain_target.path());
                if class.starts_with("cargo-owned ") {
                    cmd.arg("--locked");
                }
                cmd
            };
            cmd.current_dir(self.root).env_clear();
            for k in ["PATH", "HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"] {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
            if !class.starts_with("cargo-owned ") {
                cmd.arg("--bins");
            }
            let out = cmd
                .env("CARGO_HOME", self.root.parent().unwrap().join("cargo-home"))
                .arg("--verbose")
                .args(flags)
                .output()?;
            let stdout = std::str::from_utf8(&out.stdout)?;
            let stderr = std::str::from_utf8(&out.stderr)?;
            let code = if error.is_some() || expected.iter().any(|(_, v)| *v == "FAILED") {
                101
            } else {
                0
            };
            ensure!(
                out.status.code() == Some(code),
                "kiri={kiri}: {stdout}\n{stderr}"
            );
            if let Some(message) = error {
                ensure!(stderr.contains(message), "{stderr}");
            }
            let actual = libtest::verdicts(stdout)?;
            let mut wanted = expected.to_vec();
            wanted.sort_unstable();
            ensure!(
                actual == wanted,
                "kiri={kiri}: wanted {wanted:?}, got {stdout}"
            );
            let mut witnesses = fs::read_dir(&runs)?
                .map(|e| Ok(e?.file_name().into_string().unwrap()))
                .collect::<std::io::Result<Vec<_>>>()?;
            witnesses.sort_unstable();
            assert_eq!(
                witnesses,
                wanted.iter().map(|(name, _)| *name).collect::<Vec<_>>()
            );
            fs::remove_dir_all(&runs)?;
            if kiri {
                let lines: Vec<_> = stderr
                    .lines()
                    .filter(|s| s.starts_with("KIRI local "))
                    .collect();
                let [line] = lines.as_slice() else {
                    anyhow::bail!("expected one selection: {stderr}")
                };
                selection = line
                    .strip_prefix(&format!("KIRI local {class} target="))
                    .with_context(|| format!("expected {class}: {stderr}"))?
                    .to_owned();
                if class.starts_with("uncached ") {
                    ensure!(entries()? == before, "bypass persisted state");
                }
                if (class == "retained" && flags.is_empty())
                    || (class == "cargo-owned retained" && flags == ["--workspace", "--tests"])
                {
                    ensure!(
                        stderr.contains("Fresh input_probe"),
                        "not a warm baseline: {stderr}"
                    );
                }
            }
        }
        Ok(selection)
    }
}

#[test]
#[ignore = "requires unprivileged Linux user, plain host Cargo"]
fn checkout_input_mutations_match_clean_cargo() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let root = base.join("project");
    let cache = base.join("cache");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    let t = Trial {
        root: &root,
        cache: &cache,
    };
    fs::write(root.join("Cargo.toml"), "[package]\nname='input_probe'\nversion='0.1.0'\nedition='2021'\n[features]\nalternate=[]\n")?;
    let main = root.join("src/main.rs");
    fs::write(&main, format!("const INPUT: &str = \"good\";\n{MAIN}"))?;
    let green = [
        ("debug_case", "ok"),
        ("default_case", "ok"),
        ("payload", "ok"),
    ];
    let baseline = t.compare(&[], &green, None, "cold")?;
    assert_eq!(t.compare(&[], &green, None, "retained")?, baseline);
    // Same selected target directory, but Cargo must select a different harness.
    let feature = [
        ("alternate_case", "ok"),
        ("debug_case", "ok"),
        ("payload", "ok"),
    ];
    assert_eq!(
        t.compare(&["--all-features"], &feature, None, "retained")?,
        baseline
    );
    let release = [
        ("alternate_case", "ok"),
        ("release_case", "FAILED"),
        ("payload", "ok"),
    ];
    assert_eq!(
        t.compare(&["--all-features", "--release"], &release, None, "retained")?,
        baseline
    );
    assert_eq!(t.compare(&[], &green, None, "retained")?, baseline);

    let red = [
        ("debug_case", "ok"),
        ("default_case", "ok"),
        ("payload", "FAILED"),
    ];
    let input = root.join("guide.md");
    let change_input = || -> Result<()> {
        let meta = input.metadata()?;
        fs::write(&input, "oops")?;
        fs::File::open(&input)?.set_modified(meta.modified()?)?;
        assert_eq!(input.metadata()?.modified()?, meta.modified()?);
        assert_eq!(input.metadata()?.len(), meta.len());
        Ok(())
    };
    fs::write(
        &main,
        format!("const INPUT: &str = include_str!(\"../guide.md\");\n{MAIN}"),
    )?;
    fs::write(&input, "good")?;
    let include = "uncached reason=external-input-marker";
    t.compare(&[], &green, None, include)?;
    change_input()?;
    t.compare(&[], &red, None, include)?;

    // A build script reads a non-Rust input outside src/. Neither the script nor
    // the test source changes again. A stale generated value would be green.
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=guide.md");
        let value = std::fs::read_to_string("guide.md").expect("generator needs guide.md");
        std::fs::write(std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("payload"), value).unwrap();
    }"#,
    )?;
    fs::write(
        main,
        format!(
            "const INPUT: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/payload\"));\n{MAIN}"
        ),
    )?;
    fs::write(&input, "good")?;
    // Keep the admitted target in place; use its presence as a guard against
    // publishing any generated-input target alongside it.
    let bypass = "uncached reason=build-script";
    t.compare(&[], &green, None, bypass)?;
    change_input()?;
    t.compare(&[], &red, None, bypass)?;
    fs::remove_file(input)?;
    t.compare(&[], &[], Some("generator needs guide.md"), bypass)?;
    Ok(())
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires pinned native ARM64 GNU Cargo"]
fn native_archive_edit_matches_clean_cargo() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let root = base.join("project");
    let cache = base.join("cache");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='native_probe'\nversion='0.1.0'\nedition='2021'\n",
    )?;
    fs::write(
        root.join("Cargo.lock"),
        "version=4\n[[package]]\nname='native_probe'\nversion='0.1.0'\n",
    )?;
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=value.c");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let obj = out.join("value.o");
    assert!(Command::new("cc").args(["-c", "value.c", "-o"]).arg(&obj).status().unwrap().success());
    assert!(Command::new("ar").arg("crs").arg(out.join("libvalue.a")).arg(obj).status().unwrap().success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=value");
}"#,
    )?;
    fs::write(
        root.join("src/lib.rs"),
        r#"extern "C" { fn native_value() -> i32; }
#[test] fn linked_value() {
    std::fs::write("runs/linked_value", "ran").unwrap();
    assert_eq!(unsafe { native_value() }, 41);
}"#,
    )?;
    let trial = Trial {
        root: &root,
        cache: &cache,
    };
    let input = root.join("value.c");
    let parent = "int native_value(void) { return 41; }\n";
    let flags = ["-p", "native_probe", "--lib"];
    let green = [("linked_value", "ok")];
    fs::write(&input, parent)?;
    let target = trial.compare(&flags, &green, None, "cargo-owned cold")?;
    // Only the C source changes. A stale archive or test binary stays green.
    fs::write(&input, parent.replace("41", "42"))?;
    assert_eq!(
        trial.compare(
            &flags,
            &[("linked_value", "FAILED")],
            None,
            "cargo-owned retained"
        )?,
        target
    );
    fs::write(input, parent)?;
    assert_eq!(
        trial.compare(&flags, &green, None, "cargo-owned retained")?,
        target
    );
    Ok(())
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires pinned native ARM64 GNU Cargo"]
fn locked_workspace_matches_clean_cargo() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let root = base.join("project");
    let cache = base.join("cache");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("helper/src"))?;
    fs::create_dir_all(root.join(".cargo"))?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers=['helper']\n[package]\nname='input_probe'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nhelper={path='helper'}\n")?;
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname='helper'\nversion='0.1.0'\nedition='2021'\n",
    )?;
    fs::write(
        root.join("build.rs"),
        r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); println!("cargo:rustc-env=PROBE=ready"); }"#,
    )?;
    let main = root.join("src/main.rs");
    let lib = root.join("helper/src/lib.rs");
    fs::create_dir(root.join("tests"))?;
    fs::write(
        root.join("tests/cli.rs"),
        r#"#[test] fn payload() {
        let cli = std::process::Command::new(env!("CARGO_BIN_EXE_input_probe")).output().unwrap();
        std::fs::write("runs/payload", "ran").unwrap();
        assert!(cli.status.success()); assert_eq!(cli.stdout, b"ready:1\n");
    }"#,
    )?;
    let cli = r#"fn main() { println!("{}:{}", env!("PROBE"), helper::value()); }"#;
    fs::write(&main, cli)?;
    fs::write(&lib, "pub fn value() -> u32 { 1 }")?;
    let config = root.join(".cargo/config.toml");
    let runner = root.join("probe-runner");
    let marker = root.join("probe-runner.ran");
    fs::write(&runner, "#!/bin/sh\ntouch \"$0.ran\"\nexit 42\n")?;
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o700))?;
    let inactive = "[target.'cfg(all(target_os = \"windows\", target_env = \"msvc\"))']\nrustflags=['--invalid']\n[target.wasm32-wasip1]\nrunner='./probe-runner'\n[target.riscv64gc-unknown-linux-gnu]\nrunner=['./probe-runner']\nrustflags='--invalid'\n";
    fs::write(&config, inactive)?;
    let trial = Trial {
        root: &root,
        cache: &cache,
    };
    fs::write(root.join("Cargo.lock"), "version=4\n[[package]]\nname='helper'\nversion='0.1.0'\n[[package]]\nname='input_probe'\nversion='0.1.0'\ndependencies=['helper']\n")?;
    let good = [("payload", "ok")];
    let bad = [("payload", "FAILED")];
    let cold = trial.compare(&["--workspace", "--tests"], &good, None, "cargo-owned cold")?;
    let retained = "cargo-owned retained";
    assert_eq!(
        trial.compare(&["--workspace", "--tests"], &good, None, retained)?,
        cold
    );
    fs::write(
        &lib,
        r#"pub fn value() -> u32 { 22 }
        #[test] fn library_only() { std::fs::write("../runs/library_only", "ran").unwrap(); assert_eq!(value(), 22); }"#,
    )?;
    let integration = ["-p", "input_probe", "--test", "cli"];
    assert_eq!(trial.compare(&integration, &bad, None, retained)?, cold);
    assert_eq!(
        trial.compare(
            &["--package", "helper", "--lib"],
            &[("library_only", "ok")],
            None,
            retained
        )?,
        cold
    );
    fs::write(main, cli.replace("helper::value()", "helper::value() - 21"))?;
    assert_eq!(trial.compare(&integration, &good, None, retained)?, cold);
    assert_eq!(fs::read_to_string(&config)?, inactive);
    assert!(!marker.exists());
    let active = "[target.aarch64-unknown-linux-gnu]\nrunner='./probe-runner'";
    for invalid in [
        active,
        "[build]\ntarget-dir='elsewhere'",
        "[target.aarch64-unknown-linux-gnu]\nrustflags=[]",
        "[target.typo-unknown-linux-gnu]\nrunner='false'",
        "[target.wasm32-wasip1]\nlinker='false'",
        "[target.wasm32-wasip1]\nrunner=[]",
        "[target.wasm32-wasip1]\nrustflags=[1]",
        "[alias]\nt='test'",
        "include=['elsewhere.toml']",
        "[build]\ntarget='i686-unknown-linux-gnu'",
        "[env]\nX='yes'",
        "[build]\nrustc-wrapper='false'",
        "[target.'cfg(unix)']\nrunner='false'",
    ] {
        fs::write(
            &config,
            format!("{invalid}\n[target.i686-unknown-linux-gnu]\nrunner='false'\n"),
        )?;
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-kiri"))
            .current_dir(&root)
            .args(["kiri", "local", "--cargo-owned"])
            .arg(&cache)
            .arg("test")
            .env_clear()
            .env("HOME", &base)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .output()?;
        let log = String::from_utf8(out.stderr)?;
        ensure!(
            !out.status.success()
                && log.contains("unsupported root Cargo config")
                && !log.contains("KIRI local "),
            "{log}"
        );
    }
    assert!(!marker.exists());
    // Positive control: the same runner is executable and Cargo uses it on host.
    fs::write(&config, active)?;
    let target = tempfile::tempdir()?;
    let control = Command::new("cargo")
        .current_dir(&root)
        .env_clear()
        .env("HOME", &base)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .args([
            "test",
            "--locked",
            "--offline",
            "--test",
            "cli",
            "--target-dir",
        ])
        .arg(target.path())
        .output()?;
    ensure!(!control.status.success() && marker.is_file(), "{control:?}");
    Ok(())
}
