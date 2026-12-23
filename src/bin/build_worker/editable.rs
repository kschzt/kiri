use cargo_kiri::Blob;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
};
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
