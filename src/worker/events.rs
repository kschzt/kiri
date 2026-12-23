//! What the worker tells people and tools: the metrics file, and one line per Cargo run.
use super::{executor::Request, services::Marks};
use crate::Blob;
use serde_json::{json, Value};
use std::{env, fs::File, io::Write, path::PathBuf, sync::Mutex};

pub struct Events {
    metrics: Option<PathBuf>,
    marks: Marks,
    /// In a session, which has no terminal: the first thing to tell the user.
    said: Option<Mutex<String>>,
}
impl Events {
    pub fn from_env(marks: Marks) -> Self {
        Self {
            metrics: env::var_os("KIRI_NATIVE_METRICS").map(Into::into),
            marks,
            said: None,
        }
    }
    pub fn for_session() -> Self {
        let said = Some(Mutex::default());
        Self {
            said,
            ..Self::from_env(Marks::default())
        }
    }
    /// What a session has to tell since the last time it was asked.
    pub fn take_said(&self) -> String {
        let said = self.said.as_ref().map(|s| s.lock().unwrap());
        said.map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default()
    }
    /// Tell the user something, once in each Cargo run.
    pub fn say(&self, request: &Request, reason: &str) {
        // Cargo hides what its version and configuration probes print.
        let seen = self.said.is_some() || request.args.iter().any(|a| a == "--out-dir");
        if seen && self.marks.set("said") {
            match &self.said {
                Some(said) => *said.lock().unwrap() = reason.to_owned(),
                None => eprintln!("kiri: {reason}"),
            }
        }
    }
    /// Append an event about a whole session.
    pub fn note_session(&self, event: Value) {
        self.write(&event);
    }
    /// Append an event about `request` to the metrics file, if there is one.
    pub fn note(&self, request: &Request, mut event: Value) {
        if self.metrics.is_none() {
            return;
        }
        for (k, v) in describe(request).as_object().into_iter().flatten() {
            event[k] = v.clone();
        }
        self.write(&event);
    }
    fn write(&self, event: &Value) {
        let file = |p| File::options().append(true).create(true).open(p).ok();
        if let Some(mut f) = self.metrics.as_ref().and_then(file) {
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
