//! `kiri-re`: stock Cargo decides what to build; every rustc run, link and build script
//! runs on a REAPI worker. There is no local fallback: an action that cannot run
//! remotely fails the build. See docs/remote-execution.md.
mod client;
mod rustc;
mod tree;
mod wire;

use crate::{proto::Digest, Blob};
use anyhow::{bail, ensure, Context, Result};
use client::{Client, Done};
use prost::Message;
use rustc::{is_probe, quote, Roots, Rustc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};
use tree::{digest, stub, write, Inputs};

const STATE: &str = "KIRI_RE_STATE";
const OUT: &str = ".kiri/out";

/// Written once by the front end, read by every process Cargo starts for us.
#[derive(Serialize, Deserialize)]
struct Config {
    endpoint: String,
    instance: String,
    salt: String,
    /// Absolute path of the matching Rust toolchain on every worker.
    toolchain: String,
    roots: Roots,
    target: PathBuf,
    /// Cargo's own environment. Anything a child sees beyond this was set by Cargo.
    base_env: BTreeMap<String, String>,
}

/// Host-specific or secret-bearing variables that never describe the build itself.
fn is_private(name: &str) -> bool {
    matches!(
        name,
        "PATH"
            | "HOME"
            | "PWD"
            | "OLDPWD"
            | "SHLVL"
            | "_"
            | "TMPDIR"
            | "LD_LIBRARY_PATH"
            | "MAKEFLAGS"
            | "MFLAGS"
            | "CARGO_MAKEFLAGS"
            | "CARGO_HOME"
            | "CARGO_TARGET_DIR"
            | "RUSTC"
            | "RUSTDOC"
            | "CARGO"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
    ) || ["KIRI_", "RUSTUP_", "CARGO_REGISTR"]
        .iter()
        .any(|p| name.starts_with(p))
}

