//! Opt-in native delegate. A missing interpreter is a pre-launch cache failure.
#[cfg(unix)]
fn main() -> std::io::Result<()> {
    use std::{
        env, io,
        os::unix::{fs::MetadataExt, process::CommandExt},
        path::Path,
        process::Command,
    };
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [kind, tool, sep, raw @ ..] = args.as_slice() else {
        return Err(io::Error::other(
            "expected cc|ar ABSOLUTE_TOOL -- [ARGS...]",
        ));
    };
    if !(kind == "cc" || kind == "ar") || sep != "--" || !Path::new(tool).is_absolute() {
        return Err(io::Error::other(
            "expected cc|ar ABSOLUTE_TOOL -- [ARGS...]",
        ));
    }
    let me = env::current_exe()?.metadata()?;
    let target = Path::new(tool).metadata()?;
    if (me.dev(), me.ino()) == (target.dev(), target.ino()) {
        return Err(io::Error::other("native delegate points to itself"));
    }
    if cfg!(target_os = "linux") && env::var_os("KIRI_NATIVE_CACHE_DIR").is_some() {
        let _error = Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-c",
                include_str!("../../tools/native-cache/helper.py"),
            ])
            .args(&args)
            .exec();
    }
    Err(Command::new(tool).args(raw).exec())
}
#[cfg(not(unix))]
fn main() {
    eprintln!("native delegate requires Unix");
    std::process::exit(2)
}
