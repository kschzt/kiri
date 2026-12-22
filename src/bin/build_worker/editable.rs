use super::{depfile_link, product, product::Proof, verified_store::Backend};
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Read, Seek, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};
fn id(p: &Path) -> Result<Blob> {
    ensure!(p.is_file());
    Blob::read(File::open(p)?)
}
fn ident(s: &str) -> bool {
    !s.is_empty() && s.len() < 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
#[path = "harness_transfer.rs"]
pub(super) mod transfer;

thread_local! {static OCC:std::cell::RefCell<serde_json::Value>=std::cell::RefCell::new(serde_json::Value::Null);}
pub(super) fn occurrence(tool: &OsStr, raw: &[OsString]) {
    if env::var_os("KIRI_NATIVE_METRICS").is_none() {
        return;
    }
    let arg = |k: &str| {
        raw.windows(2)
            .find(|v| v[0] == k)
            .and_then(|v| v[1].to_str())
    };
    let src = raw
        .iter()
        .filter_map(|s| s.to_str())
        .find(|s| s.ends_with(".rs") && !s.starts_with('-'));
    let role = if raw.iter().any(|a| a == "--test") {
        "test_harness"
    } else {
        arg("--crate-type").unwrap_or("unclassified")
    };
    let ident = |k: &str| {
        env::var(k).ok().filter(|s| {
            s.len() <= 96
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    };
    let data = serde_json::json!({"occurrence":{"run":ident("KIRI_RUN_ID"),"attempt":ident("KIRI_TRY_ID"),"id":format!("{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos())},"role":role,"crate":arg("--crate-name"),"input":src,"argv_cwd_digest":Blob::of(&(tool,raw,env::current_dir().ok())).ok(),"extern_count":raw.iter().filter(|s|*s=="--extern").count()});
    OCC.with(|c| *c.borrow_mut() = data);
}
pub(super) fn installed_event(mut v: serde_json::Value) {
    if let Some(p) = env::var_os("KIRI_NATIVE_METRICS") {
        OCC.with(|c| {
            if let Some(o) = c.borrow().as_object() {
                for (k, val) in o {
                    v[k] = val.clone()
                }
            }
        });
        if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).open(p) {
            let mut l = v.to_string();
            l.push('\n');
            let _ = f.write(l.as_bytes());
        }
    }
}
pub(super) fn installed(
    tool: &OsStr,
    raw: &[OsString],
    outcome: &mut super::completion::Completion,
) -> Result<Option<i32>> {
    let Some(r) = super::route::Route::discover(tool, raw) else {
        return Ok(None);
    };
    let leaf = r.role == "other"
        && raw
            .windows(2)
            .any(|p| p[0] == "--crate-type" && (p[1] == "lib" || p[1] == "rlib"))
        && raw.iter().any(|p| p == "--emit=dep-info,metadata,link");
    if super::descriptor::active()
        && (!leaf
            || raw
                .iter()
                .any(|v| v.as_encoded_bytes().starts_with(b"link-arg=")))
    {
        return Ok(None);
    }
    if !leaf && (r.role != "test_harness" || !raw.iter().any(|a| a == "--extern")) {
        return Ok(None);
    };
    let a = raw
        .iter()
        .map(|a| a.to_str().context("unsupported argv").map(str::to_owned))
        .collect::<Result<Vec<_>>>()?;
    let parsed = super::rust_inputs::operands(&a)?;
    let declared_scopes = parsed.scopes;
    let ext = parsed.externs;
    let search = parsed
        .dependency
        .into_iter()
        .map(|p| r.cwd.join(p))
        .collect();
    let name = a
        .windows(2)
        .find(|p| p[0] == "--crate-name")
        .context("name")?[1]
        .clone();
    let suffix = a
        .iter()
        .find_map(|s| s.strip_prefix("extra-filename="))
        .context("suffix")?;
    ensure!(
        ident(&name)
            && suffix.len() == 17
            && suffix.starts_with('-')
            && suffix[1..].bytes().all(|c| c.is_ascii_hexdigit())
    );
    let stem = format!("{name}{suffix}");
    let names = if leaf {
        vec![
            format!("{stem}.d"),
            format!("lib{stem}.rmeta"),
            format!("lib{stem}.rlib"),
        ]
    } else {
        vec![format!("{stem}.d"), stem.clone()]
    };
    let source = r.cwd.join(
        a.iter()
            .find(|p| p.ends_with(".rs") && !p.starts_with('-'))
            .context("source")?,
    );
    let externs = ext.clone();
    let invocation = super::rust_inputs::Invocation {
        cwd: r.cwd.clone(),
        source,
        outputs: names.iter().map(|n| r.out_dir.join(n)).collect(),
        search,
        externs,
    };
    // Link-argument producer evidence remains with the existing object/link handler.
    if leaf && !a.iter().any(|v| v.starts_with("link-arg=")) {
        let job = super::owner::current()?;
        if super::descriptor::active() {
            return super::reported_product::run(
                &r,
                &invocation,
                &job,
                tool,
                raw,
                &a,
                &name,
                &names,
                outcome,
            );
        }
        if !invocation.externs.is_empty()
            && env::var("KIRI_BINARY_DEP_DISCOVERY").as_deref() == Ok("missing")
            && super::live_frontend::missing_locator(&job, &invocation)?
        {
            return super::reported_product::run(
                &r,
                &invocation,
                &job,
                tool,
                raw,
                &a,
                &name,
                &names,
                outcome,
            );
        }
        return super::ordinary_product::run(
            &r,
            &invocation,
            &job,
            tool,
            raw,
            &a,
            &name,
            &names,
            outcome,
        );
    }
    if leaf {
        let job = super::owner::current()?;
        ensure!(
            invocation.externs.is_empty()
                && !a
                    .iter()
                    .any(|v| v == "--extern" || v.starts_with("--extern=")),
            "nonleaf producer unsupported"
        );
        ensure!(
            a.iter()
                .all(|v| !v.starts_with("-Z") && !v.starts_with("@"))
                && a.iter().filter(|v| v.ends_with(".rs")).count() == 1
                && a.windows(2)
                    .filter(|v| v[0] == "-C")
                    .all(|v| v[1].starts_with("metadata=")
                        || v[1].starts_with("extra-filename=")
                        || v[1] == "strip=debuginfo"
                        || v[1] == "embed-bitcode=no"
                        || v[1]
                            .strip_prefix("link-arg=")
                            .is_some_and(|s| Path::new(s).is_absolute() && Path::new(s).is_file())),
            "unqualified leaf args"
        );
        let mut live = super::live_frontend::Live::new(&r, &invocation, &job)?;
        ensure!(invocation.outputs.iter().all(|p| p
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)));
        let mut cmd = Command::new(tool);
        cmd.args(raw);
        let c = outcome.run(
            cmd,
            super::completion::Layout::Native(r.out_dir.clone()),
            &names,
        )?;
        super::completion::fault("store_emit")?;
        let rc = c
            .status
            .code()
            .unwrap_or_else(|| 128 + c.status.signal().unwrap_or(1));
        let reg = (|| -> Result<()> {
            ensure!(rc == 0 && super::owner::current()? == job);
            let d = fs::read(&invocation.outputs[0])?;
            super::live_frontend::verify_producer_dep(&invocation.outputs[0], &invocation, &live)?;
            let front = live.evidence(&invocation, &d)?;
            let mut vars = env::vars_os()
                .filter(|(k, _)| !k.as_encoded_bytes().starts_with(b"KIRI_"))
                .collect::<Vec<_>>();
            vars.sort();
            let objpins = a
                .windows(2)
                .filter(|v| v[0] == "-C")
                .filter_map(|v| v[1].strip_prefix("link-arg="))
                .map(|p| Ok((p, live.held.pin(Path::new(p))?)))
                .collect::<Result<Vec<_>>>()?;
            let act = Blob::of(&(
                "per-build-registered-arm/2",
                &objpins,
                raw,
                &r.cwd,
                vars,
                id(&r.compiler)?,
                front,
            ))?;
            let rt = tokio::runtime::Builder::new_current_thread().build()?;
            let db = rt.block_on(Backend::new(&format!("file://{}/cas", job.display()), true))?;
            super::live_frontend::record_held(
                &job,
                &db,
                &rt,
                &r.out_dir,
                &name,
                act,
                &names,
                &c.stdout,
                &c.stderr,
                &mut live.held,
                Some(&live.sdk_requests),
            )?;
            live.held.check()
        })();
        installed_event(
            serde_json::json!({"phase":"producer_registration","name":name,"rc":rc,"registered":reg.is_ok(),"reason":reg.err().map(|e|format!("{e:#}"))}),
        );
        return Ok(Some(rc));
    }
    super::app_phase::mark("prelookup_setup");
    let live = super::live_frontend::HarnessFiles::new(&invocation)?;
    let job = tempfile::Builder::new()
        .prefix("kiri-harness-local-")
        .tempdir()?;
    let job = job.path();
    let cmp = env::var_os("KIRI_STORE_ROLE").as_deref() == Some(OsStr::new("writer"));
    let tmp = std::rc::Rc::new(
        tempfile::Builder::new()
            .prefix(".typed-")
            .tempdir_in(&r.out_dir)?,
    );
    let stage = tmp.path();
    fs::set_permissions(stage, fs::Permissions::from_mode(0o700))?;
    let mut argv = raw.to_vec();
    let ix = argv.iter().position(|v| v == "--out-dir").context("out")?;
    argv[ix + 1] = stage.into();
    let ld = stage.join("selected.d");
    argv.extend([
        OsString::from("-C"),
        OsString::from(format!("link-arg=-Wl,--dependency-file={}", ld.display())),
    ]);
    let adapter = tempfile::Builder::new()
        .prefix("link-adapter-")
        .tempdir_in(&job)?;
    let ad = adapter.path();
    fs::set_permissions(ad, fs::Permissions::from_mode(0o700))?;
    for n in ["cc", "ld.lld"] {
        std::os::unix::fs::symlink(env::current_exe()?, ad.join(n))?;
    }
    super::app_phase::mark("tool_path");
    let realcc = env::split_paths(&env::var_os("PATH").context("path")?)
        .map(|d| d.join("cc"))
        .find(|p| p.is_file())
        .context("cc")?;
    let prefix = r
        .compiler
        .parent()
        .and_then(Path::parent)
        .context("installed compiler")?
        .join("lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld");
    let m = Manifest::discover(&Profile {
        compiler: r.compiler.clone(),
        cc: realcc.clone(),
        prefixes: vec![prefix.clone()],
        flags: vec!["-m64".into(), "-fuse-ld=lld".into()],
    })?;
    let libdir = &m.libdir;
    let linker = libdir.parent().context("target bin")?.join("bin/rust-lld");
    ensure!(linker.is_file());
    fs::write(ad.join("delegates"), serde_json::to_vec(&(realcc, linker))?)?;
    fs::write(ad.join("logical.json"), serde_json::to_vec(&(&a, &stage))?)?;
    argv.extend([
        OsString::from("-C"),
        OsString::from(format!("linker={}", ad.join("cc").display())),
    ]);
    super::app_phase::mark("discovery_hint_lookup");
    let cache = env::var("KIRI_STORE_URL")?;
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    let db = rt.block_on(Backend::new(&cache, cmp))?;
    let mut vars = env::vars_os()
        .filter(|(k, _)| !k.as_encoded_bytes().starts_with(b"KIRI_"))
        .collect::<Vec<_>>();
    vars.sort();
    let idx = Blob::of(&("installed-discovery-hint/1", raw, &r.cwd, vars))?;
    let hd = tempfile::tempdir_in(&job)?;
    let hn = vec!["h.json".to_owned()];
    let blob_hint: Option<super::live_frontend::Hint> = if rt
        .block_on(db.restore(&idx.hash, &hn, hd.path(), true, Some(&[0o600])))?
        .is_some()
    {
        Some(serde_json::from_slice(&fs::read(hd.path().join(&hn[0]))?)?)
    } else {
        None
    };
    installed_event(
        serde_json::json!({"phase":"discovery_lookup","found":blob_hint.is_some(),"externs":invocation.externs.len(),"index":idx}),
    );
    use super::runtime_identity::mutable_current;
    use super::tool_selection::{Manifest, Profile};
    super::app_phase::mark("tool_discovery_identity");
    let cc = env::split_paths(&env::var_os("PATH").context("PATH")?)
        .map(|d| d.join("cc"))
        .find(|p| p.is_file())
        .context("no cc")?;
    let runtime = mutable_current(m.nominations())?;
    let digest = runtime.digest()?;
    installed_event(
        serde_json::json!({"phase":"tool_selection_checked","profile":m.profile,"component":digest,"wrapper":m.selected_ld,"loader":m.loader,"sdk_paths":m.sdk.len(),"runtime_paths":m.runtime.len(),"negative_paths":m.negatives.len()}),
    );
    let cached_dirs = |args: &[String]| -> Result<&[PathBuf]> {
        let mut effective = Vec::new();
        for a in args {
            if a.starts_with("-B/") || matches!(a.as_str(), "-m64" | "-fuse-ld=lld") {
                effective.push(a.as_str())
            } else {
                ensure!(
                    !a.starts_with("--sysroot") && !a.starts_with("-specs") && a != "-B",
                    "unqualified search context"
                );
            }
        }
        ensure!(
            effective == ["-m64", &format!("-B{}", prefix.display()), "-fuse-ld=lld"],
            "unmatched effective driver search context"
        );
        Ok(&m.searchdirs)
    };
    let cached_native = blob_hint
        .as_ref()
        .map(|h| {
            super::native_search::group_search::NativeBytes::for_hint(
                &h.external,
                &m.sysroot,
                &m.drivers,
            )
        })
        .unwrap_or_default();
    super::app_phase::mark("product_lookup_validation");
    let qualify = |bh: &super::live_frontend::Hint| -> Result<_> {
        let _t = super::clock::span("native_qualification"); // A driver may consume a response file before LLD sees any @ token.
        for arg in a.iter().chain(&bh.cc_args) {
            if arg.starts_with('@') || arg.contains("=@") || arg.contains(",@") {
                anyhow::bail!("unbound response-file inputs");
            }
        }
        for pair in bh.lld.windows(2) {
            if pair[0] == "-plugin" || pair[0] == "--plugin" {
                let plugin = Path::new(&pair[1]).canonicalize()?;
                ensure!(
                    m.drivers
                        .iter()
                        .any(|d| d.canonicalize().ok().as_ref() == Some(&plugin)),
                    "unbound linker plugin/runtime"
                );
            }
        }
        live.held.check()?;
        let evidence = live.evidence(&invocation, &bh.dep)?;
        let g = super::native_search::group_search::Groups::resolve_with(
            &r.cwd,
            &bh.lld,
            &cached_native,
        )?;
        ensure!(g.joins(&bh.external)?, "GROUP/depfile mismatch");
        let (objects, count, prior) = super::object_inputs::reconcile(
            cached_dirs(&bh.cc_args)?,
            &bh.cc_args,
            &bh.lld,
            &a,
            &bh.external,
            &g,
        )?;
        let mask = u32::from_str_radix(
            fs::read_to_string("/proc/self/status")?
                .lines()
                .find_map(|s| s.strip_prefix("Umask:"))
                .context("umask")?
                .trim(),
            8,
        )?;
        let proof = product::QualifiedInputs::from_closed(Proof {
            frontend: Blob::of(&("installed-extern-files/1", &r.compiler))?,
            runtime: runtime.digest()?.clone(),
            invocation: idx.clone(),
            rust_inputs: evidence,
            linked: Blob::of(&(g.component()?, objects))?,
            slots: vec![
                (names[0].clone(), 0o666 & !mask),
                (names[1].clone(), 0o777 & !mask),
            ],
        });
        installed_event(
            serde_json::json!({"phase":"native_closure","compiler_search_kinds":declared_scopes.iter().map(|(k,_)|k).collect::<Vec<_>>(),"external":bh.external.len(),"non_group_file_occurrences":count,"earlier_driver_candidates":prior,"group_selections":g.selections().count(),"group_absences":g.absences().count()}),
        );
        Ok(proof)
    };
    if let Some(h) = blob_hint.as_ref() {
        let p = qualify(h)?;
        let (k, ns, ms) = p.identity()?;
        outcome.attempting_restore(&r.out_dir, &ns)?;
        if let Some((o, e, ..)) =
            rt.block_on(
                db.restore_guarded(&k.hash, &ns, &r.out_dir, true, Some(&ms), || {
                    ensure!(qualify(h)?.identity()?.0 == k);
                    Ok(())
                }),
            )?
        {
            std::io::stdout().write_all(&o)?;
            std::io::stderr().write_all(&e)?;
            installed_event(
                serde_json::json!({"phase":"product_installed","key":k,"slots":ns,"modes":ms}),
            );
            return Ok(Some(0));
        }
        outcome.restore_missed();
        installed_event(serde_json::json!({"phase":"product_ac_absent","key":k}));
    }

    // Compiler custody: do not mark started until spawn succeeds. Cache maintenance
    // after the exit can refuse publication, never request another compiler.
    super::app_phase::mark("compiler_setup");
    let watcher = super::app_phase::watch(ad);
    let mut cmd = Command::new(tool);
    cmd.args(&argv);
    let c = outcome.run(
        cmd,
        super::completion::Layout::Staged(tmp.clone(), r.out_dir.clone()),
        &names,
    );
    super::app_phase::stop(watcher);
    let c = c?;
    super::app_phase::mark("post_emit");
    let rc = c
        .status
        .code()
        .unwrap_or_else(|| 128 + c.status.signal().unwrap_or(1));
    installed_event(serde_json::json!({"phase":"compiler_returned","rc":rc}));
    super::completion::fault("store_emit")?;
    if rc != 0 {
        return Ok(Some(rc));
    }
    let err = transfer::forward_diagnostics(&c.stderr, stage, &r.out_dir, &names);
    let d = stage.join(&names[0]);
    let exe = stage.join(&stem);
    let checked = (|| -> Result<()> {
        let strict = transfer::diagnostics(&c.stderr, stage, &r.out_dir, &names, true)?;
        ensure!(strict == err);
        ensure!(
            transfer::dep(&fs::read(&d)?, stage, &r.out_dir, &names)?
                == fs::read(&invocation.outputs[0])?
        );
        let ext = ext.into_iter().map(|(_, p)| p).collect::<Vec<_>>();
        let rep = depfile_link::observe(&r.cwd, &exe, &d, &ld, &ext)
            .context("post-emit depfile observation")?;
        ensure!(!fs::read(&exe)?
            .windows(stage.as_os_str().as_encoded_bytes().len())
            .any(|x| x == stage.as_os_str().as_encoded_bytes()));
        let mut artifacts = vec![];
        for n in &names {
            let p = r.out_dir.join(n);
            artifacts.push((n, id(&p)?, p.metadata()?.mode() & 0o7777));
        }
        if cmp {
            super::completion::fault("publication")?;
            let dep = fs::read(&invocation.outputs[0])?;
            let evidence = match live.evidence(&invocation, &dep) {
                Ok(v) => v,
                Err(e) => {
                    installed_event(
                        serde_json::json!({"phase":"post_emit_refusal","published":false,"reason":format!("{e:#}"),"rc":rc}),
                    );
                    return Ok(());
                }
            };
            let external = rep
                .linker
                .iter()
                .filter(|p| !p.starts_with(stage))
                .cloned()
                .collect();
            let lld = serde_json::from_slice(
                &fs::read(ad.join("lld.argv")).context("no final linker callback")?,
            )?;
            let cc_args = serde_json::from_slice(&fs::read(ad.join("cc.argv"))?)?;
            let hint = super::live_frontend::Hint {
                dep,
                external,
                lld,
                cc_args,
            };
            let f = hd.path().join(&hn[0]);
            fs::write(&f, serde_json::to_vec(&hint)?)?;
            fs::set_permissions(&f, fs::Permissions::from_mode(0o600))?;
            rt.block_on(db.publish_guarded(
                &idx.hash,
                &hn,
                hd.path(),
                &[],
                &[],
                Some(&[0o600]),
                || live.held.check(),
            ))?;
            installed_event(
                serde_json::json!({"phase":"discovery_registered","index":idx,"frontend":evidence}),
            );
            let publication = (|| -> Result<Blob> {
                let p = qualify(&hint)?;
                let (k, ns, ms) = p.identity()?;
                let before: Blob = serde_json::from_slice(
                    &fs::read(ad.join("before.component"))
                        .context("no complete pre-link object witness")?,
                )?;
                let g = super::native_search::group_search::Groups::resolve(&r.cwd, &hint.lld)?;
                let (op, _, _) = super::object_inputs::reconcile(
                    &super::object_inputs::driver_dirs(&cc, &hint.cc_args)?,
                    &hint.cc_args,
                    &hint.lld,
                    &a,
                    &hint.external,
                    &g,
                )?;
                ensure!(
                    before == Blob::of(&(g.component()?, op.clone()))?,
                    "link inputs changed during emit: pre {} current {} GROUP {} objects {}",
                    before.hash,
                    Blob::of(&(g.component()?, op.clone()))?.hash,
                    g.component()?.hash,
                    op.hash
                );
                rt.block_on(db.publish_guarded(
                    &k.hash,
                    &ns,
                    &r.out_dir,
                    &c.stdout,
                    &err,
                    Some(&ms),
                    || {
                        ensure!(qualify(&hint)?.identity()?.0 == k);
                        Ok(())
                    },
                ))?;
                Ok(k)
            })();
            installed_event(
                serde_json::json!({"phase":"product_publication","key":publication.as_ref().ok(),"refusal":publication.as_ref().err().map(|e|format!("{e:#}"))}),
            );
        }
        installed_event(
            serde_json::json!({"phase":"installed_typed_emit","name":name,"role":"test_harness","compiler":r.compiler,"externs":ext.len(),"rc":rc,"writer":cmp,"last_link_inputs":rep.linker.len(),"private_vanished":rep.missing.iter().filter(|p|p.starts_with(stage)).count(),"products":artifacts,"stdout":Blob::bytes(&c.stdout),"stderr":Blob::bytes(&err),"publication_reported_separately":true}),
        );
        Ok(())
    })();
    if let Err(e) = checked {
        installed_event(
            serde_json::json!({"phase":"post_emit_refusal","rc":rc,"published":false,"reason":format!("{e:#}")}),
        );
    }
    Ok(Some(rc))
}

pub(super) fn delegate_entry() -> Result<Option<i32>> {
    use std::os::unix::process::CommandExt;
    let arg0 = env::args_os().next().unwrap_or_default();
    let p = Path::new(&arg0);
    let Some(n) = p.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    if !matches!(n, "cc" | "ld.lld") {
        return Ok(None);
    }
    let dir = p.parent().context("adapter dir")?;
    ensure!(
        p.is_absolute()
            && dir.canonicalize()? == dir
            && dir.metadata()?.uid() == unsafe { libc::geteuid() }
            && dir.metadata()?.mode() & 0o077 == 0
    );
    let (cc, lld): (PathBuf, PathBuf) = serde_json::from_slice(&fs::read(dir.join("delegates"))?)?;
    ensure!(cc.is_absolute() && lld.is_absolute());
    let a = env::args_os().skip(1).collect::<Vec<_>>();
    if n == "cc" {
        let observe = (|| -> Result<()> {
            let words = a
                .iter()
                .map(|v| v.to_str().context("unsupported cc argument encoding"))
                .collect::<Result<Vec<_>>>()?;
            fs::write(dir.join("cc.argv"), serde_json::to_vec(&words)?)?;
            fs::write(
                dir.join("driver.dirs"),
                serde_json::to_vec(&super::object_inputs::driver_dirs(
                    &cc,
                    &words.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                )?)?,
            )?;
            Ok(())
        })();
        if let Err(e) = observe {
            let _ = fs::write(dir.join("before.error"), e.to_string());
        }
        return Err(Command::new(cc)
            .arg0("cc")
            .arg(format!("-B{}", dir.display()))
            .args(a)
            .exec()
            .into());
    }
    let injected = format!("-L{}", dir.display());
    let mut removed = false;
    let mut delegated = vec![OsString::from("-flavor"), OsString::from("gnu")];
    for word in a {
        if !removed && word == OsStr::new(&injected) {
            removed = true;
        } else {
            delegated.push(word)
        }
    }
    let before = (|| -> Result<_> {
        let args = delegated
            .iter()
            .map(|s| {
                s.to_str()
                    .map(str::to_owned)
                    .context("unbound non-UTF8 linker input")
            })
            .collect::<Result<Vec<_>>>()?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("lld.argv"))?;
        serde_json::to_writer(&mut f, &args)?;
        drop(f);
        let (raw, stage): (Vec<String>, PathBuf) =
            serde_json::from_slice(&fs::read(dir.join("logical.json"))?)?;
        let cc_args = serde_json::from_slice::<Vec<String>>(&fs::read(dir.join("cc.argv"))?)?;
        let g = super::native_search::group_search::Groups::resolve(&env::current_dir()?, &args)?;
        let mut files = g
            .selections()
            .map(|(_, r)| r.to_owned())
            .collect::<BTreeSet<_>>();
        for q in args.iter().map(Path::new) {
            if q.is_absolute() && !q.starts_with(&stage) && q.extension() == Some(OsStr::new("o")) {
                files.insert(q.canonicalize()?);
            }
        }
        let (objects, _, _) = super::object_inputs::reconcile(
            &serde_json::from_slice::<Vec<PathBuf>>(&fs::read(dir.join("driver.dirs"))?)?,
            &cc_args,
            &args,
            &raw,
            &files.into_iter().collect::<Vec<_>>(),
            &g,
        )?;
        Blob::of(&(g.component()?, objects))
    })();
    match before {
        Ok(b) => {
            if let Ok(bytes) = serde_json::to_vec(&b) {
                let _ = fs::write(dir.join("before.component"), bytes);
            }
        }
        Err(e) => {
            let _ = fs::write(dir.join("before.error"), format!("{e:#}"));
        }
    };
    super::app_phase::link_mark(dir);
    Err(Command::new(lld).args(delegated).exec().into())
}
