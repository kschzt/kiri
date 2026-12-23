//! Unmanaged, trusted Unix workspace. No cache authority is inferred from a project file.
#[cfg(not(target_os = "linux"))]
use crate::session_action::{Decision, Lookup, Policy, SessionActions};
#[cfg(not(target_os = "linux"))]
use crate::session_adapter::{self, SessionAdapter};
#[cfg(not(target_os = "linux"))]
use anyhow::Context;
use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use std::{convert::Infallible, process::Command};
use std::{env, fs, io, path::Path};

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true), // including a dangling or invalid managed installation
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Managed deployments use a managed-runner binary. Discovery also protects an
/// ordinary installation on a provisioned host, *before* attempting Policy::load.
/// A failed load, broken symlink, or absent policy in a managed install never
/// changes roles. There is intentionally no invocation-supplied mode override.
pub(super) fn managed(root: &Path) -> Result<bool> {
    Ok(
        cfg!(any(feature = "managed-runner", feature = "offline-proof"))
            || env::var_os("KIRI_PROOF_ROLE").is_some()
            || present(root)?,
    )
}

#[cfg(target_os = "linux")]
pub(super) async fn run(args: &[String]) -> Result<bool> {
    crate::checkout::allow_checkout()?;
    cargo_kiri::native_session::run(args, None).await
}

/// Do not replace a configured wrapper chain. Cargo can also load config through
/// --config and ancestor files. Until a configuration can be interpreted without
/// changing it, delegate the *whole* ordinary native command unchanged.
#[cfg(not(target_os = "linux"))]
fn can_attach(args: &[String]) -> Result<bool> {
    for key in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ] {
        if env::var_os(key).is_some_and(|v| !v.is_empty()) {
            return Ok(false);
        }
    }
    if args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|a| a.starts_with("--config") || a.starts_with("-Z") || a.starts_with("-C"))
    {
        return Ok(false);
    }
    let root = env::current_dir()?;
    let home = env::var_os("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cargo")))
        .context("cannot locate Cargo configuration")?;
    for dir in root.ancestors().map(|p| p.join(".cargo")).chain([home]) {
        if present(&dir.join("config.toml"))? || present(&dir.join("config"))? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn run(args: &[String]) -> Result<bool> {
    crate::checkout::allow_checkout()?;
    let mut cargo = Command::new("cargo");
    cargo.args(args);
    // No trusted issuer or worker endpoint has been provisioned in this path.
    // An unsupported offer delegates; a lookup/validation error never delegates.
    let adapter = if can_attach(args)? {
        let actions = SessionActions::new(Policy::LocalOrRestore);
        let adapter = SessionAdapter::for_current_cli(move |_offer| {
            match actions.without_worker::<Infallible>(|| Ok(Lookup::Unsupported))? {
                Decision::Local => Ok(session_adapter::Decision::Local),
                Decision::Installed(never) => match never {},
            }
        })?;
        adapter.configure(&mut cargo)?;
        Some(adapter)
    } else {
        eprintln!("KIRI: preserving existing Cargo tool configuration; no session interception");
        None
    };
    let mut cmd = tokio::process::Command::from(cargo);
    cmd.process_group(0).kill_on_drop(true);
    let mut child = cmd.spawn().context(
        "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
    )?;
    // Dropping Cargo alone leaves its wrapper, compiler or test running. Keep
    // its unreaped PID reserved while the guard owns the process group.
    let mut group = Group(child.id().context("missing Cargo process")? as libc::pid_t);
    let status = child.wait().await?;
    group.0 = 0;
    if let Some(adapter) = adapter {
        adapter.shutdown()?;
    }
    if status.success() {
        Ok(true)
    } else {
        Err(anyhow::Error::msg(status))
    }
}

#[cfg(not(target_os = "linux"))]
struct Group(libc::pid_t);
#[cfg(not(target_os = "linux"))]
impl Drop for Group {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: this is our spawned child's fresh process group, not ours.
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_or_dangling_install_is_never_native() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("installation");
        std::os::unix::fs::symlink("missing", &root)?;
        assert!(managed(&root)?);
        fs::remove_file(&root)?;
        fs::create_dir(&root)?;
        assert!(managed(&root)?);
        if cfg!(feature = "managed-runner") {
            assert!(managed(&temp.path().join("absent"))?);
        }
        Ok(())
    }
}
