//! The rustc behind rustup's proxy. Cargo starts that one itself if it recognises the proxy.
//! It goes by the lengths of two files, so it does not know Homebrew's scripts, nor does it
//! look for a toolchain that is named by its path.
use super::{
    executor::Request,
    toolchain::{executable, own},
};
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Where programs find libraries. rustup adds the toolchain's.
const LIBRARIES: &str = match cfg!(target_os = "macos") {
    true => "DYLD_FALLBACK_LIBRARY_PATH",
    false => "LD_LIBRARY_PATH",
};

/// The program that the proxy would start for `request`, if that would run in the same way.
pub fn behind(request: &Request) -> Option<PathBuf> {
    if request.script {
        return None;
    }
    started(request, request.tool(), "rustc")
}
/// The program of the toolchain that is started if `tool` is the proxy for `name`.
pub fn started(request: &Request, tool: &OsStr, name: &str) -> Option<PathBuf> {
    let dir = Path::new(request.var("RUSTUP_HOME")?).join("toolchains");
    // A path stays what it is.
    let dir = dir.join(request.var("RUSTUP_TOOLCHAIN")?);
    // Only if rustup started Cargo too. Otherwise the proxy adds this, and without it a tool
    // of the toolchain may not start, such as the one that strips programs.
    if !request.split(LIBRARIES).contains(&dir.join("lib")) {
        return None;
    }
    if !leads(request, tool, name) {
        return None;
    }
    let program = dir.join("bin").join(name);
    (own(&program)? == dir.canonicalize().ok()?).then_some(program)
}
/// Whether `tool` is the proxy for `name`.
fn leads(request: &Request, tool: &OsStr, name: &str) -> bool {
    let Ok(file) = executable(request, tool) else {
        return false;
    };
    let script = || homebrew(&fs::read_to_string(&file).ok()?);
    proxy(&file, name) || script().is_some_and(|p| proxy(&p, name))
}
/// Whether Cargo gets this variable from rustup, if it is started as in `request`. The value
/// follows from the user's variables and the configuration.
pub fn sets(request: &Request) -> impl Fn(&str) -> bool {
    let cargo = leads(request, "cargo".as_ref(), "cargo");
    let names = ["CARGO_HOME", "PATH", "RUST_RECURSION_COUNT", LIBRARIES];
    move |k| cargo && (names.contains(&k) || k.starts_with("RUSTUP_"))
}
/// rustup is one program with many names, and goes by the one it is started with.
fn proxy(file: &Path, name: &str) -> bool {
    let which = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    file.file_name().is_some_and(|n| n == name)
        && own(file).is_some()
        && which(file) == which(&file.with_file_name("rustup"))
}
/// What Homebrew's script for a program of rustup starts. The variable only says which
/// toolchain is used if nothing else does.
fn homebrew(script: &str) -> Option<PathBuf> {
    let line = script.strip_prefix("#!/bin/bash\n")?.strip_suffix('\n')?;
    let line = line.strip_prefix("RUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS=\"")?;
    let (settings, line) = line.split_once("\" exec \"")?;
    let (program, rest) = line.split_once('"')?;
    let plain = |s: &str| s.starts_with('/') && !s.contains(['"', '$', '`', '\\', '\n']);
    let whole = plain(settings) && plain(program) && rest.trim_start_matches(' ') == "\"$@\"";
    (whole && rest.starts_with(' ')).then(|| program.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, ffi::OsString, os::unix::fs::PermissionsExt};

    #[test]
    fn only_homebrews_script_and_nothing_else_in_it() {
        let set = "RUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS=\"/e/s.toml\"";
        let good = format!("#!/bin/bash\n{set} exec \"/r/bin/rustc\"  \"$@\"\n");
        assert_eq!(homebrew(&good), Some("/r/bin/rustc".into()));
        for (a, b) in [
            ("\"$@\"", "\"$@\" -Copt-level=3"),
            ("\"$@\"", "--cfg x \"$@\""),
            ("\"$@\"", "$@"),
            ("  \"$@\"", "\"$@\""),
            ("\"$@\"\n", "\"$@\"\n\n"),
            ("\n", "\nexport RUSTC_LOG=1\n"),
            ("RUSTUP_OVERRIDE", "RUSTC_LOG=1 RUSTUP_OVERRIDE"),
            ("RUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS", "RUSTC_LOG"),
            ("exec", "SDKROOT=/x exec"),
            ("exec ", ""),
            ("/r/bin", "$HOME/bin"),
            ("\"/r/bin", "\"bin"),
            ("/e/s.toml", "$(x)"),
            ("/bin/bash", "/bin/bash -l"),
            ("/bin/bash", "/usr/bin/env bash"),
        ] {
            let other = good.replacen(a, b, 1);
            assert_ne!(other, good);
            assert_eq!(homebrew(&other), None, "{other}");
        }
    }
    #[test]
    fn rustc_behind_a_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (bin, chain) = (dir.join("bin"), dir.join("toolchains/one"));
        let rustc = chain.join("bin/rustc");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        let program = env::current_exe().unwrap();
        fs::copy(&program, &rustc).unwrap();
        fs::copy(&program, bin.join("rustup")).unwrap();
        fs::hard_link(bin.join("rustup"), bin.join("rustc")).unwrap();
        let libraries = format!("/deps:{}", chain.join("lib").display());
        let given = |name: &str, libraries: &str, path: &Path| {
            let vars: [(&str, OsString); 4] = [
                ("RUSTUP_HOME", dir.clone().into()),
                ("RUSTUP_TOOLCHAIN", name.into()),
                (LIBRARIES, libraries.into()),
                ("PATH", path.into()),
            ];
            Request {
                program: "rustc".into(),
                args: vec!["-vV".into()],
                cwd: "/".into(),
                env: vars.map(|(k, v)| (k.into(), v)).into(),
                ..Request::default()
            }
        };
        let found = Some(rustc.clone());
        assert_eq!(behind(&given("one", &libraries, &bin)), found);
        let path = chain.to_str().unwrap();
        assert_eq!(behind(&given(path, &libraries, &bin)), found);
        // Clippy's driver gets the name of rustc.
        let mut wrapped = given("one", &libraries, &bin);
        wrapped.program = "/x/clippy-driver".into();
        wrapped.args = vec!["rustc".into(), "-vV".into()];
        assert_eq!(behind(&wrapped), found);
        // Cargo did not come from rustup, or from another toolchain.
        assert_eq!(behind(&given("one", "/deps:/usr/lib", &bin)), None);
        assert_eq!(behind(&given("two", &libraries, &bin)), None);

        let brew = dir.join("brew");
        fs::create_dir(&brew).unwrap();
        let script = |more: &str| {
            let set = "RUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS=\"/e\"";
            let proxy = bin.join("rustc");
            let text = format!(
                "#!/bin/bash\n{set} exec \"{}\" {more} \"$@\"\n",
                proxy.display()
            );
            fs::write(brew.join("rustc"), text).unwrap();
            fs::set_permissions(brew.join("rustc"), PermissionsExt::from_mode(0o755)).unwrap();
            behind(&given("one", &libraries, &brew))
        };
        assert_eq!(script(""), found);
        assert_eq!(script("--cfg x"), None);
        // Not the same program as the rustup beside it.
        fs::remove_file(bin.join("rustup")).unwrap();
        fs::copy(&program, bin.join("rustup")).unwrap();
        assert_eq!(script(""), None);
        assert_eq!(behind(&given("one", &libraries, &bin)), None);
    }
}
