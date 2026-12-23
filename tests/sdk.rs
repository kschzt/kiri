//! CLI proof: independent sources and process invocations, no external programs.
#![cfg(all(target_os = "linux", target_arch = "aarch64"))]
use anyhow::{ensure, Result};
use cargo_kiri::Blob;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::Command,
};

// Header fixtures deliberately cannot run. Assembly must not execute them.
fn fixture(inputs: &Path) -> Result<()> {
    for name in [
        "linux/usr/bin/sh",
        "linux/usr/bin/bash",
        "linux/usr/bin/cc",
        "linux/usr/bin/ld",
        "linux/usr/bin/ar",
        "linux/usr/bin/env",
        "linux/usr/bin/date",
        "linux/usr/bin/mktemp",
        "linux/lib/ld-linux-aarch64.so.1",
        "rust/bin/cargo",
        "rust/bin/rustc",
        "rust/bin/rustdoc",
    ] {
        let file = inputs.join(name);
        fs::create_dir_all(file.parent().unwrap())?;
        let mut header = [0; 20];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        header[16] = 3;
        header[18] = 183;
        fs::write(&file, header)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    symlink("usr/bin", inputs.join("linux/bin"))?;
    let std = inputs.join("rust/lib/rustlib/aarch64-unknown-linux-gnu/lib");
    fs::create_dir_all(&std)?;
    fs::write(std.join("libstd-demo.rlib"), b"fixture")?;
    Ok(())
}

fn sdk(args: &[&str], success: bool) -> Result<Vec<u8>> {
    sdk_at(Path::new("/"), args, success)
}

fn sdk_at(cwd: &Path, args: &[&str], success: bool) -> Result<Vec<u8>> {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-kiri"))
        .current_dir(cwd)
        .env_clear()
        .args(["kiri", "sdk"])
        .args(args)
        .output()?;
    ensure!(
        out.status.code() == Some(if success { 0 } else { 1 }),
        "unexpected SDK exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

#[test]
fn sdk_reproducibility_and_tamper() -> Result<()> {
    sdk(&["doctor"], true)?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let a = root.join("a");
    let b = root.join("b");
    fixture(&a)?;
    fixture(&b)?;
    sdk(&["doctor", a.to_str().unwrap()], true)?;
    let lock = root.join("sdk.lock");
    let bytes = sdk(&["lock", a.to_str().unwrap()], true)?;
    ensure!(
        bytes == sdk(&["lock", b.to_str().unwrap()], true)?,
        "independent locks differ"
    );
    fs::write(&lock, &bytes)?;
    let pin = Blob::bytes(&bytes).hash;
    let lock = lock.to_str().unwrap();
    let build = |src: &Path, dst: &Path, ok| {
        sdk(
            &[
                "build",
                lock,
                &pin,
                src.to_str().unwrap(),
                dst.to_str().unwrap(),
            ],
            ok,
        )
    };
    let one = root.join("one");
    let two = root.join("two");
    ensure!(
        build(&a, &one, true)? == build(&b, &two, true)?,
        "root identity mismatch"
    );
    let verify = |dst: &Path, ok| sdk(&["verify", lock, &pin, dst.to_str().unwrap()], ok);
    ensure!(
        verify(&one, true)? == verify(&two, true)?,
        "readback mismatch"
    );
    build(&a, &one, false)?;
    verify(&one, true)?;
    let binary = one.join("opt/rust/bin/cargo");
    fs::write(&binary, b"tampered")?;
    fs::File::open(binary)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))?;
    verify(&one, false)?;
    verify(&two, true)?;
    let out = root.join("not-published");
    fs::write(a.join("rust/lib/new"), b"extra input")?;
    build(&a, &out, false)?;
    ensure!(!out.exists(), "unverified input published");
    fs::remove_file(a.join("rust/lib/new"))?;
    symlink("../../b/rust/bin/cargo", a.join("rust/escape"))?;
    build(&a, &out, false)?;
    fs::remove_file(a.join("rust/escape"))?;
    fs::create_dir_all(a.join("linux/opt/vendor"))?;
    sdk(&["lock", a.to_str().unwrap()], false)?;
    fs::write(lock, b"{}")?;
    build(&b, &out, false)?;
    let mut recipe: serde_json::Value = serde_json::from_slice(&bytes)?;
    recipe["command"] = "forbidden".into();
    let modified = serde_json::to_vec(&recipe)?;
    fs::write(lock, &modified)?;
    sdk(
        &[
            "build",
            lock,
            &Blob::bytes(&modified).hash,
            b.to_str().unwrap(),
            out.to_str().unwrap(),
        ],
        false,
    )?;
    ensure!(!out.exists(), "invalid recipe published");
    Ok(())
}

// Real TOML inheritance, path traversal within the checkout and one registry
// package. No Cargo or input program can help discovery (empty environment,
// no src files and an invalid build.rs).
fn project(top: &Path) -> Result<()> {
    fs::create_dir_all(top.join("ws/member"))?;
    fs::create_dir_all(top.join("ws/neighbor"))?;
    fs::write(
        top.join("rust-toolchain.toml"),
        "[toolchain]\nchannel='1.94.0'\n",
    )?;
    fs::write(top.join("ws/Cargo.toml"), "[workspace]\nmembers=['member','neighbor']\n[workspace.package]\nversion='1.2.3'\n[workspace.dependencies]\nneighbor={path='neighbor'}\n")?;
    fs::write(top.join("ws/member/Cargo.toml"), "[package]\nname='member'\nversion.workspace=true\n[dependencies]\nneighbor.workspace=true\nfake-sys='1'\n")?;
    fs::write(top.join("ws/member/build.rs"), "do not execute")?;
    fs::write(
        top.join("ws/neighbor/Cargo.toml"),
        "[package]\nname='neighbor'\nversion.workspace=true\n",
    )?;
    fs::write(top.join("ws/Cargo.lock"), format!("version=4\n[[package]]\nname='member'\nversion='1.2.3'\n[[package]]\nname='neighbor'\nversion='1.2.3'\n[[package]]\nname='fake-sys'\nversion='1.0.0'\nsource='registry+https://github.com/rust-lang/crates.io-index'\nchecksum='{}'\n", "a".repeat(64)))?;
    Ok(())
}

fn vendor(top: &Path, payload: &[u8]) -> Result<()> {
    let pkg = top.join("fake-sys-1.0.0");
    fs::create_dir_all(&pkg)?;
    fs::write(pkg.join("Cargo.toml"), payload)?;
    fs::write(
        pkg.join(".cargo-checksum.json"),
        serde_json::to_vec(&serde_json::json!({
            "package":"a".repeat(64), "files":{"Cargo.toml":Blob::bytes(payload).hash}
        }))?,
    )?;
    Ok(())
}

#[test]
fn checkout_recipe_pins_independent_supplies() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path().canonicalize()?;
    let (a, b) = (t.join("a"), t.join("b"));
    project(&a)?;
    project(&b)?;
    let plan = sdk_at(&a, &["checkout", "ws"], true)?;
    ensure!(
        plan == sdk_at(&b, &["checkout", "ws"], true)?,
        "host path leaked into recipe"
    );
    let info: serde_json::Value = serde_json::from_slice(&plan)?;
    ensure!(
        info["registry_archive_sha256"]["fake-sys-1.0.0"] == "a".repeat(64)
            && info["local_build_scripts"][0] == "member"
            && info["supplies"].is_null()
    );
    fs::write(
        b.join("ws/neighbor/Cargo.toml"),
        "[package]\nname='neighbor'\nversion.workspace=true\n# edit\n",
    )?;
    ensure!(
        plan != sdk_at(&b, &["checkout", "ws"], true)?,
        "local manifest edit not bound"
    );
    fs::write(
        b.join("rust-toolchain.toml"),
        "[toolchain]\nchannel='stable'\n",
    )?;
    sdk_at(&b, &["checkout", "ws"], false)?;
    project(&b)?;
    fs::write(
        b.join("ws/Cargo.toml"),
        "[workspace]\nmembers=['../../secret']\n",
    )?;
    sdk_at(&b, &["checkout", "ws"], false)?;
    project(&b)?;
    symlink(t.join("a/ws/member"), b.join("ws/alias"))?;
    fs::write(b.join("ws/Cargo.toml"), "[workspace]\nmembers=['alias']\n")?;
    sdk_at(&b, &["checkout", "ws"], false)?;
    let (v, w) = (t.join("v"), t.join("w"));
    let data = b"[package]\nname='fake-sys'\nversion='1.0.0'\n";
    vendor(&v, data)?;
    vendor(&w, data)?;
    let propose =
        |dir: &Path, ok| sdk_at(&a, &["checkout-vendor", "ws", dir.to_str().unwrap()], ok);
    let inventory = propose(&v, true)?;
    ensure!(inventory == propose(&w, true)?);
    let value: serde_json::Value = serde_json::from_slice(&inventory)?;
    let vendor_pin = value["proposed_vendor_tree_sha256"].as_str().unwrap();
    let inputs = t.join("inputs");
    fixture(&inputs)?;
    let lock = t.join("sdk.lock");
    let lock_bytes = sdk(&["lock", inputs.to_str().unwrap()], true)?;
    let pin = Blob::bytes(&lock_bytes).hash;
    fs::write(&lock, lock_bytes)?;
    let root = t.join("root");
    sdk(
        &[
            "build",
            lock.to_str().unwrap(),
            &pin,
            inputs.to_str().unwrap(),
            root.to_str().unwrap(),
        ],
        true,
    )?;
    let verified = |ok| {
        sdk_at(
            &a,
            &[
                "checkout-verify",
                "ws",
                lock.to_str().unwrap(),
                &pin,
                root.to_str().unwrap(),
                w.to_str().unwrap(),
                vendor_pin,
            ],
            ok,
        )
    };
    sdk_at(
        &a,
        &[
            "checkout-verify",
            "ws",
            lock.to_str().unwrap(),
            &pin,
            root.to_str().unwrap(),
            w.to_str().unwrap(),
            vendor_pin,
            "missing-native-module",
        ],
        false,
    )?;
    let receipt: serde_json::Value = serde_json::from_slice(&verified(true)?)?;
    ensure!(
        receipt["supplies"]["vendor_tree_sha256"] == vendor_pin
            && receipt["compile_link_test_qualified"] == false
    );
    // Forged, internally consistent directory-source metadata is not approval.
    vendor(
        &w,
        b"[package]\nname='fake-sys'\nversion='1.0.0'\n# altered\n",
    )?;
    propose(&w, true)?;
    verified(false)?;
    fs::write(w.join("fake-sys-1.0.0/Cargo.toml"), data)?;
    propose(&w, false)?;
    vendor(&w, data)?;
    symlink("Cargo.toml", w.join("fake-sys-1.0.0/injected"))?;
    propose(&w, false)?;
    fs::remove_dir_all(&w)?;
    fs::create_dir(&w)?;
    propose(&w, false)?;
    Ok(())
}

