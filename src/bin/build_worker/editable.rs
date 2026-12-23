use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
};
fn ident(s: &str) -> bool {
    !s.is_empty() && s.len() < 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

thread_local! {static OCC:std::cell::RefCell<serde_json::Value>=const { std::cell::RefCell::new(serde_json::Value::Null) };}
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
    let leaf = !r.executable
        && raw
            .windows(2)
            .any(|p| p[0] == "--crate-type" && (p[1] == "lib" || p[1] == "rlib"))
        && raw.iter().any(|p| p == "--emit=dep-info,metadata,link");
    if !leaf
        || raw
            .iter()
            .any(|v| v.as_encoded_bytes().starts_with(b"link-arg="))
    {
        return Ok(None);
    }
    let a = raw
        .iter()
        .map(|a| a.to_str().context("unsupported argv").map(str::to_owned))
        .collect::<Result<Vec<_>>>()?;
    let parsed = super::rust_inputs::operands(&a)?;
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
    let names = vec![
        format!("{stem}.d"),
        format!("lib{stem}.rmeta"),
        format!("lib{stem}.rlib"),
    ];
    let source = r.cwd.join(
        a.iter()
            .find(|p| p.ends_with(".rs") && !p.starts_with('-'))
            .context("source")?,
    );
    let invocation = super::rust_inputs::Invocation {
        cwd: r.cwd.clone(),
        source,
        outputs: names.iter().map(|n| r.out_dir.join(n)).collect(),
        externs: parsed.externs,
    };
    let job = super::owner::current()?;
    super::reported_product::run(&r, &invocation, &job, tool, raw, &a, &name, &names, outcome)
}
