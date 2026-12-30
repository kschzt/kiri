//! Compiles the library that `src/worker/asked.rs` loads into build scripts.
use std::{env, path::Path, process::Command};

fn main() {
    let source = "src/worker/asked/listen.rs";
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/worker/asked");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let out = env::var_os("OUT_DIR").unwrap();
    // One for the user's machine, and two for a worker: `trap` for the program itself, `every`
    // for each one that it starts. The first uses `dlsym`, which may be in a library that the
    // program does not have; then it matters only if it is used.
    for (name, more) in [
        ("listen", &[][..]),
        ("trap", &["--cfg=trap", "-Crelro-level=partial"]),
        ("every", &["--cfg=every"]),
    ] {
        compile(
            source,
            &Path::new(&out).join(name).with_extension("so"),
            more,
        );
    }
}
fn compile(source: &str, to: &Path, more: &[&str]) {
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
        .arg(to)
        .args(more)
        .arg(source);
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        let mut arg = std::ffi::OsString::from("-Clinker=");
        arg.push(linker);
        rustc.arg(arg);
    }
    let status = rustc.status().expect("rustc starts");
    assert!(status.success(), "cannot compile {source}");
}
