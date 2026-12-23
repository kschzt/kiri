//! Ordinary host library AC. The hint is only an authenticated depfile locator;
//! reconstruct the current proof (including producer slots) before product lookup.
use super::{
    route::Route,
    runtime_identity::mutable_current,
    rust_inputs::Invocation,
    tool_selection::{Manifest, Profile},
};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::Command,
};
fn note(v: serde_json::Value) {
    super::editable::installed_event(v)
}
fn absent(p: &Path) -> bool {
    p.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
// Closed host / ordinary rlib shape. No response files, native search/libs,
// extra codegen outputs, explicit native objects, incremental or proc macros.
// Accept only lint level switches with one literal lint/group name. The
// unmodified arguments, including repeats and order, remain in the action key.
fn lint_arg<'a>(word: &'a str, next: Option<&'a str>) -> Result<Option<usize>> {
    let (opt, attached) = match word.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (word, None),
    };
    let operand = if matches!(
        opt,
        "--allow" | "--warn" | "--deny" | "--forbid" | "--force-warn"
    ) {
        attached
    } else if ["-A", "-W", "-D", "-F"].iter().any(|k| word.starts_with(k)) {
        match &word[2..] {
            "" => None,
            s => Some(s.strip_prefix('=').unwrap_or(s)),
        }
    } else {
        return Ok(None);
    };
    let name = operand.or(next).context("missing lint operand")?;
    ensure!(
        name.len() <= 256
            && name.split("::").all(|part| {
                let mut b = part.bytes();
                b.next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                    && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            }),
        "unsupported lint operand"
    );
    Ok(Some(usize::from(operand.is_none())))
}
fn shape(a: &[String], inv: &Invocation, n: &str) -> Result<()> {
    let mut i = 0;
    let mut src = 0;
    let mut once = std::collections::BTreeSet::new();
    while i < a.len() {
        let w = a[i].as_str();
        i += 1;
        if let Some(extra) = lint_arg(w, a.get(i).map(String::as_str))? {
            i += extra;
            continue;
        }
        match w {
            "--check-cfg" | "--cfg" | "--extern" | "-L" => {
                let v = a.get(i).context("missing operand")?;
                ensure!(!v.starts_with('-') && !v.starts_with('@'));
                i += 1;
            }
            "--crate-name" | "--out-dir" | "--crate-type" | "--cap-lints" => {
                ensure!(once.insert(w));
                let v = a.get(i).context("missing option")?;
                i += 1;
                match w {
                    "--crate-name" => ensure!(v == n),
                    "--crate-type" => ensure!(matches!(v.as_str(), "lib" | "rlib")),
                    "--out-dir" => ensure!(Some(Path::new(v)) == inv.outputs[0].parent()),
                    _ => ensure!(matches!(v.as_str(), "allow" | "warn" | "deny" | "forbid")),
                }
            }
            "-C" => {
                let v = a.get(i).context("codegen operand")?;
                i += 1;
                let (k, v) = v.split_once('=').context("unsupported codegen")?;
                ensure!(once.insert(k));
                match k {
                    "metadata" => {
                        ensure!(!v.is_empty() && v.bytes().all(|c| c.is_ascii_hexdigit()))
                    }
                    "extra-filename" => ensure!(
                        v.len() == 17
                            && v.starts_with('-')
                            && v[1..].bytes().all(|c| c.is_ascii_hexdigit())
                    ),
                    "opt-level" => ensure!(matches!(v, "0" | "1" | "2" | "3" | "s" | "z")),
                    "embed-bitcode" | "debug-assertions" | "overflow-checks" => {
                        ensure!(matches!(v, "off" | "on" | "no" | "yes"))
                    }
                    "strip" => ensure!(matches!(v, "none" | "debuginfo" | "symbols")),
                    "debuginfo" => ensure!(matches!(v, "0" | "1" | "2")),
                    _ => anyhow::bail!("unsupported ordinary codegen"),
                }
            }
            "--emit=dep-info,metadata,link" | "--error-format=json" => {
                ensure!(once.insert(w))
            }
            s if super::rust_inputs::json_messages(s) => ensure!(once.insert("--json")),
            s if s.starts_with("--edition=") => ensure!(
                once.insert("edition") && matches!(&s[10..], "2015" | "2018" | "2021" | "2024")
            ),
            s if s.ends_with(".rs") && !s.starts_with(['-', '@']) => {
                ensure!(inv.cwd.join(s) == inv.source);
                src += 1;
            }
            _ => anyhow::bail!("unsupported ordinary arg"),
        }
    }
    ensure!(
        src == 1
            && once.contains("--emit=dep-info,metadata,link")
            && once.contains("--crate-type")
            && once.contains("extra-filename")
    );
    Ok(())
}
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    r: &Route,
    i: &Invocation,
    job: &Path,
    tool: &OsStr,
    raw: &[OsString],
    a: &[String],
    name: &str,
    names: &[String],
    outcome: &mut super::completion::Completion,
) -> Result<Option<i32>> {
    shape(a, i, name)?;
    ensure!(
        i.outputs.iter().all(|p| absent(p)),
        "occupied library output"
    );
    let sys = r
        .compiler
        .parent()
        .and_then(Path::parent)
        .context("cannot locate sysroot")?
        .canonicalize()?;
    let tl = sys.join(crate::host::rustlib()).join("lib");
    if let Some(rc) = super::descriptor::lookup(r, i, tool, raw, names, outcome)? {
        return Ok(Some(rc));
    }
    stock_product(r, i, job, tool, raw, a, names, outcome, &tl)
}