fn utf8_env() -> BTreeMap<String, String> {
    env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Variables Cargo set for this process, plus any the action turned out to read.
fn action_env(
    now: &BTreeMap<String, String>,
    base: &BTreeMap<String, String>,
    read: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    now.iter()
        .filter(|(k, v)| !is_private(k) && (base.get(*k) != Some(v) || read.contains(*k)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Environment names that rustc's dep-info or a build script's directives say were read.
fn declared_reads(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|line| {
            let name = [
                "# env-dep:",
                "cargo:rerun-if-env-changed=",
                "cargo::rerun-if-env-changed=",
            ]
            .iter()
            .find_map(|p| line.strip_prefix(p))?;
            Some(name.split('=').next().unwrap_or(name).to_owned())
        })
        .collect()
}

/// A unit's private output directory, or something below it. Cargo has used both
/// `build/NAME-HASH/out` and `build/NAME/HASH/out`.
fn in_script_output(path: &Path, target: &Path) -> bool {
    path.strip_prefix(target).is_ok_and(|p| {
        let mut parts = p.components().map(|c| c.as_os_str());
        parts.any(|c| c == "build") && parts.any(|c| c == "out")
    })
}

struct Session {
    config: Config,
    state: PathBuf,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
}

impl Session {
    fn load() -> Result<Self> {
        let state = PathBuf::from(env::var_os(STATE).context("run this through `kiri-re cargo`")?);
        let config = serde_json::from_slice(&fs::read(state.join("config.json"))?)?;
        Ok(Self {
            config,
            state,
            env: utf8_env(),
            cwd: env::current_dir()?,
        })
    }
    fn tmp(&self) -> PathBuf {
        self.state.join("tmp")
    }
    async fn client(&self) -> Result<Client> {
        let c = &self.config;
        Client::connect(&c.endpoint, &c.instance, &c.salt).await
    }
    fn closure_file(&self, stem: &Path) -> PathBuf {
        let key = Blob::bytes(stem.as_os_str().as_encoded_bytes()).hash;
        self.state.join("closure").join(key)
    }
    /// Direct externs and everything they were compiled against.
    fn closure(&self, externs: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
        let mut all = BTreeSet::new();
        for path in externs {
            let stem = rustc::stem(path);
            let known = fs::read(self.closure_file(&stem)).with_context(|| {
                format!("{} was not built by this kiri-re target", path.display())
            })?;
            all.extend(serde_json::from_slice::<BTreeSet<PathBuf>>(&known)?);
            all.insert(stem);
        }
        Ok(all)
    }
    /// The package's own files, plus any file or build-script output named by an argument or variable.
    fn inputs<'a>(&self, text: impl Iterator<Item = &'a str>, own: &Path) -> Result<Inputs> {
        let mut inputs = Inputs::default();
        inputs.dir(&self.cwd)?;
        let target = &self.config.target;
        let skip = |p: &Path| p == target || p.file_name().is_some_and(|n| n == ".git");
        let package = self.env.get("CARGO_MANIFEST_DIR");
        let package = Path::new(package.context("Cargo did not set CARGO_MANIFEST_DIR")?);
        inputs.tree(package, &skip)?;
        for path in text.flat_map(|s| self.config.roots.paths(s)) {
            if path == own {
                continue;
            }
            if path.is_file() {
                inputs.file(&path)?;
            } else if path.is_dir() && in_script_output(&path, target) {
                inputs.tree(&path, &skip)?;
            }
        }
        Ok(inputs)
    }
    /// Runs `words` with a clean environment and restores client spellings in everything it prints.
    fn script(
        &self,
        env: &BTreeMap<String, String>,
        words: &[String],
        out: &str,
        dest: &Path,
    ) -> String {
        let sdk = &self.config.toolchain;
        let word = |s: &str| self.config.roots.word(s);
        let mut vars = vec![
            format!("PATH={}", quote(&format!("{sdk}/bin:/usr/bin:/bin"))),
            "HOME=\"$K\"/tmp TMPDIR=\"$K\"/tmp".into(),
            format!("CARGO={}", quote(&format!("{sdk}/bin/cargo"))),
            format!("RUSTC={}", quote(&format!("{sdk}/bin/rustc"))),
            format!("RUSTDOC={}", quote(&format!("{sdk}/bin/rustdoc"))),
        ];
        vars.extend(env.iter().map(|(k, v)| word(&format!("{k}={v}"))));
        let cwd = quote(&self.cwd.to_string_lossy());
        let dest = dest.to_string_lossy().replace(['\\', '&', '|'], "\\$0");
        format!(
            "R=$(pwd -P); K=$R/.kiri; O=$R/{out}\n\
             mkdir -p \"$K/tmp\" \"$O\" || exit 125\n\
             cd \"$R\"{cwd} || exit 125\n\
             client() {{ sed -e \"s|$O|\"{dest}\"|g\" -e \"s|$R/|/|g\" \"$1\"; }}\n\
             env -i {vars} {words} >\"$K/stdout\" 2>\"$K/stderr\"\n\
             rc=$?\n\
             for f in \"$O\"/*.d; do if [ -f \"$f\" ]; then\n\
             client \"$f\" >\"$K/d\" && cat \"$K/d\" >\"$f\"; fi; done\n\
             client \"$K/stdout\"; client \"$K/stderr\" >&2\n\
             exit $rc\n",
            out = quote(out),
            dest = quote(&dest),
            vars = vars.join(" "),
            words = words.join(" "),
        )
    }
    /// Repeat with a variable added if the action declares that it read one Cargo did not set.
    async fn act(
        &self,
        client: &Client,
        job: &Job<'_>,
        reads: impl Fn(&Done) -> Vec<Digest>,
    ) -> Result<Done> {
        let mut read = BTreeSet::new();
        loop {
            let started = Instant::now();
            let env = action_env(&self.env, &self.config.base_env, &read);
            let text = env
                .iter()
                .filter(|(k, _)| *k != "OUT_DIR" || job.kind != "script");
            // Crates found through a dependency directory are listed individually in `files`.
            let args = job.args.iter().map(|s| s.as_str());
            let args = args.filter(|a| !a.starts_with("dependency="));
            let text = text.map(|(_, v)| v.as_str()).chain(args);
            let mut inputs = self.inputs(text, &job.dest)?;
            for path in &job.files {
                inputs.file(path)?;
            }
            let script = self.script(&env, &job.words, &job.out, &job.dest);
            let done = client.run(&script, inputs, &job.out, &self.tmp()).await?;
            self.log(client, job, &done, started)?;
            if done.exit != 0 {
                return Ok(done);
            }
            let mut declared = declared_reads(&String::from_utf8_lossy(&done.stdout));
            for d in reads(&done) {
                declared.extend(declared_reads(&String::from_utf8_lossy(
                    &fetch(client, &Digest::parse(Some(d))?, &self.tmp()).await?,
                )));
            }
            let sent = action_env(&self.env, &self.config.base_env, &declared);
            if sent.keys().all(|k| env.contains_key(k)) {
                return Ok(done);
            }
            read.extend(declared);
        }
    }
    fn log(&self, client: &Client, job: &Job<'_>, done: &Done, started: Instant) -> Result<()> {
        let at = |t: &Option<wire::Timestamp>| {
            t.as_ref()
                .map(|t| t.seconds as f64 + f64::from(t.nanos) / 1e9)
        };
        let m = &done.metadata;
        let mut line = serde_json::to_vec(&serde_json::json!({
            "kind": job.kind, "name": job.name, "links": job.links, "action": done.action,
            "operation": done.operation, "cached": done.cached, "exit": done.exit,
            "worker": m.worker, "queued": at(&m.queued), "worker_start": at(&m.worker_start),
            "worker_completed": at(&m.worker_completed), "execution_start": at(&m.execution_start),
            "execution_completed": at(&m.execution_completed),
            "client_seconds": started.elapsed().as_secs_f64(), "cas": client.stats(),
        }))?;
        line.push(b'\n');
        let path = self.state.join("log.jsonl");
        let mut log = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)?;
        Ok(log.write_all(&line)?)
    }

    async fn rustc(&self, args: &[String]) -> Result<i32> {
        let args = expand(args)?;
        let mut r = Rustc::parse(&args)?;
        r.cargo_bin = self.env.contains_key("CARGO_BIN_NAME");
        let client = self.client().await?;
        let deps = self.closure(&r.externs)?;
        let mut files: BTreeSet<PathBuf> = r.externs.iter().cloned().collect();
        for stem in &deps {
            files.insert(rustc::product(stem, r.links())?);
        }
        let word = |s: &String| self.config.roots.word(s);
        let mut words = vec![
            quote(&format!("{}/bin/rustc", self.config.toolchain)),
            "\"--remap-path-prefix=$R/=/\"".into(),
            "--out-dir \"$O\"".into(),
        ];
        words.extend(r.args.iter().map(word));
        let job = Job {
            kind: "rustc",
            name: &r.crate_name,
            links: r.links(),
            args: &r.args,
            words,
            files,
            out: OUT.into(),
            dest: r.out_dir.clone(),
        };
        let dep_info = |done: &Done| {
            let files = done.tree.root.iter().flat_map(|d| &d.files);
            let files = files.filter(|f| f.name.ends_with(".d"));
            files.filter_map(|f| f.digest.clone()).collect()
        };
        let done = self.act(&client, &job, dep_info).await?;
        if done.exit == 0 {
            self.install(&client, &r, &done, &deps).await?;
        }
        emit(&done)?;
        Ok(done.exit)
    }
    async fn install(
        &self,
        client: &Client,
        r: &Rustc,
        done: &Done,
        deps: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        let root = done.tree.root.as_ref().context("no output directory")?;
        ensure!(
            root.directories.is_empty() && root.symlinks.is_empty() && !root.files.is_empty(),
            "unexpected rustc outputs"
        );
        let kiri = env::current_exe()?;
        let staged = tempfile::tempdir_in(self.tmp())?;
        let mut fetch = BTreeMap::new();
        let mut install = Vec::new();
        for file in &root.files {
            crate::safe(&file.name)?;
            let blob = Digest::parse(file.digest.clone())?;
            let path = r.out_dir.join(&file.name);
            if file.name.ends_with(".d") || r.is_deliverable(&file.name) {
                let from = staged.path().join(&blob.hash);
                fetch.insert(blob, from.clone());
                install.push((from, path, file.is_executable));
            } else {
                let launcher = r.is_build_script().then_some(kiri.as_path());
                write(&path, stub(&blob, launcher)?.as_bytes(), file.is_executable)?;
                let closure = self.closure_file(&rustc::stem(&path));
                write_atomic(&closure, &serde_json::to_vec(deps)?)?;
            }
        }
        client.fetch(fetch).await?;
        for (from, path, executable) in install {
            write(&path, &fs::read(from)?, executable)?;
        }
        Ok(())
    }

    /// Cargo started a build script. `program` is the placeholder installed by `install`.
    async fn launch(&self, program: &str, args: &[String]) -> Result<i32> {
        let program = self.cwd.join(program);
        ensure!(!digest(&program)?.1, "not a remote build script");
        let out = self
            .env
            .get("OUT_DIR")
            .context("Cargo did not set OUT_DIR")?;
        let out = PathBuf::from(out);
        let client = self.client().await?;
        let mut words = vec![self.config.roots.word(&program.to_string_lossy())];
        words.extend(args.iter().map(|a| self.config.roots.word(a)));
        let job = Job {
            kind: "script",
            name: self.env.get("CARGO_PKG_NAME").map_or("", |s| s),
            links: false,
            args,
            words,
            files: BTreeSet::from([program]),
            out: out.strip_prefix("/")?.to_string_lossy().into_owned(),
            dest: out.clone(),
        };
        let done = self.act(&client, &job, |_| vec![]).await?;
        if done.exit == 0 {
            let _ = fs::remove_dir_all(&out);
            let root = done.tree.root.as_ref().context("no OUT_DIR")?;
            let children = done.tree.children.iter().map(|d| {
                let key = Blob::bytes(&d.encode_to_vec());
                (key, d)
            });
            place(&out, root, &children.collect(), 0)?;
        }
        emit(&done)?;
        Ok(done.exit)
    }
}

struct Job<'a> {
    kind: &'static str,
    name: &'a str,
    links: bool,
    args: &'a [String],
    /// Shell words, already quoted and rebased.
    words: Vec<String>,
    files: BTreeSet<PathBuf>,
    out: String,
    dest: PathBuf,
}

