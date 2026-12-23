//! What a person sees from the two installed commands, run as they would run them.
#![cfg(not(any(feature = "offline-proof", feature = "managed-runner")))]
use std::{
    path::Path,
    process::{Command, Output},
};

const ENTRIES: [(&str, &[&str]); 2] = [
    (env!("CARGO_BIN_EXE_kiri"), &[]),
    // Cargo starts `cargo kiri ...` this way.
    (env!("CARGO_BIN_EXE_cargo-kiri"), &["kiri"]),
];

fn command(program: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir);
    for key in ["KIRI_STORE_URL", "RUSTC_WRAPPER", "CARGO_TARGET_DIR"] {
        cmd.env_remove(key);
    }
    cmd
}

fn each(args: &[&str], check: impl Fn(Output)) {
    let dir = tempfile::tempdir().unwrap();
    for (program, prefix) in ENTRIES {
        let mut cmd = command(program, dir.path());
        check(cmd.args(prefix).args(args).output().unwrap());
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn help_and_version() {
    for args in [
        &["--help"][..],
        &["-h"],
        &["help"],
        &["help", "local"],
        &["local", "--help"],
    ] {
        each(args, |out| {
            assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
            let help = text(&out.stdout);
            assert!(help.contains("Usage: kiri <command>") && help.contains("  local DIR"));
            assert_eq!(help.contains("  build, check, test"), cfg!(unix));
            assert_eq!(help.contains("  sdk "), cfg!(target_os = "linux"));
        });
    }
    for flag in ["--version", "-V"] {
        each(&[flag], |out| {
            assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
            let version = concat!("kiri ", env!("CARGO_PKG_VERSION"), "\n");
            assert_eq!(text(&out.stdout), version);
        });
    }
    each(&[], |out| {
        assert!(out.status.code() == Some(2) && out.stdout.is_empty());
        assert!(text(&out.stderr).contains("Usage: kiri <command>"));
    });
}

#[test]
fn errors_are_sentences_with_a_next_step() {
    let refused = |args: &[&str], code, expected: &str| {
        each(args, |out| {
            let err = text(&out.stderr);
            assert!(
                out.status.code() == Some(code) && out.stdout.is_empty(),
                "{out:?}"
            );
            assert!(
                err.starts_with("kiri: ") && err.lines().count() == 1,
                "{err}"
            );
            assert!(err.contains(expected), "{err}");
        });
    };
    refused(&["bogus"], 2, "Run `cargo kiri --help`");
    refused(&["local"], 1, "mkdir -m 700");
    #[cfg(unix)]
    refused(&["local", "/nonexistent/dir", "test"], 1, "mkdir -m 700");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    refused(
        &["local", "--cargo-owned", "/tmp", "test"],
        1,
        "does not support this platform",
    );
    #[cfg(target_os = "linux")]
    refused(&["explain", "test"], 1, "Use `build`, `check` or `test`");
}

#[cfg(unix)]
#[test]
fn missing_cargo_says_how_to_get_it() {
    let dir = tempfile::tempdir().unwrap();
    for (program, prefix) in ENTRIES {
        let mut cmd = command(program, dir.path());
        cmd.args(prefix).arg("test").env("PATH", dir.path());
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("https://rustup.rs"), "{out:?}");
    }
}

/// The test program prints its arguments and exits with the status in `CODE`.
#[cfg(unix)]
#[test]
fn cargo_keeps_its_arguments_output_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[workspace]\n[[test]]\nname='echo'\npath='echo.rs'\nharness=false\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("echo.rs"),
        r#"fn main() {
            println!("{:?}", std::env::args().skip(1).collect::<Vec<_>>());
            std::process::exit(std::env::var("CODE").unwrap().parse().unwrap());
        }"#,
    )
    .unwrap();
    let own = ["--help", "-V", "help", "kiri", "--", "--version"];
    let run = |program: &str, prefix: &[&str], flags: &[&str], code: &str, store: Option<&str>| {
        let mut cmd = command(program, dir);
        cmd.args(prefix).args(["test", "--offline", "-q"]);
        cmd.args(flags).arg("--").args(own).env("CODE", code);
        cmd.envs(store.map(|url| ("KIRI_STORE_URL", url)));
        cmd.output().unwrap()
    };
    // Success, a failing test, another failure status, and a Cargo usage error.
    for (flags, code) in [
        (&[][..], "0"),
        (&[], "101"),
        (&[], "3"),
        (&["--bogus"], "0"),
    ] {
        let cargo = run("cargo", &[], flags, code, None);
        assert_eq!(
            text(&cargo.stdout).contains(&format!("{own:?}")),
            flags.is_empty(),
            "{cargo:?}"
        );
        for (program, prefix) in ENTRIES {
            for (store, notices) in [(None, 0), (Some(""), 0), (Some("file:///unused"), 1)] {
                let kiri = run(program, prefix, flags, code, store);
                assert_eq!(kiri.status, cargo.status, "{kiri:?}");
                assert_eq!(kiri.stdout, cargo.stdout, "{kiri:?}");
                let err = text(&kiri.stderr);
                assert_eq!(err.matches("KIRI_STORE_URL").count(), notices, "{err}");
                assert!(!err.contains("KIRI {"), "{err}");
            }
        }
    }
}
