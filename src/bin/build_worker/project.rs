//! Explicit per-project local store. A reader never creates state in its parent store.
use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::Path,
    process::Command,
};

fn private_directory(path: &Path) -> bool {
    path.is_absolute()
        && path.canonicalize().is_ok_and(|p| p == path)
        && path.symlink_metadata().is_ok_and(|m| {
            m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
        })
}
pub(super) fn run(args: Vec<OsString>) -> io::Result<i32> {
    let [mode, store, sep, cargo, argv @ ..] = args.as_slice() else {
        return Err(io::Error::other(
            "expected writer|reader STORE -- CARGO [ARGS...]",
        ));
    };
    if !(mode == "writer" || mode == "reader") || sep != "--" {
        return Err(io::Error::other(
            "expected writer|reader STORE -- CARGO [ARGS...]",
        ));
    }
    let base = env::current_dir()?;
    let path = Path::new(store);
    let mut stock = Command::new(cargo);
    stock.args(argv);
    let enabled = cfg!(feature = "isolated-depfile-experiment")
        && base.join("Cargo.toml").is_file()
        && path.starts_with(&base)
        && path != base
        && private_directory(path)
        && [
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "KIRI_STORE_URL",
            "KIRI_ISOLATED_DEPFILE_STORE",
        ]
        .iter()
        .all(|n| env::var_os(n).is_none());
    if !enabled {
        return Err(stock.exec());
    }
    for sub in ["objects", "entries"] {
        let p = path.join(sub);
        match fs::symlink_metadata(&p) {
            Ok(_) if private_directory(&p) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(stock.exec()),
        }
    }
    let Some(s) = path.to_str() else {
        return Err(stock.exec());
    };
    let Ok(wrapper) = env::current_exe() else {
        return Err(stock.exec());
    };
    let mut wrapped = Command::new(cargo);
    wrapped
        .args(argv)
        .env("RUSTC_WRAPPER", wrapper)
        .env("KIRI_ISOLATED_DEPFILE_STORE", store)
        .env("KIRI_STORE_URL", format!("file://{s}"))
        .env("KIRI_STORE_ROLE", mode)
        .env(
            "KIRI_PROJECT_REPORTED_INPUTS",
            OsStr::new("stock-product-v1"),
        )
        .env("KIRI_BINARY_DEP_DISCOVERY", "missing");
    super::owner::run_or(wrapped, Some(stock)).map_err(io::Error::other)
}
