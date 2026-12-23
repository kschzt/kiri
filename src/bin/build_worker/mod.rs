//! Cargo compiler wrapper. Selection happens before launching any compiler.
#![allow(clippy::too_many_arguments)]
mod clock;
mod completion;
#[path = "../../trusted_unit_dep_info.rs"]
mod dep;
mod editable;
mod incremental_local;
mod processor;
mod runner;
mod rust_inputs;
mod script_runs;
mod tool_cache;
mod verified_store;
use std::{env, io, os::unix::process::CommandExt, process::Command};

/// Run `tool args...`, as Cargo asks a wrapper to.
pub fn entry() -> io::Result<i32> {
    let _unit = clock::Unit::begin();
    if let Some(program) = script_runs::launched() {
        return script_runs::run(&program, env::args_os().skip(1).collect());
    }
    let mut a = env::args_os().skip(1);
    let tool = a
        .next()
        .ok_or_else(|| io::Error::other("expected command"))?;
    if runner::on() {
        drop_own_wrapper();
        return runner::run(tool, a.collect());
    }
    Err(Command::new(tool).args(a).exec())
}

fn drop_own_wrapper() {
    if env::var_os("RUSTC_WRAPPER")
        .is_some_and(|p| std::path::Path::new(&p) == env::current_exe().unwrap_or_default())
    {
        env::remove_var("RUSTC_WRAPPER");
    }
}
