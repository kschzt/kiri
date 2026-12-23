use anyhow::{ensure, Context, Result};
use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use tokio::process::Command;

#[cfg(target_os = "macos")]
pub(super) const HOST: &str = "aarch64-apple-darwin";
#[cfg(not(target_os = "macos"))]
pub(super) const HOST: &str = "aarch64-unknown-linux-gnu";

pub(super) fn unprivileged() -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "Kiri does not run builds as root. Use an ordinary account, or run Cargo directly."
    );
    Ok(())
}

pub(super) fn normal_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "expected canonical absolute path"
    );
    Ok(path.to_owned())
}

pub(super) fn private(dir: &Path) -> Result<()> {
    let meta = dir
        .symlink_metadata()
        .context("cannot open the private directory. Create it with `mkdir -m 700 DIR` and pass its absolute path")?;
    ensure!(
        normal_path(dir).is_ok()
            && meta.is_dir()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o777 == 0o700,
        "the private directory must belong to you, have mode 0700 and be given as an absolute path without symlinks. Try `chmod 700 DIR` and pass \"$(cd DIR && pwd -P)\"."
    );
    #[cfg(target_os = "macos")]
    {
        // Darwin's extended allow ACLs can grant access despite 0700. BSD ls -e
        // prints one additional line per entry. Reject any ACL (also deny-only)
        // rather than trying to interpret inheritance or group membership.
        let listing = std::process::Command::new("/bin/ls")
            .env_clear()
            .args(["-ldne"])
            .arg(dir)
            .output()?;
        ensure!(
            listing.status.success()
                && listing.stderr.is_empty()
                && listing.stdout.starts_with(b"drwx------")
                && listing.stdout.ends_with(b"\n")
                && listing.stdout.iter().filter(|&&b| b == b'\n').count() == 1,
            "the private directory has extended ACLs. Remove them with `chmod -N DIR`, or choose another directory."
        );
    }
    Ok(())
}

pub(super) fn create_private(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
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
            ensure!(workspace_id(p)? != id, "the private directory must be outside checkout: choose one that neither contains the project nor is inside it");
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
