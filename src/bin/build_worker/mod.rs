//! Linux Cargo wrapper. Selection happens before launching any compiler.
#![allow(clippy::too_many_arguments)]
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;
mod depfile_link;

mod editable;

mod binary_front;
mod completion;
mod crate_requests;
mod descriptor;
mod live_frontend;
mod multiguard;
mod ordinary_product;
mod product;
mod project;
mod reported_product;
mod route;
mod rust_inputs;
mod verified_store;
use std::{env, io, os::unix::process::CommandExt, process::Command};

mod app_phase;
mod clock;
mod group_search;
mod incremental_local;
mod object_inputs;
mod owner;
mod runner;
mod runtime_identity;
mod script_runs;
mod tool_cache;
mod tool_selection;
pub fn entry() -> io::Result<i32> {
    let _app = app_phase::begin();
    let _unit = clock::Unit::begin();
    if env::args_os().nth(1).is_some_and(|a| a == script_runs::RUN) {
        return script_runs::run(env::args_os().skip(2).collect());
    }
    if let Some(on) = runner::mode() {
        let mut a = env::args_os().skip(1);
        if let Some(tool) = a
            .next()
            .filter(|t| !t.as_encoded_bytes().starts_with(b"--"))
        {
            if on {
                drop_own_wrapper();
                return runner::run(tool, a.collect());
            }
            return Err(Command::new(tool).args(a).exec());
        }
    }
    if experiment_store() {
        if let Some(rc) = editable::delegate_entry().map_err(io::Error::other)? {
            return Ok(rc);
        }
    }
    let mut a = env::args_os().skip(1);
    let first = a
        .next()
        .ok_or_else(|| io::Error::other("expected command"))?;
    let mut rest = a.collect::<Vec<_>>();
    if first == "--project-run" {
        return project::run(rest);
    }
    if first == "--run" {
        if rest.is_empty() {
            return Err(io::Error::other("missing cargo"));
        }
        let cargo = rest.remove(0);
        let mut c = Command::new(cargo);
        c.args(rest);
        if experiment_store()
            && env::var_os("RUSTC_WRAPPER").is_none()
            && env::var_os("RUSTC_WORKSPACE_WRAPPER").is_none()
        {
            c.env("RUSTC_WRAPPER", env::current_exe()?);
            return owner::run(c).map_err(io::Error::other);
        }
        return Err(c.exec());
    }
    drop_own_wrapper();
    // Runner-local incremental state is independent of every store. Cargo's
    // configured wrapper dispatches here; never turn a local decision into AC.
    if incremental_local::requested(&rest) {
        if incremental_local::enabled(&first) {
            editable::occurrence(&first, &rest);
            match incremental_local::prepare(&first, &rest) {
                Ok((mut cmd, _lock, key)) => {
                    editable::installed_event(
                        serde_json::json!({"phase":"incremental_local_exec","state_key":key.hash,"published":false}),
                    );
                    app_phase::finish();
                    return Err(cmd.exec());
                }
                Err(_) => editable::installed_event(
                    serde_json::json!({"phase":"incremental_local_fallback","reason":"state_unavailable","published":false}),
                ),
            }
        }
        app_phase::finish();
        return Err(Command::new(first).args(rest).exec());
    }
    if !experiment_store() {
        return Err(Command::new(first).args(rest).exec());
    }
    editable::occurrence(&first, &rest);
    let mut outcome = completion::Completion::Ready;
    let attempt = editable::installed(&first, &rest, &mut outcome);
    outcome.finish(attempt, || {
        app_phase::finish();
        Command::new(first).args(rest).exec()
    })
}

fn drop_own_wrapper() {
    if env::var_os("RUSTC_WRAPPER")
        .is_some_and(|p| std::path::Path::new(&p) == env::current_exe().unwrap_or_default())
    {
        env::remove_var("RUSTC_WRAPPER");
    }
}

// Only the separately built experimental binary accepts this opt-in. The
// default build executes Cargo/rustc and cannot publish reported-input keys.
fn experiment_store() -> bool {
    if !cfg!(feature = "isolated-depfile-experiment") {
        return false;
    }
    let Some(url) = env::var("KIRI_STORE_URL").ok() else {
        return false;
    };
    let Some(dir) = url.strip_prefix("file://").map(std::path::Path::new) else {
        return false;
    };
    use std::os::unix::fs::MetadataExt;
    dir.is_absolute()
        && dir.canonicalize().is_ok_and(|p| p == dir)
        && dir.symlink_metadata().is_ok_and(|m| {
            m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
        })
        && env::var_os("KIRI_ISOLATED_DEPFILE_STORE").is_some_and(|p| p == dir.as_os_str())
}
