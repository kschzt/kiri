//! The local and the shared store: which there are, and one entry in either.
use super::{services::Marks, stage::Stage};
use crate::{remote::Remote, Blob};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    future::Future,
    io,
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

pub const LOOKUP: Duration = Duration::from_secs(3);
pub const TRANSFER: Duration = Duration::from_secs(300);
/// What a command wrote to stdout and stderr.
pub type Streams = (Vec<u8>, Vec<u8>);

/// The configured stores.
pub struct Stores {
    tiers: Vec<Tier>,
    marks: Marks,
}
pub struct Tier {
    pub name: &'static str,
    url: String,
    instance: String,
}
impl Stores {
    pub fn from_env(marks: Marks) -> Self {
        let set = |k| env::var(k).ok().filter(|v| !v.is_empty());
        let local = set("KIRI_LOCAL_STORE").map(|d| ("local", format!("file://{d}")));
        let shared = set("KIRI_STORE_URL").map(|u| ("shared", u));
        let tiers = [local, shared].into_iter().flatten();
        Self {
            tiers: tiers
                .map(|(name, url)| Tier {
                    name,
                    url,
                    instance: set("KIRI_STORE_INSTANCE").unwrap_or_default(),
                })
                .collect(),
            marks,
        }
    }
    /// Those that have not failed to answer during this Cargo run, the nearest first.
    pub fn tiers(&self) -> Vec<&Tier> {
        let down = |t: &&Tier| self.marks.is_set(&format!("down-{}", t.name));
        self.tiers.iter().filter(|t| !down(t)).collect()
    }
    /// Wait until fewer than eight uploads run. Test programs can take longer to upload
    /// than to compile, and would otherwise pile up and slow the build down.
    pub fn turn(&self, key: &Blob) -> Option<File> {
        let slot = format!("upload.{}", key.hash.as_bytes()[0] % 8);
        let f = File::create(self.marks.dir()?.join(slot)).ok()?;
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        Some(f)
    }
    /// The rest of this Cargo run skips a store that did not answer.
    pub fn failed(&self, tier: &Tier, e: &anyhow::Error) {
        if e.is::<Unreachable>() {
            self.marks.set(&format!("down-{}", tier.name));
        }
    }
}
impl Tier {
    pub async fn open(&self) -> Result<Store> {
        within(LOOKUP, Store::new(&self.url, &self.instance))
            .await
            .context(Unreachable)
    }
}
/// A store that does not answer, as opposed to one damaged entry.
#[derive(Debug)]
struct Unreachable;
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no answer")
    }
}
pub async fn within<T>(limit: Duration, f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, f).await.context(Unreachable)?
}
/// A runtime for one exchange: no thread of it may be left when the process forks.
pub fn block_on<T>(f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(f)
}