fn add_listed_file(pkg: &Path, key: &str, bytes: &[u8]) -> Result<()> {
    let dest = pkg.join(key);
    fs::create_dir_all(dest.parent().unwrap())?;
    fs::write(dest, bytes)?;
    let check = pkg.join(".cargo-checksum.json");
    let mut list: serde_json::Value = serde_json::from_slice(&fs::read(&check)?)?;
    list["files"][key] = Blob::bytes(bytes).hash.into();
    fs::write(check, serde_json::to_vec(&list)?)?;
    Ok(())
}

#[test]
fn vendor_package_cargo_metadata_is_inert_and_pinned() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path().canonicalize()?;
    let src = t.join("src");
    project(&src)?;
    let manifest = b"[package]\nname='fake-sys'\nversion='1.0.0'\n";
    let (a, b) = (t.join("a"), t.join("b"));
    let pkg = b.join("fake-sys-1.0.0");
    let config = ".cargo/config.toml";
    let audit = ".cargo/audit.toml";
    // Deliberately not valid TOML: no parsing or consultation of either file.
    for dir in [&a, &b] {
        vendor(dir, manifest)?;
        let pkg = dir.join("fake-sys-1.0.0");
        add_listed_file(&pkg, config, b"[\xff")?;
        add_listed_file(&pkg, audit, b"[\xfe")?;
    }
    let propose =
        |dir: &Path, ok| sdk_at(&src, &["checkout-vendor", "ws", dir.to_str().unwrap()], ok);
    let approved = propose(&a, true)?;
    ensure!(
        approved == propose(&b, true)?,
        "independent vendor proposals differ"
    );
    let proposal: serde_json::Value = serde_json::from_slice(&approved)?;
    let vendor_pin = proposal["proposed_vendor_tree_sha256"].as_str().unwrap();
    let inputs = t.join("inputs");
    fixture(&inputs)?;
    let lock = t.join("sdk.lock");
    let lock_bytes = sdk(&["lock", inputs.to_str().unwrap()], true)?;
    let lock_pin = Blob::bytes(&lock_bytes).hash;
    fs::write(&lock, lock_bytes)?;
    let root = t.join("root");
    sdk(
        &[
            "build",
            lock.to_str().unwrap(),
            &lock_pin,
            inputs.to_str().unwrap(),
            root.to_str().unwrap(),
        ],
        true,
    )?;
    let verify = |ok| {
        sdk_at(
            &src,
            &[
                "checkout-verify",
                "ws",
                lock.to_str().unwrap(),
                &lock_pin,
                root.to_str().unwrap(),
                b.to_str().unwrap(),
                vendor_pin,
            ],
            ok,
        )
    };
    verify(true)?;
    fs::write(pkg.join(config), b"changed")?;
    propose(&b, false)?;
    add_listed_file(&pkg, config, b"changed")?;
    ensure!(
        approved != propose(&b, true)?,
        "changed self-consistent config not bound"
    );
    verify(false)?;

    for forbidden in [
        ".cargo/config",
        ".cargo/config.toml.bak",
        ".cargo/credentials.toml",
        ".cargo/other.toml",
        ".cargo/nested/audit.toml",
        "sub/.cargo/config.toml",
        "sub/.cargo/audit.toml",
        ".ssh/config",
        ".git/config",
        ".gnupg/key",
        ".env",
    ] {
        fs::remove_dir_all(&b)?;
        vendor(&b, manifest)?;
        add_listed_file(&pkg, forbidden, b"fixture")?;
        propose(&b, false)?;
    }
    fs::remove_dir_all(&b)?;
    vendor(&b, manifest)?;
    add_listed_file(&pkg, config, b"fixture")?;
    fs::write(pkg.join(audit), b"unlisted")?;
    propose(&b, false)?;
    fs::remove_file(pkg.join(audit))?;
    fs::create_dir(pkg.join(".cargo/extra"))?;
    propose(&b, false)?;
    fs::remove_dir(pkg.join(".cargo/extra"))?;
    fs::remove_file(pkg.join(config))?;
    propose(&b, false)?;
    let outside = t.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("config.toml"), b"fixture")?;
    symlink(outside.join("config.toml"), pkg.join(config))?;
    propose(&b, false)?;
    fs::remove_file(pkg.join(config))?;
    fs::hard_link(outside.join("config.toml"), pkg.join(config))?;
    propose(&b, false)?;
    fs::remove_dir_all(pkg.join(".cargo"))?;
    symlink(&outside, pkg.join(".cargo"))?;
    propose(&b, false)?;
    Ok(())
}
