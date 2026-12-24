//! What the worker tells people and tools: the metrics file, and one line per session.
use super::{executor::Request, limit};
use crate::Blob;
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Mutex,
    },
};

pub struct Events {
    metrics: Option<PathBuf>,
    /// The first thing to tell the user. Empty when it was told.
    said: Mutex<Option<String>>,
    later: AtomicBool,
}
/// What the last session had left to tell.
fn later() -> Option<PathBuf> {
    Some(limit::folder()?.join("to-tell"))
}
impl Events {
    pub fn from_env() -> Self {
        let left = later().and_then(|p| Some((fs::read_to_string(&p).ok()?, fs::remove_file(p))));
        Self {
            metrics: env::var_os("KIRI_NATIVE_METRICS").map(Into::into),
            said: Mutex::new(left.map(|(text, _)| text)),
            later: AtomicBool::new(false),
        }
    }
    /// Tell the user something, once in each session.
    pub fn say(&self, reason: String) {
        self.said.lock().unwrap().get_or_insert(reason);
    }
    /// The same, and if this session ends before the user can see it, the next one tells it.
    pub fn say_sometime(&self, reason: String) {
        self.say(reason);
        self.later.store(true, Relaxed);
    }
    /// For the end of a session.
    pub fn leave(&self) {
        let text = self.take_said();
        if self.later.load(Relaxed) && !text.is_empty() {
            let _ = later().map(|p| fs::write(p, text));
        }
    }
    /// What nobody has told the user yet.
    pub fn take_said(&self) -> String {
        let mut said = self.said.lock().unwrap();
        said.as_mut().map(std::mem::take).unwrap_or_default()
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
