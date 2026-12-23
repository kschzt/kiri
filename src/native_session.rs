//! Stock Cargo execution; only a host caller can supply a typed trusted-local issuer.
use crate::artifacts::TargetView;
use crate::session_action::{Decision, Lookup, Policy, SessionActions};
use crate::session_adapter::{self, SessionAdapter};
use crate::session_issuer::HostIssuer;
mod projection_group;
use anyhow::{Context, Result};
use std::{convert::Infallible, env, fs, io, path::Path, process::Command};

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true), // including a dangling or invalid managed installation
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Do not replace a configured wrapper chain. Cargo can also load config through
/// --config and ancestor files. Until a configuration can be interpreted without
/// changing it, delegate the *whole* ordinary native command unchanged.
fn can_attach(args: &[String], issuer: Option<&HostIssuer>) -> Result<bool> {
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
        if present(&dir.join("config.toml"))?
            && !issuer
                .map(|i| i.permits_vendor(&dir.join("config.toml")))
                .transpose()?
                .unwrap_or(false)
            || present(&dir.join("config"))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub async fn run(args: &[String], issuer: Option<HostIssuer>) -> Result<bool> {
    let sink = issuer.as_ref().and_then(HostIssuer::events);
    let supplied = issuer.is_some();
    let lease = issuer.as_ref().and_then(HostIssuer::projection);
    let mut cargo = Command::new("cargo");
    if sink.is_some() {
        let cut = args.iter().position(|v| v == "--").unwrap_or(args.len());
        anyhow::ensure!(
            !args[..cut]
                .iter()
                .any(|a| a.starts_with("--message-format")),
            "conflicting event stream"
        );
        cargo
            .args(&args[..cut])
            .arg("--message-format=json-render-diagnostics")
            .args(&args[cut..])
            .stdout(std::process::Stdio::piped());
    } else {
        cargo.args(args);
    }
    // No trusted issuer or worker endpoint has been provisioned in this path.
    // An unsupported offer delegates; a lookup/validation error never delegates.
    let adapter = if can_attach(args, issuer.as_ref())? {
        let actions = SessionActions::new(Policy::LocalOrRestore);
        let lookup = move |offer: &session_adapter::Offer| {
            if let Some(i) = &issuer {
                return i.decide(offer);
            }
            match actions.without_worker::<Infallible>(|| Ok(Lookup::Unsupported))? {
                Decision::Local => Ok(session_adapter::Decision::Local),
                Decision::Installed(never) => match never {},
            }
        };
        let adapter = if supplied {
            // Provisioned hosts separately pin this sibling and their driver.
            let exe = env::current_exe()?.with_file_name("kiri-session-rustc");
            SessionAdapter::start(&exe, lookup)?
        } else {
            SessionAdapter::for_current_cli(lookup)?
        };
        adapter.configure(&mut cargo)?;
        Some(adapter)
    } else {
        anyhow::ensure!(
            !supplied,
            "cannot attach explicitly granted session to this Cargo configuration"
        );
        eprintln!("KIRI: preserving existing Cargo tool configuration; no session interception");
        None
    };
    if let Some(view) = &lease {
        view.live()?;
        cargo.env("CARGO_TARGET_DIR", view.root());
    }
    let mut cmd = tokio::process::Command::from(cargo);
    if lease.is_some() {
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.process_group(0).kill_on_drop(true);
    let mut child = cmd.spawn().context(
        "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
    )?;
    let pid = child.id().context("missing Cargo process")? as libc::pid_t;
    // Created before any fallible post-spawn work; guards drop before Child.
    let mut group = Group(if lease.is_none() { pid } else { 0 });
    let mut projected = lease
        .clone()
        .map(|view| projection_group::ProjectionGroup::new(pid, view));
    let events = if let Some(sink) = sink {
        use tokio::io::AsyncBufReadExt;
        let mut pipe =
            tokio::io::BufReader::new(child.stdout.take().context("Cargo events missing")?);
        Some(tokio::spawn(async move {
            let mut b = Vec::new();
            loop {
                let available = pipe.fill_buf().await?;
                if available.is_empty() {
                    anyhow::ensure!(b.is_empty(), "truncated Cargo event");
                    break;
                }
                let end = available.iter().position(|&x| x == 10).map(|x| x + 1);
                let n = end.unwrap_or(available.len());
                anyhow::ensure!(b.len() + n <= 2 << 20, "oversize Cargo event");
                b.extend_from_slice(&available[..n]);
                pipe.consume(n);
                if end.is_some() {
                    if let Ok(j) = serde_json::from_slice::<serde_json::Value>(&b) {
                        if matches!(
                            j["reason"].as_str(),
                            Some("compiler-artifact" | "build-script-executed")
                        ) {
                            sink(&j)?;
                        } else if j["reason"].is_null() {
                            std::io::Write::write_all(&mut std::io::stdout(), &b)?;
                        }
                    } else {
                        std::io::Write::write_all(&mut std::io::stdout(), &b)?;
                    }
                    b.clear();
                }
            }
            Ok::<(), anyhow::Error>(())
        }))
    } else {
        None
    };
    if let Some(a) = &adapter {
        a.bind_cargo(pid as u32)?;
    }
    if let Some(g) = &mut projected {
        g.quiesce().await?;
    }
    let status = child.wait().await?;
    if let Some(events) = events {
        events.await??;
    }
    group.0 = 0;
    if let Some(adapter) = adapter {
        if let Some(view) = &lease {
            view.live()?;
        }
        adapter.finish(status)?;
    }
    if let Some(view) = &lease {
        view.live()?;
    }
    if status.success() {
        Ok(true)
    } else {
        Err(anyhow::Error::msg(status))
    }
}

struct Group(libc::pid_t);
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
