//! The whole request: the target folder that Cargo leaves when it has built everything that a
//! command needs, without what programs wrote there that Cargo ran.
//!
//! It is made of the results of the single commands, which are stored already, and of Cargo's
//! own records about them. Cargo checks a restored folder as it checks its own: most of it by
//! hashes, which it makes again from the command, the manifests and its configuration. Only files
//! it judges by their times. So the key has their contents, and what is restored has the time
//! from before the key was made.
use super::{
    archive::{pack_these, unpack_at},
    launcher,
};
use crate::{
    cargo_config::Config,
    process::{Given, Process},
    worker::{
        digest::each,
        executor::{Request, Run, Text},
        files::{self, identity, same, Identity, Listing, Time},
        noted::{self, given, Group, Known, Made, Noted, Selector},
        outside::{manifests, Outside},
        pipeline::{self, Action},
        places::Places,
        queue::Step,
        rustup,
        services::Services,
        stage::{Item, Stage, TEMPORARY},
        why::Seen,
    },
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot::{channel, Receiver, Sender};

/// What is in the folder, and Cargo's records. The other files have their digests as names.
const TREE: &str = "tree";
const RECORDS: &str = "records";

/// What the user asks for, if nothing of it is there yet.
pub struct Wanted {
    /// The command that the user gave, as this machine's Cargo gets it.
    pub request: Request,
    /// And what `kiri` gave Cargo for that.
    pub given: Given,
    pub target: PathBuf,
    /// This `kiri`. When it has ended nobody waits.
    pub owner: Process,
}
pub struct Whole {
    services: &'static Services,
    request: Request,
    given: Given,
    target: PathBuf,
    owner: Process,
    /// Somewhere in it.
    out: PathBuf,
    places: Places,
    names: [String; 2],
    /// Before anything was read for the key.
    began: Time,
    /// What was put there, for `learn`.
    put: Mutex<Vec<(PathBuf, Placed)>>,
}
/// A file of the target folder.
#[derive(Clone, Serialize, Deserialize)]
struct Placed {
    mode: u32,
    contents: Blob,
    form: Form,
    /// What a library brings along, see `compile::note`.
    #[serde(default)]
    below: Option<Vec<PathBuf>>,
}
#[derive(Clone, Serialize, Deserialize)]
enum Form {
    File,
    /// A folder as an archive.
    Folder,
    /// A build script. This is the path that Cargo starts, where the launcher belongs.
    Script(PathBuf),
}
type Tree = BTreeMap<PathBuf, Placed>;

impl Action for Whole {
    type Reads = Outside;
    const LIST: &'static str = "outside.json";
    /// Cargo waits.
    const SOON: bool = true;
    type Before = ();
    type After = ();

    fn request(&self) -> &Request {
        &self.request
    }
    fn out(&self) -> &Path {
        &self.out
    }
    fn names(&self) -> &[String] {
        &self.names
    }
    fn may_add(&self, name: &str) -> bool {
        name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
    }
    /// They are not where `out` says. See `learn`.
    fn read_by_compiles(&self) -> bool {
        false
    }
    fn event(&self, what: &str) -> Value {
        json!({ "phase": format!("whole_{what}") })
    }
    /// It belongs to all of them: Cargo's records have their paths.
    fn places(&self) -> &Places {
        &self.places
    }
    /// Without what a changed file makes different. Cargo has most of it in its hashes, and
    /// would compile again if it differed. Here it keeps apart what does not fit together.
    fn selector(&self) -> Result<Selector> {
        let vars = self.request.variables(|k| k.to_str().is_none_or(chooses));
        let args: Vec<_> = self.request.args.iter().map(Text::from).collect();
        let configured = configuration(&self.request);
        let digests = &self.services.digests;
        let read = |p: &PathBuf| p.is_file().then(|| digests.of(p)).transpose();
        let configured = each(&configured, read)?.into_iter().collect::<Vec<_>>();
        let target = &self.target;
        let all = (args, target, vars, configured);
        let key = noted::key_in(&self.places, &("kiri/whole/selector/1", given(all)))?;
        Ok(Selector::new(key, Noted::new(&self.request)))
    }
    fn key(&self, selector: &Selector, reads: &Outside, _: Option<&()>) -> Result<Made> {
        // An edit after this has a later time than what is restored.
        while files::now()? <= self.began {
            thread::sleep(Duration::from_millis(1));
        }
        let now = reads.now(&self.services.digests, &self.request, &self.target, None)?;
        let (_, noted) = Noted::after(selector);
        Ok(Made::new(made(&selector.key, now)?, Seen::default(), noted))
    }
    /// To read all programs takes longer than to find the result, and as long as to fetch it.
    fn fits(&self, reads: &Outside) -> Result<bool> {
        let now = reads.programs(&self.services.digests, &self.request)?;
        Ok(reads.made_with == Some(now))
    }
    /// Cargo and `kiri` still run.
    fn wanted(&self) -> bool {
        !self.services.whole.over.load(Relaxed) && self.owner.runs()
    }
    fn before(&self) -> Result<()> {
        Ok(())
    }
    /// It is put together from the results of commands.
    fn collect(&self, _: Time, _: &Run, _: &mut Stage) -> Result<(Listing, ())> {
        bail!("not a command")
    }
    fn reads(&self, _: &Run, _: &Stage, _: &()) -> Result<Outside> {
        bail!("not a command")
    }
    fn unchanged(&self, _: (), _: Time, _: &Outside, _: &()) -> Result<()> {
        bail!("not a command")
    }
    /// First everything in a folder of its own. Then each folder of the target gets its name at
    /// once: what someone else has begun there meanwhile stays, and Cargo checks what it finds.
    fn install(&self, stage: &Path, _: &Outside, _: &[(String, Blob)]) -> Result<()> {
        let tree: Tree = serde_json::from_slice(&fs::read(stage.join(TREE))?)?;
        let new = stage.join("new");
        fs::create_dir(&new)?;
        let time = UNIX_EPOCH + Duration::new(self.began.0.try_into()?, self.began.1 as u32);
        unpack_at(&stage.join(RECORDS), &new, time)?;
        let folders = tree.keys().filter_map(|p| p.parent());
        for d in BTreeSet::from_iter(folders) {
            fs::create_dir_all(new.join(d))?;
        }
        // Files with the same contents: the first one gets the file, and the others copies.
        let mut users: BTreeMap<&str, Vec<&PathBuf>> = BTreeMap::new();
        for (p, f) in &tree {
            users.entry(&f.contents.hash).or_default().push(p);
        }
        each(users.keys().copied(), |name| {
            for (i, p) in users[name].iter().enumerate().rev() {
                self.put(&stage.join(name), &new, p, &tree[*p], i == 0, time)?;
            }
            Ok(())
        })?;
        ensure!(self.wanted(), "nobody waits any more");
        for e in fs::read_dir(&new)? {
            let e = e?;
            fs::rename(e.path(), self.target.join(e.file_name()))
                .context("someone else builds in this target folder")?;
        }
        *self.put.lock().unwrap() = tree.into_iter().collect();
        Ok(())
    }
}
/// The key of a build whose surroundings are `now`.
fn made(selector: &Blob, now: Blob) -> Result<Known<Blob>> {
    noted::key(&("kiri/whole/1", given(selector), given(now)))
}
/// Variables that choose what Cargo builds, and those that tools read.
fn chooses(k: &str) -> bool {
    let cargo = k.strip_prefix("CARGO_").is_some_and(|c| {
        let other = ["TERM_", "REGISTR", "NET_", "HTTP_", "LOG", "MAKEFLAGS"];
        !other.iter().any(|p| c.starts_with(p))
    });
    let rust = k.starts_with("RUSTC") || k.starts_with("RUSTUP_") || k.ends_with("FLAGS");
    cargo || rust || k == "CI" || Group::any(k)
}
/// The files that choose the toolchain and configure Cargo, whether they are there or not.
fn configuration(request: &Request) -> BTreeSet<PathBuf> {
    let home = request.cargo_home();
    let mut all = Config::read(&request.args, &request.cwd, home.as_deref()).files;
    for d in request.cwd.ancestors() {
        all.extend(["rust-toolchain", "rust-toolchain.toml"].map(|n| d.join(n)));
    }
    let rustup = request.var("RUSTUP_HOME").map(PathBuf::from);
    let rustup = rustup.or_else(|| Some(Path::new(request.var("HOME")?).join(".rustup")));
    all.extend(rustup.map(|d| d.join("settings.toml")));
    all
}
impl Whole {
    fn new(services: &'static Services, wanted: Wanted) -> Result<Self> {
        let Wanted {
            request,
            given,
            target,
            owner,
        } = wanted;
        let out = target.join("all");
        Ok(Self {
            services,
            began: files::now()?,
            places: Places::new(&request, &out, &target),
            request,
            given,
            target,
            owner,
            out,
            names: [TREE, RECORDS].map(Into::into),
            put: Mutex::default(),
        })
    }
    fn put(
        &self,
        from: &Path,
        new: &Path,
        p: &Path,
        f: &Placed,
        last: bool,
        time: SystemTime,
    ) -> Result<()> {
        let to = new.join(p);
        if let Form::Folder = f.form {
            fs::create_dir(&to)?;
            return unpack_at(from, &to, time);
        }
        match last {
            true => fs::rename(from, &to)?,
            false => fs::copy(from, &to).map(|_| ())?,
        }
        let mode = fs::Permissions::from_mode(f.mode);
        fs::set_permissions(&to, mode.clone())?;
        let mut there = vec![to];
        if let Form::Script(program) = &f.form {
            let to = new.join(program);
            // Another build may start the shared one just now, and macOS kills a program whose
            // file changes then. Here most scripts do not run.
            launcher::another(&to)?;
            fs::set_permissions(&to, mode)?;
            there.push(to);
        }
        for p in there {
            File::open(p)?.set_modified(time)?;
        }
        Ok(())
    }
    /// For the commands that an edit makes necessary: what they would find out from the files.
    fn learn(&self) {
        let digests = &self.services.digests;
        let put = std::mem::take(&mut *self.put.lock().unwrap());
        let _ = each(0..put.len(), |n| {
            let (p, f) = &put[n];
            let p = self.target.join(p);
            if let (Form::File, Ok(m)) = (&f.form, fs::metadata(&p)) {
                // A change since then shows, as the file has the time of the restore.
                let (then, seconds) = (files::modified(&m), self.began);
                if then == seconds && m.len() == f.contents.size {
                    digests.know(&p, &m, &f.contents);
                }
                if let Some(below) = &f.below {
                    super::compile::remember_below(digests, &p, &f.contents, below);
                }
            }
            Ok(())
        });
    }
}

/// The result of one command that Cargo started, on its way to the whole.
struct Part {
    /// Where each stored file is, and what it was like when the command ended. A folder has none.
    /// Under the name in the command's own result.
    files: BTreeMap<String, (PathBuf, Option<Identity>, Form)>,
    /// Those that name the folders of the build. They go to Cargo's records as they are.
    text: Vec<PathBuf>,
    /// What a build script printed, and where Cargo keeps that.
    printed: Option<(PathBuf, Vec<u8>)>,
    /// Once they were read: the mode and the contents of each file.
    made: Option<BTreeMap<String, (u32, Blob)>>,
    /// Hears when they are stored, or that they never will be.
    stored: Option<Receiver<()>>,
}
/// How a kind describes one of its results. See `Action::part`.
#[derive(Default)]
pub struct Description {
    /// The stored file that holds a folder, and where that is.
    pub folder: Option<(String, PathBuf)>,
    /// The program that Cargo starts, if this compiles a build script, and the real one.
    pub launcher: Option<(PathBuf, PathBuf)>,
    /// Where Cargo keeps what it prints.
    pub printed: Option<PathBuf>,
}
/// Collects a build that began without a target folder.
#[derive(Default)]
pub struct Collected {
    wanted: AtomicBool,
    /// Cargo has ended.
    over: AtomicBool,
    state: Mutex<Option<State>>,
}
struct State {
    whole: Arc<Whole>,
    selector: Blob,
    parts: Vec<Part>,
    outside: Outside,
    /// What Cargo was started with in the end.
    cargo: Option<Given>,
    /// Cargo's records, once it has ended.
    records: Option<Stage>,
    /// Then what the inputs were.
    now: Option<Blob>,
}
impl State {
    /// Everything that Cargo itself has written about this build. An error if another build has
    /// used the folder meanwhile: its records do not fit the results of this one.
    fn records(&self) -> Result<Stage> {
        let target = &self.whole.target;
        // Where commands put their outputs.
        let mut outputs = BTreeSet::new();
        let mut found: BTreeSet<_> = self.parts.iter().flat_map(|p| p.text.clone()).collect();
        for (path, _, form) in self.parts.iter().flat_map(|p| p.files.values()) {
            outputs.insert(match form {
                Form::Folder => Some(&**path),
                _ => path.parent(),
            });
        }
        let mut records = BTreeSet::new();
        for profile in self.profiles()? {
            // One for each command, in an older layout. The newer one has the outputs beside.
            let all = inside(&profile.join(".fingerprint")).unwrap_or_default();
            records.extend(all.iter().filter_map(|(p, _)| {
                let (_, id) = p.file_name()?.to_str()?.rsplit_once('-')?;
                Some(format!("-{id}"))
            }));
            let mut todo = vec![profile.join(".fingerprint"), profile.join("build")];
            while let Some(dir) = todo.pop() {
                if outputs.contains(&Some(&*dir)) || !dir.exists() {
                    continue;
                }
                let all = inside(&dir)?;
                // Where a script writes, `PACKAGE-HASH/out` or `PACKAGE/HASH/out`. Cargo makes an
                // empty one for documentation tests.
                let below = dir.strip_prefix(profile.join("build"));
                let written = below.is_ok_and(|p| p.components().count() > 1 && p.ends_with("out"));
                let foreign = written && !all.is_empty();
                ensure!(!foreign, "another build: {}", dir.display());
                for (p, m) in all {
                    // Results are still being stored.
                    if p.file_name()
                        .is_some_and(|n| n.as_bytes().starts_with(TEMPORARY.as_bytes()))
                    {
                        continue;
                    }
                    if m.is_dir() {
                        todo.push(p);
                    } else if m.is_file() {
                        found.insert(p);
                    }
                }
            }
            // What leads from the user's own libraries to their sources, see `compile::Own`.
            let notes = inside(&profile.join("incremental")).unwrap_or_default();
            found.extend(
                notes
                    .into_iter()
                    .filter(|(_, m)| m.is_file())
                    .map(|(p, _)| p),
            );
        }
        // Some libraries have no such number in their names, so only count.
        let paths = |p: &Part| {
            let all = p.files.values().map(|(path, ..)| path).chain(&p.text);
            all.map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let paths: Vec<_> = self.parts.iter().map(paths).collect();
        let of = |id: &String, all: &Vec<String>| all.iter().any(|p| p.contains(id));
        let foreign = |id: &&String| !paths.iter().any(|all| of(id, all));
        let without = |all: &&Vec<String>| !records.iter().any(|id| of(id, all));
        let (foreign, without) = (
            records.iter().filter(foreign).count(),
            paths.iter().filter(without).count(),
        );
        ensure!(foreign <= without, "another build has records here");
        // Cargo writes this only into a folder that it makes itself.
        found.extend(Some(target.join("CACHEDIR.TAG")).filter(|p| p.is_file()));
        let stage = Stage::new(&self.whole.services.space)?;
        pack_these(target, &found, &stage.join(RECORDS), |size| {
            stage.take(size)
        })?;
        // Cargo writes them after the outputs. So if those are still the ones of this build, the
        // records are.
        for part in &self.parts {
            for (path, then, _) in part.files.values() {
                let now = fs::metadata(path).with_context(|| path.display().to_string())?;
                let same = then.is_none_or(|then| same(path, &then, &identity(&now)));
                ensure!(same, "another build replaced {}", path.display());
            }
            if let Some((path, printed)) = &part.printed {
                let same = fs::read(path).is_ok_and(|now| now == *printed);
                ensure!(same, "another build replaced {}", path.display());
            }
        }
        Ok(stage)
    }
    /// `target/debug` or `target/TRIPLE/debug`.
    fn profiles(&self) -> Result<BTreeSet<PathBuf>> {
        let mut all = BTreeSet::new();
        for (path, ..) in self.parts.iter().flat_map(|p| p.files.values()) {
            let below = path.strip_prefix(&self.whole.target).ok();
            let kind = |c: &Component| {
                ["deps", "build", "examples"]
                    .iter()
                    .any(|k| c.as_os_str() == *k)
            };
            let profile =
                below.map(|p| p.components().take_while(|c| !kind(c)).collect::<PathBuf>());
            let profile = profile.filter(|p| matches!(p.components().count(), 1 | 2));
            let profile =
                profile.with_context(|| format!("built elsewhere: {}", path.display()))?;
            all.insert(self.whole.target.join(profile));
        }
        ensure!(!all.is_empty(), "nothing was built");
        Ok(all)
    }
    /// An error if Cargo was not started with what the user's command says. A script can have
    /// become it, such as another Cargo subcommand: nobody knows what that one read.
    fn is_the_users(&self) -> Result<()> {
        let whole = &self.whole;
        let (had, given) = (
            self.cargo.as_ref().context("nothing was built")?,
            &whole.given,
        );
        // rustup keeps this one for itself.
        let toolchain = |a: &&OsString| a.as_bytes().starts_with(b"+");
        let args = &given.args[given.args.first().filter(toolchain).iter().count()..];
        let same = had.args == given.args || had.args == args;
        ensure!(same, "another program started Cargo, with other arguments");
        let expected = rustup::sets(&whole.request);
        let all = had.env.keys().chain(given.env.keys());
        let all = all.filter_map(|k| k.to_str()).filter(|k| chooses(k));
        for k in all.chain(self.outside.vars.iter().map(|k| &**k)) {
            let value = |g: &Given| g.env.get(OsStr::new(k)).cloned();
            let same = value(had) == value(given) || expected(k);
            ensure!(same, "another program started Cargo, with another {k}");
        }
        Ok(())
    }
    /// What the inputs are, which must be what they were before Cargo began.
    fn look(&mut self) -> Result<()> {
        let whole = &self.whole;
        let (digests, request) = (&whole.services.digests, &whole.request);
        self.is_the_users()?;
        self.outside.leave_out(&whole.target, request);
        self.outside.made_with = Some(self.outside.programs(digests, request)?);
        let since = Some(whole.began);
        let now = self.outside.now(digests, request, &whole.target, since)?;
        let same = pipeline::selector(&**whole)?.key == self.selector;
        ensure!(same, "the configuration changed");
        self.now = Some(now);
        Ok(())
    }
    /// The answer is of how many results it is made.
    fn publish(self) -> Result<usize> {
        let (whole, digests) = (&*self.whole, &self.whole.services.digests);
        let stage = self.records.context("the records are not known")?;
        let now = self.now.context("the inputs are not known")?;
        let (mut tree, mut items) = (Tree::new(), BTreeMap::new());
        let count = self.parts.len();
        let mut waits = vec![];
        for part in self.parts {
            let made = part.made.context("a result is not known")?;
            waits.extend(part.stored);
            for (name, (path, _, form)) in part.files {
                let (mode, contents) = made.get(&name).context("a file is not known")?.clone();
                let form = match form {
                    Form::Script(p) => Form::Script(p.strip_prefix(&whole.target)?.to_owned()),
                    form => form,
                };
                items.entry(contents.hash.clone()).or_insert_with(|| Item {
                    name: contents.hash.clone(),
                    mode: 0o600,
                    contents: contents.clone(),
                    path: path.clone(),
                });
                let placed = Placed {
                    mode,
                    form,
                    below: super::compile::below_library(digests, &path, &contents),
                    contents,
                };
                tree.insert(path.strip_prefix(&whole.target)?.to_owned(), placed);
            }
        }
        fs::write(stage.join(TREE), serde_json::to_vec(&tree)?)?;
        let key = made(&self.selector, now)?;
        let items = items.into_values().collect();
        let keys = (&self.selector, &*key);
        pipeline::publish(
            whole.services,
            whole,
            keys,
            &self.outside,
            (items, waits),
            &stage,
        )?;
        Ok(count)
    }
}
fn inside(dir: &Path) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    let entry = |e: std::io::Result<fs::DirEntry>| {
        let e = e?;
        Ok((e.path(), e.metadata()?))
    };
    files::at(dir, fs::read_dir(dir))?.map(entry).collect()
}
impl Collected {
    /// Whether this build is to be stored as a whole.
    pub fn wanted(&self) -> bool {
        self.wanted.load(Relaxed)
    }
    fn begin(&self, whole: Arc<Whole>, selector: Blob) {
        *self.state.lock().unwrap() = Some(State {
            whole,
            selector,
            parts: vec![],
            outside: Outside::default(),
            cargo: None,
            records: None,
            now: None,
        });
        self.wanted.store(true, Relaxed);
    }
    /// Cargo has ended, so nothing is restored any more.
    pub fn over(&self) {
        self.over.store(true, Relaxed);
    }
    /// The user's Cargo wants its first command, and was started with this.
    pub fn started(&self, cargo: Option<Given>) {
        if let Some(s) = &mut *self.state.lock().unwrap() {
            s.cargo = cargo;
        }
    }
    /// A part of it is not stored, or something else came between.
    pub fn give_up(&self, why: &anyhow::Error) {
        self.wanted.store(false, Relaxed);
        let state = self.state.lock().unwrap().take();
        // Many commands of Cargo build nothing.
        let built = |s: &State| s.cargo.is_some() || !s.parts.is_empty();
        if let Some(s) = state.filter(built) {
            let event = json!({"phase":"whole_local","reason":format!("{why:#}")});
            s.whole.services.events.note(&s.whole.request, event);
        }
    }
    /// The files of a command that has ended, before Cargo goes on. `finished` has what those are
    /// like that are not copies. The answer is its number.
    pub fn add<A: Action>(
        &self,
        action: &A,
        names: &[String],
        finished: impl Fn(&str) -> Option<Identity>,
        printed: &[u8],
    ) -> Option<usize> {
        if !action.request().part || !self.wanted() {
            return None;
        }
        let about = action.part();
        let mut part = Part {
            files: BTreeMap::new(),
            text: vec![],
            printed: about.printed.map(|p| (p, printed.to_vec())),
            made: None,
            stored: None,
        };
        for n in names {
            let path = action.out().join(n);
            if action.text().contains(n) {
                part.text.push(path);
                continue;
            }
            let (path, form) = match (&about.folder, about.launcher.as_ref()) {
                (Some((name, folder)), _) if name == n => (folder.clone(), Form::Folder),
                (_, Some((program, real))) if *program == path => {
                    (real.clone(), Form::Script(program.clone()))
                }
                // A folder with debug info.
                _ if path.is_dir() => (path, Form::Folder),
                _ => (path, Form::File),
            };
            let then = finished(n).filter(|_| !matches!(form, Form::Folder));
            part.files.insert(n.clone(), (path, then, form));
        }
        let mut s = self.state.lock().unwrap();
        let s = s.as_mut()?;
        s.parts.push(part);
        Some(s.parts.len() - 1)
    }
    /// What the result of a part depends on: all names behind its key, and what Cargo itself read
    /// to ask for it.
    pub fn depends<A: Action>(&self, action: &A, outside: Option<Outside>) {
        let package = action.request().var("CARGO_MANIFEST_DIR");
        if let (Some(outside), Some(s)) = (outside, &mut *self.state.lock().unwrap()) {
            s.outside.add(outside);
            s.outside
                .files
                .extend(package.into_iter().flat_map(|d| manifests(Path::new(d))));
        }
    }
    /// The mode and the contents of each file. Tell the answer when they are stored; without
    /// that the whole is not.
    pub fn made(
        &self,
        services: &'static Services,
        part: Option<usize>,
        files: BTreeMap<String, (u32, Blob)>,
    ) -> Sender<()> {
        let (tell, stored) = channel();
        if let (Some(n), Some(s)) = (part, &mut *self.state.lock().unwrap()) {
            (s.parts[n].made, s.parts[n].stored) = (Some(files), Some(stored));
        }
        self.store(services);
        tell
    }
    /// Cargo has ended. Take its records before a later build changes them: the user waits for
    /// this.
    pub fn ended(&self) {
        let mut state = self.state.lock().unwrap();
        let Some(s) = &mut *state else { return };
        match s.records() {
            Ok(stage) => s.records = Some(stage),
            Err(e) => {
                drop(state);
                self.give_up(&e);
            }
        }
    }
    /// Every command has told what it depends on. Look at that before the next edit.
    pub fn look(&self, services: &'static Services) {
        let mut state = self.state.lock().unwrap();
        let Some(s) = state.as_mut().filter(|s| s.now.is_none()) else {
            return;
        };
        let looked = s.look();
        drop(state);
        match looked {
            Ok(()) => self.store(services),
            Err(e) => self.give_up(&e),
        }
    }
    /// Once all is known. In CI the user waits for this, so it does not wait for its parts until
    /// it needs them.
    fn store(&self, services: &'static Services) {
        let mut state = self.state.lock().unwrap();
        let whole = |s: &mut State| s.now.is_some() && s.parts.iter().all(|p| p.made.is_some());
        let Some(s) = state.take_if(whole) else {
            return;
        };
        drop(state);
        self.wanted.store(false, Relaxed);
        services.queue.add(Step::Store, None, move |_| {
            let (whole, began) = (s.whole.clone(), Instant::now());
            let mut event = match s.publish() {
                Ok(parts) => json!({"phase":"whole_published","parts":parts}),
                Err(e) => json!({"phase":"whole_local","reason":format!("{e:#}")}),
            };
            event["upload_ms"] = json!(began.elapsed().as_millis() as u64);
            services.events.note(&whole.request, event);
        });
    }
}

/// Before Cargo starts, in a folder without results: put everything there that this command would
/// build, or collect what it builds. If it is there: what is left to do, for which Cargo need not
/// wait.
pub fn restore(services: &'static Services, wanted: Wanted) -> Option<impl FnOnce()> {
    if services.stores.none() {
        return None;
    }
    let began = Instant::now();
    let found = || -> Result<_> {
        // Cargo marks a target folder that it makes itself.
        let target = wanted.target.clone();
        let new = !target.exists();
        fs::create_dir_all(&target)?;
        let whole = Arc::new(Whole::new(services, wanted)?);
        let selector = pipeline::selector(&*whole)?;
        let found = pipeline::lookup(services, &whole, &selector, began);
        if found.is_none() && new {
            let _ = fs::remove_dir(&target);
        }
        Ok((whole, selector, found))
    };
    match found() {
        Ok((whole, _, Some((_, upload)))) => Some(move || {
            whole.learn();
            upload.publish();
        }),
        Ok((whole, selector, None)) => {
            services.whole.begin(whole, selector.key);
            None
        }
        Err(_) => None,
    }
}
