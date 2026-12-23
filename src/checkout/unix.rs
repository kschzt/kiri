use anyhow::{ensure, Context, Result};
use std::{
    env,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tokio::process::Command;

#[cfg(target_os = "macos")]
pub(super) const HOST: &str = "aarch64-apple-darwin";
#[cfg(not(target_os = "macos"))]
pub(super) const HOST: &str = "aarch64-unknown-linux-gnu";

pub(super) fn normal_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "expected canonical absolute path"
    );
    Ok(path.to_owned())
}

pub(super) fn executable(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

pub(super) fn directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

pub(super) fn regular(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.nlink() == 1)
}

pub(super) fn workspace_id(path: &Path) -> Result<(u64, u64)> {
    let m = path.metadata()?;
    Ok((m.dev(), m.ino()))
}

pub(super) fn separate(root: &Path, cache: &Path) -> Result<()> {
    // Compare identities, not case-sensitive path strings (default Apple volumes).
    for (parent, child) in [(root, cache), (cache, root)] {
        let id = workspace_id(parent)?;
        for p in child.ancestors() {
            ensure!(workspace_id(p)? != id, "the directory must be outside checkout: choose one that neither contains the project nor is inside it");
        }
    }
    Ok(())
}

pub(super) fn cargo_home() -> Result<PathBuf> {
    let home = env::var_os("HOME").context("local mode requires HOME")?;
    Ok(env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".cargo")))
}

pub(super) fn host_tool(name: &str) -> Result<Command> {
    Ok(super::base_tool(name))
}
