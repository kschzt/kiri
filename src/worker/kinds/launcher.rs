//! The launcher that takes a build script's place.
//!
//! Cargo starts the program itself, so nothing sees the run. After the worker has
//! compiled or restored a build script it therefore leaves a copy of itself, the
//! launcher, in the program's place and the program beside it. The launcher asks the
//! stores and runs the program when they have no answer. With the worker off, it just
//! runs the program. See docs/runner-rollout.md.
use crate::worker::{executor::Request, files::wait_for_writers, services::Services};
use crate::{process::own_program, Blob};
use anyhow::{Context, Result};
use serde_json::json;
use std::{
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    time::SystemTime,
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
    if let Err(e) = launcher(services, request, &program) {
        let event = json!({"phase":"script_launcher_skipped","reason":format!("{e:#}")});
        services.events.note(request, event);
    }
}
/// A copy, because Cargo compares the file's time with those of the script's
/// dependencies, and a linker may write over it. A shell script would not do: dash
/// drops variables such as CFLAGS_x86_64-unknown-linux-gnu.
fn launcher(services: &Services, request: &Request, program: &Path) -> Result<()> {
    let real = real(request, program).context("name")?;
    let mode = fs::metadata(program)?.permissions();
    let t = tempfile::NamedTempFile::new_in(program.parent().context("program directory")?)?;
    let t = t.into_temp_path();
    copy(services, program, &t)?;
    fs::set_permissions(&t, mode)?;
    wait_for_writers(&t);
    fs::rename(program, &real)?;
    if let Err(e) = t.persist(program) {
        fs::rename(&real, program)?;
        return Err(e.into());
    }
    Ok(())
}
/// Where the launcher at `program` finds the build script of this command.
pub fn real(request: &Request, program: &Path) -> Option<PathBuf> {
    let mut real = request.operand("--crate-name")?.to_owned();
    real.push(".program");
    Some(program.with_file_name(real))
}
/// Make the file `to`, which gets the name `program`, a launcher.
pub fn copy(services: &Services, program: &Path, to: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        return checked(services, program, to);
    }
    another(to)
}
/// The same, with a file that no other folder shares.
pub fn another(to: &Path) -> Result<()> {
    // Its own file may be gone: a session can start from a launcher that is compiled anew.
    fs::copy(own_program()?, to)?;
    Ok(())
}
/// The first start of every new file takes macOS a tenth of a second or two, more than most
/// scripts run. So keep the launcher of each program, and put the same file there again.
fn checked(services: &Services, program: &Path, to: &Path) -> Result<()> {
    let own = own_program()?;
    let name = Blob::of(&("launcher", program))?.hash;
    let kept = services.digests.folder().map(|d| d.join(name));
    let same = |kept: &PathBuf| fs::read(kept).is_ok_and(|b| Some(b) == fs::read(&own).ok());
    if let Some(kept) = kept.as_ref().filter(|p| same(p)) {
        let _ = fs::remove_file(to);
        if fs::hard_link(kept, to).is_ok() {
            File::open(to)?.set_modified(SystemTime::now())?;
            return Ok(());
        }
    }
    fs::copy(own, to)?;
    if let Some(kept) = kept {
        let _ = fs::remove_file(&kept);
        // On another volume there is none to keep.
        let _ = fs::hard_link(to, kept);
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