// The private measurement combined discovery and product code generation using bootstrap.
// This port uses a separate metadata probe; the product always receives stock arguments.
#[allow(clippy::too_many_arguments)]
fn stock_product(
    r: &Route,
    i: &Invocation,
    job: &Path,
    tool: &OsStr,
    raw: &[OsString],
    a: &[String],
    names: &[String],
    outcome: &mut super::completion::Completion,
    tl: &Path,
) -> Result<Option<i32>> {
    if env::var_os("KIRI_STORE_ROLE").as_deref() != Some(OsStr::new("writer")) {
        return Ok(None);
    }
    let scopes = super::rust_inputs::operands(a)?.scopes;
    let view = super::binary_front::Observation::collect(tool, raw, i, &scopes, tl, job)?;
    let paths = view.descriptor_paths()?;
    let cc = env::split_paths(&env::var_os("PATH").context("PATH")?)
        .map(|p| p.join("cc"))
        .find(|p| p.is_file())
        .context("no cc")?;
    let m = Manifest::discover(&Profile {
        compiler: r.compiler.clone(),
        cc,
        prefixes: vec![tl.parent().context("sysroot layout")?.join("bin/gcc-ld")],
        flags: crate::host::lld_driver_flags(),
    })?;
    let runtime = mutable_current(m.nominations())?;
    let id = runtime.digest()?.clone();
    view.check()?;
    let mut cmd = Command::new(tool);
    cmd.args(raw);
    let result = outcome.run(cmd)?;
    let rc = result
        .status
        .code()
        .unwrap_or_else(|| 128 + result.status.signal().unwrap_or(1));
    if result.status.success() {
        let publication = (|| -> Result<()> {
            let dep = fs::read(&i.outputs[0])?;
            view.evidence(i, &dep)?;
            view.no_native_inputs(&i.outputs[2])?;
            ensure!(runtime.digest()? == &id);
            super::descriptor::publish(
                r,
                i,
                tool,
                raw,
                names,
                paths,
                tl.into(),
                Blob::bytes(&dep),
                &result.stdout,
                &result.stderr,
            )
        })();
        note(
            serde_json::json!({"phase":"stock_product_completed","published":publication.is_ok(),"reason":publication.err().map(|e| e.to_string())}),
        );
    }
    Ok(Some(rc))
}
#[cfg(test)]
mod lint_controls {
    use super::*;
    #[test]
    fn literal_lint_level_operands() -> Result<()> {
        for w in [
            "--allow=unexpected_cfgs",
            "--warn=clippy::all",
            "--deny=unused-variables",
            "--forbid=unsafe_code",
            "--force-warn=warnings",
            "-Dwarnings",
            "-W=unused_variables",
            "-Funsafe-code",
            "-Aunused",
        ] {
            assert_eq!(lint_arg(w, None)?, Some(0));
        }
        for w in [
            "--allow",
            "--warn",
            "--deny",
            "--forbid",
            "--force-warn",
            "-A",
            "-W",
            "-D",
            "-F",
        ] {
            assert_eq!(
                lint_arg(w, Some("rustdoc::broken_intra_doc_links"))?,
                Some(1)
            );
            assert!(lint_arg(w, Some("--emit=metadata")).is_err());
            assert!(lint_arg(w, None).is_err());
        }
        for w in [
            "--allow=",
            "--allow=@file",
            "--deny=foo::",
            "--warn=a,b",
            "-D=a=b",
            "-W-lto",
        ] {
            assert!(lint_arg(w, None).is_err());
        }
        for w in ["--warning=foo", "--allowlist=foo", "-C", "--future"] {
            assert_eq!(lint_arg(w, None)?, None);
        }
        Ok(())
    }
}