/// The format of an entry. Change it together with `Record`.
const FORMAT: &str = "kiri/isolated-reported-dso-compiler-files/1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: String,
    action: Blob,
    stdout: Blob,
    stderr: Blob,
    files: Vec<Member>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    name: String,
    mode: u32,
    contents: Blob,
}
/// Entries lead from a key to the digest of a `Record`; objects are named by digest.
pub enum Store {
    Directory(PathBuf),
    Remote(Box<Remote>),
}
impl Store {
    async fn new(url: &str, instance: &str) -> Result<Self> {
        let Some(dir) = url.strip_prefix("file://").map(PathBuf::from) else {
            let r = Remote::connect(url, instance, true).await?;
            return Ok(Self::Remote(Box::new(r)));
        };
        for n in ["objects", "entries"] {
            fs::create_dir_all(dir.join(n))?;
        }
        Ok(Self::Directory(dir))
    }
    async fn lookup(&self, entry: &Blob) -> Result<Option<Blob>> {
        match self {
            Self::Directory(d) => match fs::read(d.join("entries").join(name(entry))) {
                Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::Remote(r) => r.lookup(entry).await,
        }
    }
    /// Copy objects into `dir` and check their contents.
    async fn fetch(&self, objects: BTreeSet<&Blob>, dir: &Path) -> Result<()> {
        let files: BTreeMap<_, _> = objects
            .into_iter()
            .map(|b| Ok((b.clone(), dir.join(name(b.validate().map(|()| b)?)))))
            .collect::<Result<_>>()?;
        match self {
            Self::Directory(d) => {
                for (b, f) in &files {
                    fs::copy(d.join("objects").join(name(b)), f)?;
                }
            }
            Self::Remote(r) => r.fetch(&files).await?,
        }
        for (b, f) in &files {
            ensure!(holds(f, b), "corrupt object");
        }
        Ok(())
    }
    /// Put the files stored under `key` into `dir`, all of them or, on error, some.
    pub async fn restore(
        &self,
        key: &Blob,
        names: &[String],
        dir: &Path,
    ) -> Result<Option<Streams>> {
        let entry = entry(key)?;
        let Some(manifest) = self.lookup(&entry).await? else {
            return Ok(None);
        };
        let objects = tempfile::tempdir_in(dir)?;
        let at = |b: &Blob| objects.path().join(name(b));
        self.fetch([&manifest].into(), objects.path()).await?;
        let r: Record = serde_json::from_slice(&fs::read(at(&manifest))?)?;
        ensure!(
            r.action == entry
                && r.format == FORMAT
                && r.files.iter().map(|f| &f.name).eq(names.iter()),
            "not the expected entry"
        );
        let mut wanted: BTreeSet<_> = r.files.iter().map(|f| &f.contents).collect();
        wanted.extend([&r.stdout, &r.stderr]);
        self.fetch(wanted, objects.path()).await?;
        for f in &r.files {
            // Separate files, also where the contents agree.
            let p = dir.join(&f.name);
            fs::copy(at(&f.contents), &p)?;
            fs::set_permissions(&p, PermissionsExt::from_mode(f.mode))?;
        }
        Ok(Some((fs::read(at(&r.stdout))?, fs::read(at(&r.stderr))?)))
    }
    /// Store the files `names` of `stage` under `key`. The entry is written last.
    pub async fn publish(
        &self,
        key: &Blob,
        names: &[String],
        stage: &Stage,
        streams: &Streams,
    ) -> Result<()> {
        let entry = entry(key)?;
        let copies = tempfile::tempdir()?;
        let mut objects = BTreeMap::new();
        let mut files = Vec::new();
        for n in names {
            let (contents, mode) = stage.describe(n)?;
            files.push(Member {
                name: n.clone(),
                mode,
                contents: contents.clone(),
            });
            objects.insert(contents, stage.source(n));
        }
        let mut add = |bytes: &[u8]| -> Result<Blob> {
            let b = Blob::bytes(bytes);
            let f = copies.path().join(name(&b));
            fs::write(&f, bytes)?;
            objects.insert(b.clone(), f);
            Ok(b)
        };
        let record = Record {
            format: FORMAT.into(),
            action: entry.clone(),
            stdout: add(&streams.0)?,
            stderr: add(&streams.1)?,
            files,
        };
        let manifest = add(&sorted(&record)?)?;
        match self {
            Self::Directory(d) => {
                let place = |kind: &str, n: String, from: &mut dyn io::Read| -> Result<()> {
                    // Atomic, and the last writer wins. Contents are checked when
                    // read, so an entry damaged by a crash is made again.
                    let mut f = tempfile::NamedTempFile::new_in(d.join(kind))?;
                    io::copy(from, &mut f)?;
                    f.persist(d.join(kind).join(n))?;
                    Ok(())
                };
                for (b, f) in objects {
                    if !holds(&d.join("objects").join(name(&b)), &b) {
                        place("objects", name(&b), &mut File::open(f)?)?;
                    }
                }
                place("entries", name(&entry), &mut &sorted(&manifest)?[..])
            }
            Self::Remote(r) => {
                r.publish_files(&entry, &manifest, objects, copies.path())
                    .await
            }
        }
    }
}
fn entry(key: &Blob) -> Result<Blob> {
    Ok(Blob::bytes(&sorted(&(FORMAT, &key.hash))?))
}
fn name(b: &Blob) -> String {
    format!("{}-{}", b.hash, b.size)
}
fn holds(p: &Path, b: &Blob) -> bool {
    fs::metadata(p).is_ok_and(|m| m.len() == b.size)
        && File::open(p).is_ok_and(|f| Blob::read(f).is_ok_and(|x| x == *b))
}
/// JSON with sorted object keys, which every version writes alike.
fn sorted(v: &impl Serialize) -> Result<Vec<u8>> {
    let mut j = serde_json::to_value(v)?;
    j.sort_all_objects();
    Ok(serde_json::to_vec(&j)?)
}
