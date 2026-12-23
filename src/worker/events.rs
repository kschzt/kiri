//! What the worker tells people and tools: the metrics file, and one line per Cargo run.
use super::{executor::Request, services::Marks};
use crate::Blob;
use serde_json::{json, Value};
use std::{env, fs::File, io::Write, path::PathBuf};

pub struct Events {
    metrics: Option<PathBuf>,
    marks: Marks,
}
impl Events {
    pub fn from_env(marks: Marks) -> Self {
        Self {
            metrics: env::var_os("KIRI_NATIVE_METRICS").map(Into::into),
            marks,
        }
    }
    /// Tell the user something, once in each Cargo run.
    pub fn say(&self, request: &Request, reason: &str) {
        // Cargo hides what its version and configuration probes print.
        if request.args.iter().any(|a| a == "--out-dir") && self.marks.set("said") {
            eprintln!("kiri: {reason}");
        }
    }
    /// Append an event about `request` to the metrics file, if there is one.
    pub fn note(&self, request: &Request, mut event: Value) {
        let Some(path) = &self.metrics else {
            return;
        };
        for (k, v) in describe(request).as_object().into_iter().flatten() {
            event[k] = v.clone();
        }
        if let Ok(mut f) = File::options().append(true).create(true).open(path) {
            let _ = f.write(format!("{event}\n").as_bytes());
        }
    }
}
fn describe(request: &Request) -> Value {
    let arg = |k| request.operand(k).and_then(|v| v.to_str());
    let Some(name) = arg("--crate-name") else {
        return Value::Null;
    };
    let args = &request.args;
    let source = args
        .iter()
        .filter_map(|s| s.to_str())
        .find(|s| s.ends_with(".rs") && !s.starts_with('-'));
    let role = if args.iter().any(|a| a == "--test") {
        "test_harness"
    } else {
        arg("--crate-type").unwrap_or("unclassified")
    };
    let ident = |k| {
        request.var(k)?.to_str().filter(|s| {
            s.len() <= 96
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    };
    json!({
        "occurrence": {
            "run": ident("KIRI_RUN_ID"),
            "attempt": ident("KIRI_TRY_ID"),
            "id": request.id,
        },
        "role": role,
        "crate": name,
        "input": source,
        "argv_cwd_digest": Blob::of(&(&request.program, args, &request.cwd)).ok(),
        "extern_count": args.iter().filter(|s| *s == "--extern").count(),
    })
}
