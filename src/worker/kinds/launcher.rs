//! The launcher that takes a build script's place.
//!
//! Cargo starts the program itself, so nothing sees the run. After the worker has
//! compiled or restored a build script it therefore leaves a copy of itself, the
//! launcher, in the program's place and the program beside it. The launcher asks the
//! stores and runs the program when they have no answer. With the worker off, it just
//! runs the program. See docs/runner-rollout.md.
use crate::worker::{executor::Request, files::wait_for_writers, services::Services};
use anyhow::{Context, Result};
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

/// Where rustc writes the program, if this command compiles a build script. Cargo
/// names every other executable it compiles in CARGO_BIN_NAME.
pub fn program(request: &Request) -> Option<PathBuf> {
    let name = request.operand("--crate-name")?;
    if request.operand("--crate-type")? != "bin"
        || request.args.iter().any(|a| a == "--test")
        || request.var("CARGO_BIN_NAME").is_some()
        || request.var("CARGO_CRATE_NAME") != Some(name)
    {
        return None;
    }
    let mut file = name.to_owned();
    if let Some(s) = request.args.iter().find_map(|a| {
        let a = a.to_str()?;
        a.strip_prefix("-C")
            .unwrap_or(a)
            .strip_prefix("extra-filename=")
    }) {
        file.push(s);
    }
    Some(request.cwd.join(request.operand("--out-dir")?).join(file))
}
/// Place the launcher if this command compiled a build script. Never fails: without a
/// launcher, Cargo runs the program directly.
pub fn place(services: &Services, request: &Request) {
    let Some(program) = program(request) else {
        return;
    };
    if let Err(e) = launcher(request, &program) {
        let event = json!({"phase":"script_launcher_skipped","reason":format!("{e:#}")});
        services.events.note(request, event);
    }
}
/// A copy, because Cargo compares the file's time with those of the script's
/// dependencies, and a linker may write over it. A shell script would not do: dash
/// drops variables such as CFLAGS_x86_64-unknown-linux-gnu.
fn launcher(request: &Request, program: &Path) -> Result<()> {
    let mut real = request.operand("--crate-name").context("name")?.to_owned();
    real.push(".program");
    let real = program.with_file_name(real);
    let mode = fs::metadata(program)?.permissions();
    let t = tempfile::NamedTempFile::new_in(program.parent().context("program directory")?)?;
    let t = t.into_temp_path();
    fs::copy(env::current_exe()?, &t)?;
    fs::set_permissions(&t, mode)?;
    wait_for_writers(&t);
    fs::rename(program, &real)?;
    if let Err(e) = t.persist(program) {
        fs::rename(&real, program)?;
        return Err(e.into());
    }
    Ok(())
}
/// The program to run, if this process is a launcher. Cargo starts it as
/// `build-script-build`, a link to `build_script_build-HASH`.
pub fn launched() -> Option<PathBuf> {
    let me = env::current_exe().ok()?;
    let name = me.file_name()?.to_str()?;
    let short = name.rsplit_once('-').map_or(name, |n| n.0);
    [name, short]
        .map(|n| me.with_file_name(n.replace('-', "_") + ".program"))
        .into_iter()
        .find(|p| p.is_file())
}
