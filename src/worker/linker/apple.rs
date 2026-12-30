//! Apple's linkers, new and classic, and LLD in their place.
use super::{ask, choosing, link_args, listing};
use crate::worker::{
    digest::{settled, stamp, Digests},
    executor::Request,
    rustc::codegen,
    toolchain::{developer, executable},
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub const ENDINGS: &[&str] = &["a", "so", "o", "dylib", "tbd"];
/// What is in /usr/bin only starts the tools of Xcode, where the driver looks too. rustc
/// runs the last two on what was linked.
pub const PROGRAMS: &[&str] = &["ld", "collect2", "clang", "ld-classic", "strip", "dsymutil"];
pub const PREFIX: &str = "ld64.";
pub const VARIABLES: &[&str] = &[
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "LIBRARY_PATH",
    "DEVELOPER_DIR",
    "SDKROOT",
    "TOOLCHAINS",
    "DYLD_LIBRARY_PATH",
    FALLBACK,
];
/// Where a program finds a library that is not in its place. rustup's Cargo adds the folder
/// of the toolchain, and the toolchain's own Cargo does not.
const FALLBACK: &str = "DYLD_FALLBACK_LIBRARY_PATH";
/// Whether a program that takes part can depend on this variable. macOS removes `FALLBACK`
/// when it starts a program in /usr/bin, so what that one starts does not get it either.
/// rustc itself starts the driver, `dsymutil`, and the toolchain's own program that strips.
/// If that one lacks a library, rustc only warns, and the program stays as it was.
pub fn seen(name: &str, request: &Request, driver: &Path) -> bool {
    let removed = |p: &Path| p.parent() == Some(Path::new("/usr/bin"));
    let strips = codegen(&request.args).into_iter().any(|(_, _, o)| {
        let what = o.strip_prefix("strip=");
        what.is_some_and(|w| w != "none")
    });
    let dsymutil = executable(request, OsStr::new("dsymutil"));
    name != FALLBACK || strips || !removed(driver) || !dsymutil.is_ok_and(|p| removed(&p))
}
pub const LIST: &str = "-Wl,-dependency_info,";
pub const LISTS_ABSENT: bool = true;

/// What is in /usr/bin starts the same tool of the chosen Xcode, slowly. Its answer is good
/// until one of the two changes.
pub fn searched(digests: &Digests, request: &Request, driver: &Path) -> Result<String> {
    if driver.starts_with("/usr/bin") && request.var("TOOLCHAINS").is_none() {
        let dir = developer(request);
        let inside = ["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"];
        let clang = inside.map(|d| fs::metadata(dir.join(d).join("clang")).ok());
        if let Some(clang) = clang.iter().flatten().next() {
            let front = stamp(&fs::metadata(driver)?);
            let args = link_args(&request.args);
            let stamps = (driver, front, dir, stamp(clang));
            let name = ("driver/1", stamps, args, request.surroundings());
            return digests.once(&name, settled(clang), || {
                let (text, good) = ask(request, driver)?;
                ensure!(good, "the driver does not say where it looks");
                Ok(text)
            });
        }
    }
    Ok(ask(request, driver)?.0)
}
/// The driver reads the version of the system libraries from the first. The linkers do not
/// list every file that an argument names, such as one with the exported symbols.
pub fn unlisted(request: &Request, words: &[String]) -> Vec<PathBuf> {
    let settings = request.var("SDKROOT").map(|d| about(Path::new(d)));
    let named = words.iter().map(|w| request.cwd.join(w));
    settings
        .into_iter()
        .chain(named.filter(|p| p.is_file()))
        .collect()
}
fn about(sdk: &Path) -> PathBuf {
    sdk.join("SDKSettings.json")
}
/// The driver writes the version of the system libraries into the program.
pub fn beside(linked: &Path) -> Option<PathBuf> {
    let mut all = linked.ancestors();
    let sdk = all.find(|d| d.extension() == Some(OsStr::new("sdk")))?;
    Some(about(sdk)).filter(|p| p.is_file())
}
/// These linkers do not say what they can do, and an unknown option is an error.
pub fn can_list(request: &Request, driver: &Path) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (source, list) = (dir.path().join("empty.c"), dir.path().join("list"));
    fs::write(&source, "int empty;")?;
    request
        .start(driver)
        .args(choosing(&request.args))
        .arg("-dynamiclib")
        .arg(listing(&list))
        .arg(source)
        .arg("-o")
        .arg(dir.path().join("empty"))
        .output()?;
    let list = fs::read(list).context("the linker cannot list its inputs")?;
    ensure!(!read(&list)?.0.is_empty(), "the linker lists no inputs");
    Ok(())
}
/// Zero terminated records that begin with their kind.
pub fn read(list: &[u8]) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut read, mut absent) = (vec![], vec![]);
    let list = list.strip_suffix(b"\0");
    for record in list.context("unknown linker list")?.split(|b| *b == 0) {
        // The first is the version: kind 0, which looks like an empty record before it.
        let Some((kind, path)) = record.split_first() else {
            continue;
        };
        let path = || PathBuf::from(OsStr::from_bytes(path));
        match kind {
            0x10 => read.push(path()),
            0x11 => absent.push(path()),
            0x40 => (),
            _ if read.is_empty() && absent.is_empty() => (),
            _ => bail!("unknown linker list"),
        }
    }
    Ok((read, absent))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn what_an_apple_linker_read_and_missed() {
        let list = b"\0@(#)PROGRAM:ld PROJECT:ld-1\n\0\x10/a b\0\x11d/libx.a\0\x40/out\0";
        let (found, absent) = read(list).unwrap();
        assert_eq!(
            (found, absent),
            (vec!["/a b".into()], vec!["d/libx.a".into()])
        );
        assert!(read(b"").is_err() && read(&list[..list.len() - 1]).is_err());
        assert!(read(b"\0ld\0\x10/a\0\x12/b\0").is_err());
    }
    #[test]
    fn only_programs_of_others_see_where_to_find_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("dsymutil");
        fs::copy("/usr/bin/true", own).unwrap();
        let seen = |args: &str, path: &str, driver: &str| {
            let request = Request {
                program: "rustc".into(),
                args: args.split_whitespace().map(Into::into).collect(),
                cwd: "/".into(),
                env: [("PATH".into(), path.into())].into(),
                script: false,
                doctest: None,
                id: String::new(),
                watch: None,
                announced: false,
                cargo: None,
            };
            seen(FALLBACK, &request, Path::new(driver))
        };
        let (cc, path) = ("/usr/bin/cc", "/usr/bin:/bin");
        assert!(!seen("-C debuginfo=2 -Cstrip=none", path, cc));
        assert!(seen("-C strip=debuginfo", path, cc));
        assert!(seen("-Cstrip=symbols", path, cc));
        assert!(seen("", path, "/usr/local/bin/cc"));
        let first = format!("{}:{path}", dir.path().display());
        assert!(seen("", &first, cc));
    }
}
