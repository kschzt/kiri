//! Ordinary host library AC. The hint is only an authenticated depfile locator;
//! reconstruct the current proof (including producer slots) before product lookup.
use super::{
    live_frontend::{self, Live},
    owner,
    product::QualifiedInputs,
    route::Route,
    runtime_identity::mutable_current,
    rust_inputs::Invocation,
    tool_selection::{Manifest, Profile},
    verified_store::Backend,
};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::Command,
};
fn note(v: serde_json::Value) {
    super::editable::installed_event(v)
}
fn absent(p: &Path) -> bool {
    p.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
fn sdk_slots(lib: &Path) -> Result<Vec<PathBuf>> {
    let mut p = Vec::new();
    for e in fs::read_dir(lib)? {
        let e = e?;
        ensure!(
            e.file_type()?.is_file() && p.len() < 1024,
            "unsupported SDK library inventory"
        );
        p.push(e.path());
    }
    p.sort();
    ensure!(!p.is_empty());
    Ok(p)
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
enum CurrentLib {
    Registered(Live),
    Reported(super::binary_front::Observation),
}
impl CurrentLib {
    fn check(&self) -> Result<()> {
        match self {
            Self::Registered(v) => v.held.check(),
            Self::Reported(v) => v.check(),
        }
    }
    fn evidence(&self, i: &Invocation, dep: &[u8]) -> Result<Blob> {
        match self {
            Self::Registered(v) => v.evidence(i, dep),
            Self::Reported(v) => v.evidence(i, dep),
        }
    }
    fn namespace(&self) -> &Blob {
        match self {
            Self::Registered(v) => &v.namespace,
            Self::Reported(v) => &v.namespace,
        }
    }
    fn pin(&mut self, p: &Path) -> Result<Blob> {
        match self {
            Self::Registered(v) => v.held.pin(p),
            Self::Reported(v) => v.held.pin(p),
        }
    }
}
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
    let tl = sys.join("lib/rustlib/x86_64-unknown-linux-gnu/lib");
    if super::descriptor::active() {
        if let Some(rc) = super::descriptor::lookup(r, i, tool, raw, names, outcome)? {
            return Ok(Some(rc));
        }
        return stock_product(r, i, job, tool, raw, a, names, outcome, &tl);
    }
    let stdlib = sdk_slots(&tl)?;
    let mode = env::var_os("KIRI_BINARY_DEP_DISCOVERY");
    let use_report = mode.as_deref() == Some(OsStr::new("missing")) && !i.externs.is_empty();
    let mut view = if use_report {
        let o = super::rust_inputs::operands(a)?;
        CurrentLib::Reported(super::binary_front::Observation::collect(
            tool, raw, i, &o.scopes, &tl, job,
        )?)
    } else {
        CurrentLib::Registered(Live::ordinary(r, i, job)?)
    };
    let cc = env::split_paths(&env::var_os("PATH").context("PATH")?)
        .map(|p| p.join("cc"))
        .find(|p| p.is_file())
        .context("no cc")?;
    let prefix = tl.parent().unwrap().join("bin/gcc-ld");
    let mut manifest = Manifest::discover(&Profile {
        compiler: r.compiler.clone(),
        cc,
        prefixes: vec![prefix],
        flags: vec!["-m64".into(), "-fuse-ld=lld".into()],
    })?;
    ensure!(manifest.sysroot == sys);
    manifest.sdk.extend(stdlib.iter().cloned());
    manifest.sdk.sort();
    manifest.sdk.dedup();
    let runtime = mutable_current(manifest.nominations())?;
    let toolpin = runtime.digest()?.clone();
    let mut vars: Vec<_> = env::vars_os()
        .filter(|(k, _)| {
            !matches!(
                k.to_str(),
                Some(
                    "KIRI_STORE_URL"
                        | "KIRI_STORE_ROLE"
                        | "KIRI_NATIVE_METRICS"
                        | "KIRI_RUN_ID"
                        | "KIRI_TRY_ID"
                )
            )
        })
        .collect();
    vars.sort();
    let mask = u32::from_str_radix(
        fs::read_to_string("/proc/thread-self/status")?
            .lines()
            .find_map(|s| s.strip_prefix("Umask:"))
            .context("umask")?
            .trim(),
        8,
    )?;
    let inv = Blob::of(&("ordinary-rlib-invocation/1", tool, raw, &r.cwd, &vars, mask))?;
    let slots = names
        .iter()
        .map(|n| (n.clone(), 0o666 & !mask))
        .collect::<Vec<_>>();
    let producer = env::var("KIRI_STORE_ROLE").as_deref() == Ok("writer");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let db = rt.block_on(Backend::new(&env::var("KIRI_STORE_URL")?, producer))?;
    let guard = |v: &CurrentLib| -> Result<()> {
        ensure!(
            owner::current()? == job && sdk_slots(&tl)? == stdlib && runtime.digest()? == &toolpin
        );
        v.check()
    };
    let proof = |v: &CurrentLib, dep: &[u8]| -> Result<QualifiedInputs> {
        guard(v)?;
        Ok(QualifiedInputs::from_closed(super::product::Proof {
            frontend: Blob::bytes(b"held-ordinary-rust-rlib/1"),
            runtime: toolpin.clone(),
            invocation: inv.clone(),
            rust_inputs: v.evidence(i, dep)?,
            linked: Blob::bytes(b"no-native-link/1"),
            slots: slots.clone(),
        }))
    };
    let edges = match &view {
        CurrentLib::Reported(o) => vec![o.direct.clone()],
        CurrentLib::Registered(v) => i
            .externs
            .iter()
            .map(|(_, p)| {
                use super::rust_inputs::Current;
                Ok(v.producer_at(p)?
                    .context("missing current producer")?
                    .action)
            })
            .collect::<Result<Vec<_>>>()?,
    };
    let idx = Blob::of(&(
        "ordinary-dep-hint/1",
        &inv,
        view.namespace(),
        &toolpin,
        &edges,
    ))?;
    let hn = vec!["rust.d".to_owned()];
    let stage = tempfile::tempdir_in(job)?;
    let hp = stage.path().join(&hn[0]);
    let register =
        |view: &mut CurrentLib, key: &Blob, stdout: &[u8], stderr: &[u8]| -> Result<()> {
            if !i.externs.is_empty() {
                return Ok(());
            } // never register a nonleaf with an empty dependency list
            let CurrentLib::Registered(v) = view else {
                return Ok(());
            };
            let local =
                rt.block_on(Backend::new(&format!("file://{}/cas", job.display()), true))?;
            live_frontend::record_held(
                job,
                &local,
                &rt,
                &r.out_dir,
                name,
                key.clone(),
                names,
                stdout,
                stderr,
                &mut v.held,
                Some(&v.sdk_requests),
            )
        };
    if rt
        .block_on(db.restore(&idx.hash, &hn, stage.path(), true, Some(&[0o600])))?
        .is_some()
    {
        let dep = fs::read(&hp)?;
        if let Ok(p) = proof(&view, &dep) {
            let (k, ns, ms) = p.identity()?;
            // Once installation starts, no error may fall through to a compiler over
            // a partially written generation. Absence alone returns control to Cargo.
            outcome.attempting_restore(&r.out_dir, &ns)?;
            let hit =
                rt.block_on(
                    db.restore_guarded(&k.hash, &ns, &r.out_dir, true, Some(&ms), || guard(&view)),
                )?;
            if let Some((o, e, ..)) = hit {
                guard(&view)?;
                let reg = register(&mut view, &k, &o, &e);
                note(
                    serde_json::json!({"phase":"ordinary_library_hit","crate":name,"action":k,"out_dir":r.out_dir,"slots":ns,"registered":i.externs.is_empty()&&reg.is_ok()}),
                );
                std::io::stdout().write_all(&o)?;
                std::io::stderr().write_all(&e)?;
                return Ok(Some(0));
            }
            outcome.restore_missed();
        }
    }
    guard(&view)?;
    let mut cmd = Command::new(tool);
    cmd.args(raw);
    let result = outcome.run(
        cmd,
        super::completion::Layout::Native(r.out_dir.clone()),
        names,
    )?;
    super::completion::fault("store_emit")?;
    let rc = result
        .status
        .code()
        .unwrap_or_else(|| 128 + result.status.signal().unwrap_or(1));
    let mut key = None;
    let mut reg = false;
    let mut published = false;
    let checked = (|| -> Result<()> {
        ensure!(rc == 0);
        let dep = fs::read(&i.outputs[0])?;
        let (k, ns, ms) = proof(&view, &dep)?.identity()?;
        key = Some(k.clone());
        for path in &i.outputs {
            view.pin(path)?;
        }
        guard(&view)?;
        if let CurrentLib::Reported(o) = &view {
            o.stock_zero(&i.outputs[1], job)?;
        }
        if producer {
            super::completion::fault("publication")?;
            rt.block_on(db.publish_guarded(
                &k.hash,
                &ns,
                &r.out_dir,
                &result.stdout,
                &result.stderr,
                Some(&ms),
                || {
                    guard(&view)?;
                    ensure!(proof(&view, &dep)?.identity()?.0 == k);
                    Ok(())
                },
            ))?;
            fs::write(&hp, &dep)?;
            fs::set_permissions(&hp, fs::Permissions::from_mode(0o600))?;
            rt.block_on(db.publish_guarded(
                &idx.hash,
                &hn,
                stage.path(),
                &[],
                &[],
                Some(&[0o600]),
                || {
                    guard(&view)?;
                    ensure!(proof(&view, &dep)?.identity()?.0 == k);
                    Ok(())
                },
            ))?;
            published = true;
        }
        register(&mut view, &k, &result.stdout, &result.stderr)?;
        reg = i.externs.is_empty();
        Ok(())
    })();
    note(
        serde_json::json!({"phase":"ordinary_library_emit","crate":name,"rc":rc,"action":key,"out_dir":r.out_dir,"slots":names,"published":published,"registered":reg,"reason":checked.err().map(|e|e.to_string())}),
    );

    Ok(Some(rc))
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
        flags: vec!["-m64".into(), "-fuse-ld=lld".into()],
    })?;
    let runtime = mutable_current(m.nominations())?;
    let id = runtime.digest()?.clone();
    view.check()?;
    let mut cmd = Command::new(tool);
    cmd.args(raw);
    let result = outcome.run(
        cmd,
        super::completion::Layout::Native(r.out_dir.clone()),
        names,
    )?;
    let rc = result
        .status
        .code()
        .unwrap_or_else(|| 128 + result.status.signal().unwrap_or(1));
    if result.status.success() {
        let publication = (|| -> Result<()> {
            let dep = fs::read(&i.outputs[0])?;
            view.evidence(i, &dep)?;
            view.stock_zero(&i.outputs[1], job)?;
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
            serde_json::json!({"phase":"stock_product_completed","published":publication.is_ok()}),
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
