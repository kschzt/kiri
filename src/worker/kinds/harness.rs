//! A test harness of a package the user asked for: compiled with incremental state
//! kept on this machine, and never stored.
use crate::worker::{
    depinfo::{self, unreported},
    executor::{propagate, Request},
    rustc::codegen,
    services::Services,
    state, SWITCH,
};
use anyhow::{ensure, Result};
use serde_json::json;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const OPT0: &str = "KIRI_HARNESS_OPT0";
/// A test harness of a package named by this Cargo command: Cargo marks those
/// packages with CARGO_PRIMARY_PACKAGE and passes `--test`. Returns its depfile.
pub fn selected(request: &Request) -> Option<PathBuf> {
    request.var("CARGO_PRIMARY_PACKAGE")?;
    let a = &request.args;
    let options = codegen(a);
    let supported = a.iter().any(|v| v == "--test")
        && !a.iter().any(|v| v.as_bytes().starts_with(b"@"))
        && a.iter().any(|v| v == "--emit=dep-info,link")
        // rustc refuses LTO together with incremental compilation.
        && !options
            .iter()
            .any(|(_, _, o)| *o == "lto" || (o.starts_with("lto=") && *o != "lto=off"));
    if !supported {
        return None;
    }
    let suffix = options
        .iter()
        .find_map(|(_, _, o)| o.strip_prefix("extra-filename="))?;
    let mut file = request.operand("--crate-name")?.to_owned();
    file.push(suffix);
    file.push(".d");
    let out = request.cwd.join(request.operand("--out-dir")?);
    Some(out.join(file))
}
fn opt0(a: &mut [OsString]) {
    for v in a.iter_mut() {
        if v == "-O" {
            *v = "-Copt-level=0".into();
        }
    }
    let levels: Vec<_> = codegen(a)
        .into_iter()
        .filter(|(_, _, o)| o.starts_with("opt-level="))
        .map(|(i, prefix, _)| (i, format!("{prefix}opt-level=0")))
        .collect();
    for (i, v) in levels {
        a[i] = v.into();
    }
}
/// Make Cargo compare our settings with those of the previous build. Without this
/// a retained target would treat a harness built under the other setting as fresh.
fn record_settings(request: &Request, depfile: &Path) -> io::Result<()> {
    let mut lines = b"\n".to_vec();
    for k in [SWITCH, OPT0] {
        lines.extend(b"# env-dep:");
        lines.extend(k.as_bytes());
        if let Some(v) = request.var(k) {
            lines.push(b'=');
            for b in v.as_bytes() {
                match b {
                    b'\\' => lines.extend(b"\\\\"),
                    b'\n' => lines.extend(b"\\n"),
                    b'\r' => lines.extend(b"\\r"),
                    b => lines.push(*b),
                }
            }
        }
        lines.push(b'\n');
    }
    fs::OpenOptions::new()
        .append(true)
        .open(depfile)?
        .write_all(&lines)
}
pub fn compile(services: &Services, request: &Request, depfile: &Path) -> io::Result<i32> {
    let mut stock = request.clone();
    let fast = request.var(OPT0).is_some_and(|v| v == "1");
    if fast {
        opt0(&mut stock.args);
    }
    let note = |event| services.events.note(request, event);
    let root = request
        .var("KIRI_INCREMENTAL_ROOT")
        .filter(|v| !v.is_empty());
    let prepared = root.and_then(|root| {
        let mut kept = stock.clone();
        if !state::requested(&kept.args) {
            // prepare() replaces this value.
            kept.args.push("-Cincremental=state".into());
        }
        let _ = fs::create_dir_all(root);
        state::prepare(&kept)
            .map_err(|e| {
                let reason = format!("incremental state unavailable: {e}");
                services.events.say(request, &reason);
                note(json!({"phase":"incremental_local_fallback","reason":"state_unavailable","published":false}))
            })
            .ok()
    });
    let event = |state: Option<&str>| {
        note(json!({"phase":"selected_harness","opt0":fast,"state_key":state,"published":false}))
    };
    let status = match prepared {
        None => {
            event(None);
            stock.command().status()?
        }
        Some((mut cmd, _lock, key)) => {
            let dir = PathBuf::from(root.unwrap()).join(&key.hash);
            // rustc cannot see that a file read by the assembler changed, and would
            // reuse the old object. The marker only saves the first of two compiles:
            // the check below runs either way.
            let marker = dir.join(".kiri.plain");
            let plain = marker.exists();
            event((!plain).then_some(&key.hash));
            let mut status = if plain { stock.command() } else { cmd }.status()?;
            if status.success() {
                match harness_sources(request, depfile) {
                    Ok(()) if plain => {
                        let _ = fs::remove_file(&marker);
                    }
                    Ok(()) => (),
                    Err(e) if !plain => {
                        note(json!({"phase":"harness_without_state","reason":format!("{e:#}")}));
                        let _ = state::clear(&dir).and_then(|()| File::create(&marker));
                        // The first compile has already shown the same diagnostics.
                        let o = stock.command().output()?;
                        if !o.status.success() {
                            io::stdout().write_all(&o.stdout)?;
                            io::stderr().write_all(&o.stderr)?;
                        }
                        status = o.status;
                    }
                    Err(_) => (),
                }
            }
            status
        }
    };
    if status.success() {
        if let Err(e) = record_settings(request, depfile) {
            eprintln!("kiri: cannot update {}: {e}", depfile.display());
            return Ok(1);
        }
    }
    propagate(status)
}
/// Fails if the harness's own sources name files that rustc does not report.
fn harness_sources(request: &Request, depfile: &Path) -> Result<()> {
    for p in depinfo::parse(&fs::read(depfile)?)?.files {
        let found = unreported(&fs::read(request.cwd.join(p))?)?;
        ensure!(!found, "an input may name files the depfile omits");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(Into::into).collect()
    }
    #[test]
    fn opt0_rewrites_every_spelling() {
        let mut a = words("-C opt-level=2 -Copt-level=3 --codegen=opt-level=s -O -C metadata=1");
        opt0(&mut a);
        assert_eq!(
            a,
            words("-C opt-level=0 -Copt-level=0 --codegen=opt-level=0 -Copt-level=0 -C metadata=1")
        );
    }
}
