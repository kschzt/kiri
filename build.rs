//! Compiles the library that `src/worker/asked.rs` loads into build scripts.
use std::{env, path::Path, process::Command};

fn main() {
    let source = "src/worker/asked/listen.rs";
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={source}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let out = env::var_os("OUT_DIR").unwrap();
    let mut rustc = Command::new(env::var_os("RUSTC").unwrap());
    rustc
        .args([
            "--crate-name=listen",
            "--crate-type=cdylib",
            "--edition=2021",
        ])
        .args(["-Copt-level=2", "-Cpanic=abort", "-Cstrip=symbols"])
        // It uses the C library of the program that it is loaded into, whichever that is.
        .args(["-Clink-arg=-nostartfiles", "-Clink-arg=-nostdlib"])
        .args(["-Ctarget-feature=-crt-static", "--target"])
        .arg(env::var_os("TARGET").unwrap())
        .arg("-o")
        .arg(Path::new(&out).join("listen.so"))
        .arg(source);
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        let mut arg = std::ffi::OsString::from("-Clinker=");
        arg.push(linker);
        rustc.arg(arg);
    }
    let status = rustc.status().expect("rustc starts");
    assert!(status.success(), "cannot compile {source}");
}
