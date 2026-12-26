//! What the worker tells people and tools: the metrics file, and one line per session.
use super::{
    executor::{Request, Text},
    kinds::launcher,
    services::folder,
    why::Why,
};
use crate::Blob;
use serde_json::{json, Value};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Mutex,
    },
    time::Instant,
};

pub struct Events {
    metrics: Option<PathBuf>,
    /// The first thing to tell the user. Empty when it was told.
    said: Mutex<Option<String>>,
    later: AtomicBool,
    /// How many results could not be stored, and why the first one.
    lost: Mutex<Option<(usize, String)>>,
    /// Why each command ran, by when it ended, if the user asked.
    whys: Option<Mutex<Vec<(Instant, String)>>>,
}
/// The file with what earlier sessions had left to tell.
fn later() -> Option<PathBuf> {
    Some(folder().ok()?.join("to-tell"))
}
/// What they had left. Whoever takes it tells it.
pub fn take_left() -> Option<String> {
    take(&later()?).ok().filter(|t| !t.is_empty())
}
/// The file stays: a session that has it open may be about to write.
fn take(path: &Path) -> io::Result<String> {
    let mut f = File::options().read(true).write(true).open(path)?;
    f.lock()?;
    let mut text = String::new();
    f.read_to_string(&mut text)?;
    f.set_len(0)?;
    Ok(text)
}
fn add(path: &Path, lines: &[String]) -> io::Result<()> {
    let mut f = File::options().append(true).create(true).open(path)?;
    f.lock()?;
    f.write_all((lines.join("\n") + "\n").as_bytes())
}
impl Events {
    pub fn from_env() -> Self {
        Self {
            metrics: env::var_os("KIRI_NATIVE_METRICS").map(Into::into),
            said: Mutex::new(take_left()),
            later: AtomicBool::new(false),
            lost: Mutex::default(),
            whys: None,
        }
    }
    /// The user wants to know why each command ran.
    pub fn explain(&mut self) {
        self.whys = Some(Mutex::default());
    }
    pub fn ran(&self, request: &Request, ended: Instant, why: &Why) {
        self.because(ended, || match why {
            Why::NotKept => NOT_KEPT.into(),
            why => format!("{}: {why}", title(request)),
        });
    }
    pub fn ran_unstored(&self, request: &Request, ended: Instant, e: &anyhow::Error) {
        self.because(ended, || format!("{}: not stored: {e:#}", title(request)));
    }
    /// rustdoc compiles the doctests of `request` by itself.
    pub fn left_to_rustdoc(&self, request: &Request, e: &anyhow::Error) {
        self.because(Instant::now(), || {
            format!("{}: not stored: {e:#}", doctests(request))
        });
    }
    fn because(&self, ended: Instant, text: impl FnOnce() -> String) {
        if let Some(whys) = &self.whys {
            let (mut whys, text) = (whys.lock().unwrap(), text());
            // These are about more than one command.
            let many = text == NOT_KEPT || text.starts_with(DOCTESTS);
            if !many || !whys.iter().any(|(_, t)| *t == text) {
                whys.push((ended, text));
            }
        }
    }
    pub fn explains(&self) -> bool {
        self.whys.is_some()
    }
    pub fn take_whys(&self) -> Vec<String> {
        let whys = self
            .whys
            .as_ref()
            .map(|w| std::mem::take(&mut *w.lock().unwrap()));
        let mut whys = whys.unwrap_or_default();
        whys.sort_by_key(|w| w.0);
        whys.into_iter().map(|w| w.1).collect()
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
    /// A result that was to be stored is not.
    pub fn lose(&self, e: &anyhow::Error) {
        let mut lost = self.lost.lock().unwrap();
        lost.get_or_insert_with(|| (0, format!("{e:#}"))).0 += 1;
    }
    /// What is left to tell when everything is stored that can be.
    pub fn take_last(&self) -> Vec<String> {
        let lost = self.lost.lock().unwrap().take().map(|(n, why)| {
            let results = if n == 1 { "result was" } else { "results were" };
            format!("{n} {results} not stored: {why}")
        });
        let said = Some(self.take_said()).filter(|s| !s.is_empty());
        said.into_iter().chain(lost).collect()
    }
    /// For the end of a session: nobody was there to hear this. `all`: somebody will ask.
    pub fn leave(&self, last: &[String], all: bool) {
        if all || self.later.load(Relaxed) {
            let _ = later().map(|p| add(&p, last));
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
const NOT_KEPT: &str =
    "with CI set, Kiri does not remember inputs, so it cannot say why something was compiled";
const DOCTESTS: &str = "compiled the doctests of";
fn doctests(request: &Request) -> String {
    let package = request.var("CARGO_PKG_NAME").unwrap_or_default();
    format!("{DOCTESTS} {}", package.to_string_lossy())
}
/// What `request` did, for people.
fn title(request: &Request) -> String {
    let package = request.var("CARGO_PKG_NAME").unwrap_or_default();
    let package = package.to_string_lossy();
    if request.script {
        return format!("ran the build script of {package}");
    }
    if request.doctest.is_some() {
        return doctests(request);
    }
    if launcher::program(request).is_some() {
        return format!("compiled {package} (build script)");
    }
    let name = request.operand("--crate-name").unwrap_or_default();
    let test = request.args.iter().any(|a| a == "--test");
    let test = if test { " (test)" } else { "" };
    format!("compiled {}{test}", name.to_string_lossy())
}
fn describe(request: &Request) -> Value {
    let arg = |k| request.operand(k).and_then(|v| v.to_str());
    let Some(name) = arg("--crate-name") else {
        if request.doctest.is_none() {
            return Value::Null;
        }
        // Several in one program have no line.
        let [package, file, line] = [
            "CARGO_PKG_NAME",
            "UNSTABLE_RUSTDOC_TEST_PATH",
            "UNSTABLE_RUSTDOC_TEST_LINE",
        ]
        .map(|k| request.var(k).and_then(|v| v.to_str()));
        return json!({"package": package, "input": file, "line": line});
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
    let argv = (
        Text::from(&request.program),
        args.iter().map(Text::from).collect::<Vec<_>>(),
        &request.cwd,
    );
    json!({
        "occurrence": {
            "run": ident("KIRI_RUN_ID"),
            "attempt": ident("KIRI_TRY_ID"),
            "id": request.id,
        },
        "role": role,
        "crate": name,
        "input": source,
        "argv_cwd_digest": Blob::of(&argv).ok(),
        "extern_count": args.iter().filter(|s| *s == "--extern").count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sessions end while others start.
    #[test]
    fn what_is_left_is_told_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("to-tell");
        let line = ["lost".to_owned()];
        let count = || take(path).map_or(0, |t| t.lines().count());
        let told: usize = std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| (0..500).for_each(|_| add(path, &line).unwrap()));
            }
            let readers = [0; 2].map(|_| s.spawn(|| (0..1000).map(|_| count()).sum::<usize>()));
            readers.into_iter().map(|r| r.join().unwrap()).sum()
        });
        assert_eq!(told + count(), 2000);
    }
}