async fn fetch(client: &Client, blob: &Blob, tmp: &Path) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir_in(tmp)?;
    let path = dir.path().join("blob");
    client
        .fetch(BTreeMap::from([(blob.clone(), path.clone())]))
        .await?;
    Ok(fs::read(path)?)
}

fn place(
    at: &Path,
    dir: &wire::Directory,
    children: &BTreeMap<Blob, &wire::Directory>,
    depth: u32,
) -> Result<()> {
    ensure!(depth < 64, "output tree too deep");
    fs::create_dir_all(at)?;
    for file in &dir.files {
        crate::safe(&file.name)?;
        let blob = Digest::parse(file.digest.clone())?;
        let text = stub(&blob, None)?;
        write(&at.join(&file.name), text.as_bytes(), file.is_executable)?;
    }
    for link in &dir.symlinks {
        crate::safe(&link.name)?;
        ensure!(
            !link.target.starts_with('/'),
            "build script output contains an absolute symlink: {}",
            link.name
        );
        std::os::unix::fs::symlink(&link.target, at.join(&link.name))?;
    }
    for child in &dir.directories {
        crate::safe(&child.name)?;
        let blob = Digest::parse(child.digest.clone())?;
        let next = children.get(&blob).context("incomplete output tree")?;
        place(&at.join(&child.name), next, children, depth + 1)?;
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("no parent")?)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

// Outputs are installed first: Cargo starts dependents as soon as it reads an artifact message.
fn emit(done: &Done) -> Result<()> {
    std::io::stdout().write_all(&done.stdout)?;
    std::io::stderr().write_all(&done.stderr)?;
    Ok(())
}

/// Cargo falls back to `@file` when a command line is too long for the kernel.
fn expand(args: &[String]) -> Result<Vec<String>> {
    let mut all = Vec::new();
    for arg in args {
        match arg.strip_prefix('@') {
            Some(path) => all.extend(fs::read_to_string(path)?.lines().map(Into::into)),
            None => all.push(arg.clone()),
        }
    }
    Ok(all)
}

fn required(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("set {name}"))
}

