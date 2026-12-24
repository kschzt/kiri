//! GNU ld and those that take its options.
use super::{ask, choosing};
use crate::worker::{digest::Digests, executor::Request};
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};

/// The endings of files that a linker takes for libraries.
pub const ENDINGS: &[&str] = &["a", "so", "o"];
pub const PROGRAMS: &[&str] = &["ld", "collect2"];
/// The driver starts PREFIX and NAME for `-fuse-ld=NAME`.
pub const PREFIX: &str = "ld.";
/// GNU ld writes LD_RUN_PATH into the program.
pub const VARIABLES: &[&str] = &[
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "LIBRARY_PATH",
    "LD_RUN_PATH",
];
/// Whether a program that takes part sees this variable.
pub fn seen(_: &str, _: &Request, _: &Path) -> bool {
    true
}
pub const LIST: &str = "-Wl,--dependency-file=";
/// Whether the list names files that the linker looked for and did not find.
pub const LISTS_ABSENT: bool = false;

pub fn searched(_: &Digests, request: &Request, driver: &Path) -> Result<String> {
    Ok(ask(request, driver)?.0)
}
/// Files that a link reads and the linker does not list. It lists version scripts too.
pub fn unlisted(_: &Request, _: &[String]) -> Vec<PathBuf> {
    vec![]
}
/// A file that counts because `_` was linked.
pub fn beside(_: &Path) -> Option<PathBuf> {
    None
}
pub fn can_list(request: &Request, driver: &Path) -> Result<()> {
    let o = request
        .start(driver)
        .args(choosing(&request.args))
        .arg("-Wl,--help")
        .output()?;
    ensure!(
        String::from_utf8_lossy(&o.stdout).contains("--dependency-file"),
        "the linker cannot list its inputs"
    );
    Ok(())
}
/// The files in the list, and those that it says were looked for in vain.
pub fn read(list: &[u8]) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    Ok((prerequisites(std::str::from_utf8(list)?)?, vec![]))
}
/// The first rule of a linker dependency file.
fn prerequisites(text: &str) -> Result<Vec<PathBuf>> {
    let text = text.replace("\\\n", " ");
    let (_, files) = text
        .lines()
        .next()
        .and_then(|l| l.split_once(": "))
        .context("unknown linker dependency file")?;
    Ok(files
        .replace("\\ ", "\0")
        .split_whitespace()
        .map(|p| p.replace('\0', " ").into())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_linker_dialects() {
        let want: Vec<PathBuf> = vec!["/a b".into(), "/c".into()];
        for s in [
            "/o: \\\n  /a\\ b \\\n  /c\n\n/c:\n",
            "/o: /a\\ b \\\n  /c\n",
        ] {
            assert_eq!(prerequisites(s).unwrap(), want);
        }
        assert!(prerequisites("").is_err());
    }
}