async fn cargo(args: &[String]) -> Result<i32> {
    let command = args.first().map(String::as_str);
    // Doctests are compiled by rustdoc, outside the wrapper, against files that stay in CAS.
    ensure!(
        matches!(command, Some("build" | "check"))
            || (command == Some("test") && args.iter().any(|a| a == "--no-run")),
        "supported commands: build, check, test --no-run"
    );
    ensure!(
        !args.iter().any(|a| a.starts_with("--target-dir")),
        "set CARGO_TARGET_DIR instead of --target-dir"
    );
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut query = Command::new(&cargo);
    query.args(["metadata", "--format-version=1", "--no-deps", "--offline"]);
    if let Some(i) = args.iter().position(|a| a == "--manifest-path") {
        query.args(&args[i..(i + 2).min(args.len())]);
    }
    let found = query.stderr(Stdio::inherit()).output()?;
    ensure!(found.status.success(), "cargo metadata failed");
    let found: serde_json::Value = serde_json::from_slice(&found.stdout)?;
    let path = |key: &str| found[key].as_str().context("bad cargo metadata");
    // Placeholders would confuse a plain `cargo build`, so never share its directory.
    let target = PathBuf::from(path("target_directory")?).join("kiri-re");
    let home = match env::var("CARGO_HOME") {
        Ok(home) => home,
        Err(_) => format!("{}/.cargo", required("HOME")?),
    };
    let state = target.join(".kiri");
    for dir in ["closure", "tmp"] {
        fs::create_dir_all(state.join(dir))?;
    }
    let mut roots = vec![
        path("workspace_root")?.to_owned(),
        target.to_string_lossy().into_owned(),
        home,
    ];
    // Path dependencies may live outside the workspace.
    for package in found["packages"].as_array().into_iter().flatten() {
        for dep in package["dependencies"].as_array().into_iter().flatten() {
            roots.extend(dep["path"].as_str().map(Into::into));
        }
    }
    let config = Config {
        endpoint: required("KIRI_RE_ENDPOINT")?,
        instance: env::var("KIRI_RE_INSTANCE").unwrap_or_else(|_| "main".into()),
        salt: env::var("KIRI_RE_SALT").unwrap_or_default(),
        toolchain: required("KIRI_RE_TOOLCHAIN")?,
        roots: Roots(roots),
        target: target.clone(),
        base_env: utf8_env(),
    };
    write_atomic(&state.join("config.json"), &serde_json::to_vec(&config)?)?;
    let _ = fs::remove_file(state.join("log.jsonl"));

    let client = Client::connect(&config.endpoint, &config.instance, &config.salt).await?;
    let local = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let local = Command::new(local).arg("-vV").output()?.stdout;
    let version = format!(
        "mkdir -p {OUT}; exec {}/bin/rustc -vV",
        quote(&config.toolchain)
    );
    let remote = client
        .run(&version, Inputs::default(), OUT, &state.join("tmp"))
        .await?;
    if remote.exit != 0 || remote.stdout != local {
        bail!(
            "worker toolchain differs from the local one:\n{}{}",
            String::from_utf8_lossy(&remote.stdout),
            String::from_utf8_lossy(&remote.stderr)
        );
    }
    let status = Command::new(&cargo)
        .args(args)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", env::current_exe()?)
        .env(STATE, &state)
        .status()?;
    summarize(&state)?;
    Ok(status.code().unwrap_or(1))
}

fn summarize(state: &Path) -> Result<()> {
    let log = fs::read_to_string(state.join("log.jsonl")).unwrap_or_default();
    let mut count = BTreeMap::<String, [u32; 2]>::new();
    for line in log.lines() {
        let row: serde_json::Value = serde_json::from_str(line)?;
        let kind = match (row["kind"].as_str(), row["links"].as_bool()) {
            (Some("script"), _) => "build scripts",
            (_, Some(true)) => "compiles with link",
            _ => "library compiles",
        };
        let cached = usize::from(row["cached"].as_bool() == Some(true));
        count.entry(kind.into()).or_default()[cached] += 1;
    }
    for (kind, [ran, hit]) in count {
        eprintln!("kiri-re: {kind}: {ran} ran on workers, {hit} from the action cache");
    }
    Ok(())
}

pub async fn main(args: Vec<String>) -> Result<i32> {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("cargo") => cargo(rest).await,
        Some("launch") => {
            let (program, args) = rest.split_first().context("missing build script")?;
            Session::load()?.launch(program, args).await
        }
        Some(compiler) if is_probe(rest) => {
            Err(Command::new(compiler).args(rest).exec()).context("run local compiler query")
        }
        Some(_) if !rest.is_empty() => Session::load()?.rustc(rest).await,
        _ => bail!("usage: kiri-re cargo build|check|test --no-run [ARGS]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        let own = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
        items.iter().map(own).collect()
    }

    #[test]
    fn actions_get_cargos_variables_and_declared_reads_but_not_the_users_environment() {
        let base = map(&[("SECRET", "s"), ("CFLAGS", "-O1"), ("PATH", "/bin")]);
        let mut now = base.clone();
        now.extend(map(&[
            ("OUT_DIR", "/t/out"),
            ("CARGO_BIN_EXE_a-b", "/t/a-b"),
            ("CARGO_REGISTRY_TOKEN", "t"),
            ("PATH", "/x:/bin"),
        ]));
        let sent = |read: &[&str]| {
            let read = read.iter().map(|s| s.to_string()).collect();
            let sent = action_env(&now, &base, &read);
            sent.into_keys().collect::<Vec<_>>()
        };
        assert_eq!(sent(&[]), ["CARGO_BIN_EXE_a-b", "OUT_DIR"]);
        assert_eq!(
            sent(&["CFLAGS", "PATH", "UNSET"]),
            ["CARGO_BIN_EXE_a-b", "CFLAGS", "OUT_DIR"]
        );
    }

    #[test]
    fn reads_are_taken_from_dep_info_and_both_directive_spellings() {
        let text = "a.d: a.rs\n# env-dep:SET=value=x\n# env-dep:UNSET\ncargo:rerun-if-env-changed=CC\ncargo::rerun-if-env-changed=AR\ncargo:rustc-env=NO=1\n";
        let names: Vec<_> = declared_reads(text).into_iter().collect();
        assert_eq!(names, ["AR", "CC", "SET", "UNSET"]);
    }

    #[test]
    fn only_build_script_output_directories_are_expanded() {
        let t = Path::new("/w/target");
        assert!(in_script_output(
            Path::new("/w/target/debug/build/z-1/out/lib"),
            t
        ));
        for no in [
            "/w/target/debug/deps",
            "/w/build/z/out",
            "/w/target/debug/build/z-1",
        ] {
            assert!(!in_script_output(Path::new(no), t));
        }
    }

    #[test]
    fn script_output_trees_reject_escapes_and_missing_children() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |name: &str| wire::Directory {
            files: vec![wire::FileNode {
                name: name.into(),
                digest: Some((&Blob::bytes(b"x")).into()),
                is_executable: false,
            }],
            ..Default::default()
        };
        let child = file("gen.rs");
        let key = Blob::bytes(&child.encode_to_vec());
        let root = wire::Directory {
            directories: vec![wire::DirectoryNode {
                name: "sub".into(),
                digest: Some((&key).into()),
            }],
            ..Default::default()
        };
        let out = tmp.path().join("out");
        assert!(place(&out, &root, &BTreeMap::new(), 0).is_err());
        place(&out, &root, &BTreeMap::from([(key, &child)]), 0).unwrap();
        let (blob, here) = digest(&out.join("sub/gen.rs")).unwrap();
        assert!(!here && blob == Blob::bytes(b"x"));
        assert!(place(&out, &file("../x"), &BTreeMap::new(), 0).is_err());
    }
}
