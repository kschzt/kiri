use anyhow::{ensure, Context, Result};
use cargo_kiri::{remote::Remote, Blob};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::{
    env, fs,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};
fn pack<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    let mut j = serde_json::to_value(v)?;
    j.sort_all_objects();
    Ok(serde_json::to_vec(&j)?)
}
const FORMAT: &str = "kiri/isolated-reported-dso-compiler-files/1";
fn name(b: &Blob) -> String {
    format!("{}-{}", b.hash, b.size)
}
fn blob_file(path: &Path, p: &Blob) -> Result<()> {
    let _tim = crate::worker::clock::span("cas_hash");
    crate::worker::clock::bytes("store_blob", p.size);
    ensure!(
        fs::symlink_metadata(path)?.is_file()
            && fs::metadata(path)?.len() == p.size
            && Blob::read(File::open(path)?)? == *p,
        "corrupt blob"
    );
    Ok(())
}
/// Several compiler processes may set up one store at the same time.
fn private_dir(p: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}
/// Entries only point at verified objects; the last writer wins.
fn put_entry(dir: &Path, n: &str, b: &[u8]) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(b)?;
    f.as_file().sync_all()?;
    f.persist(dir.join(n))?;
    Ok(())
}
fn put_once(dir: &Path, n: &str, b: &[u8]) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(b)?;
    f.as_file().sync_all()?;
    let dest = dir.join(n);
    match f.persist_noclobber(&dest) {
        Ok(_) => (),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            blob_file(&dest, &Blob::bytes(b))?
        }
        Err(e) => return Err(e.error.into()),
    };
    Ok(())
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    name: String,
    mode: u32,
    contents: Blob,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: String,
    action: Blob,
    stdout: Blob,
    stderr: Blob,
    files: Vec<Member>,
}
fn receipt(k: &str, a: &Blob, m: &Blob, r: &Record) -> Option<Value> {
    env::var_os("KIRI_NATIVE_METRICS").map(|_|json!({"key":k,"action":a,"manifest":m,"files":r.files,"stdout":r.stdout,"stderr":r.stderr}))
}
fn action(k: &str) -> Result<Blob> {
    Blob {
        hash: k.to_owned(),
        size: 0,
    }
    .validate()?;
    Ok(Blob::bytes(&pack(&(FORMAT, k))?))
}
pub(super) enum Backend {
    File(PathBuf, bool),
    Remote(Box<Remote>),
}
impl Backend {
    pub async fn new(url: &str, writer: bool) -> Result<Self> {
        if let Some(socket) = url.strip_prefix("reapi+unix://") {
            let instance = env::var("KIRI_STORE_INSTANCE").unwrap_or_default();
            let r = Remote::connect_unix(Path::new(socket), &instance, writer).await?;
            return Ok(Self::Remote(Box::new(r)));
        }
        let p = PathBuf::from(url.strip_prefix("file://").context("unsupported store")?);
        ensure!(p.is_absolute());
        if writer {
            private_dir(&p)?
        }
        if !p.exists() {
            ensure!(
                p.parent().context("missing store parent")?.canonicalize()? == p.parent().unwrap()
            );
            return Ok(Self::File(p, writer));
        }
        ensure!(p.canonicalize()? == p);
        for n in ["objects", "entries"] {
            let d = p.join(n);
            if writer {
                private_dir(&d)?
            }
        }
        Ok(Self::File(p, writer))
    }
    async fn lookup(&self, a: &Blob) -> Result<Option<Blob>> {
        match self {
            Self::File(d, _) => match fs::read(d.join("entries").join(name(a))) {
                Ok(b) => {
                    ensure!(b.len() <= 256);
                    Ok(Some(serde_json::from_slice(&b)?))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Self::Remote(r) => r.lookup(a).await,
        }
    }
    async fn fetch(&self, ps: &BTreeSet<Blob>, tmp: &Path) -> Result<()> {
        let files = ps
            .iter()
            .map(|b| (b.clone(), tmp.join(name(b))))
            .collect::<BTreeMap<_, _>>();
        match self {
            Self::File(d, _) => {
                for (b, f) in &files {
                    let src = d.join("objects").join(name(b));
                    ensure!(src.symlink_metadata()?.is_file() && src.metadata()?.len() == b.size);
                    fs::copy(src, f)?;
                }
            }
            Self::Remote(r) => r.fetch(&files).await?,
        };
        for (b, f) in files {
            blob_file(&f, &b)?
        }
        Ok(())
    }
    pub async fn restore(
        &self,
        k: &str,
        names: &[String],
        out: &Path,
        batch: bool,
        host_modes: Option<&[u32]>,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, u64, u64, Option<Value>)>> {
        self.restore_guarded(k, names, out, batch, host_modes, || Ok(()))
            .await
    }
    pub async fn restore_guarded(
        &self,
        k: &str,
        names: &[String],
        out: &Path,
        batch: bool,
        host_modes: Option<&[u32]>,
        guard: impl FnOnce() -> Result<()>,
    ) -> Result<Option<(Vec<u8>, Vec<u8>, u64, u64, Option<Value>)>> {
        let before = Instant::now();
        let _t = super::clock::span("restore_lookup_fetch");
        let a = action(k)?;
        let Some(m) = self.lookup(&a).await? else {
            return Ok(None);
        };
        m.validate()?;
        ensure!(m.size <= 1 << 20);
        let tmp = tempfile::tempdir_in(out)?;
        let d = tmp.path();
        self.fetch(&BTreeSet::from([m.clone()]), d).await?;
        let r: Record = serde_json::from_slice(&fs::read(d.join(name(&m)))?)?;
        ensure!(r.action == a && r.format == FORMAT && r.files.len() == names.len());
        let mut refs = BTreeSet::new();
        let mut total = 0;
        for (i, (f, n)) in r.files.iter().zip(names).enumerate() {
            ensure!(
                f.name == *n
                    && host_modes.map_or(matches!(f.mode, 0o644 | 0o600 | 0o700 | 0o755), |m| m
                        .get(i)
                        == Some(&f.mode))
            );
            f.contents.validate()?;
            ensure!(f.contents.size <= 512 << 20);
            total += f.contents.size;
            ensure!(total <= 1 << 30);
            refs.insert(f.contents.clone());
        }
        for b in [&r.stdout, &r.stderr] {
            b.validate()?;
            ensure!(b.size <= 1 << 20);
            refs.insert(b.clone());
        }
        refs.remove(&m);
        if batch {
            self.fetch(&refs, d).await?;
        } else {
            for b in refs {
                self.fetch(&BTreeSet::from([b]), d).await?;
            }
        }
        let transport_ns = before.elapsed().as_nanos() as u64;
        let check = Instant::now();
        let _chk = super::clock::span("verify_materialize");
        let stdout = fs::read(d.join(name(&r.stdout)))?;
        let stderr = fs::read(d.join(name(&r.stderr)))?;
        // Materialize separate files (modes and aliasing may differ even when bytes agree).
        for f in &r.files {
            let p = d.join(&f.name);
            fs::copy(d.join(name(&f.contents)), &p)?;
            fs::set_permissions(&p, PermissionsExt::from_mode(f.mode))?;
            blob_file(&p, &f.contents)?;
            ensure!(
                p.symlink_metadata()?.permissions().mode() & 0o7777 == f.mode,
                "wrong installed mode"
            );
            ensure!(out
                .join(&f.name)
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
        }
        // Never interpret link failure as a hit. Caller refuses any still-occupied slot.
        guard()?;
        let _i = super::clock::span("install");
        let mut made = Vec::new();
        for n in names {
            if let Err(e) = fs::hard_link(d.join(n), out.join(n)) {
                for m in made {
                    use std::os::unix::fs::MetadataExt;
                    let target = out.join(m);
                    ensure!(
                        target.symlink_metadata()?.ino() == d.join(m).symlink_metadata()?.ino()
                    );
                    fs::remove_file(target)?;
                }
                return Err(e.into());
            }
            made.push(n);
        }
        // Cargo target slots are disposable. Do not flush them to stable storage.
        // CAS objects and action entries have a separate durable publication path.
        Ok(Some((
            stdout,
            stderr,
            transport_ns,
            check.elapsed().as_nanos() as u64,
            receipt(k, &a, &m, &r),
        )))
    }
    pub async fn publish(
        &self,
        k: &str,
        names: &[String],
        out: &Path,
        stdout: &[u8],
        stderr: &[u8],
        host_modes: Option<&[u32]>,
    ) -> Result<Option<Value>> {
        self.publish_guarded(k, names, out, stdout, stderr, host_modes, || Ok(()))
            .await
    }
    pub async fn publish_guarded(
        &self,
        k: &str,
        names: &[String],
        out: &Path,
        stdout: &[u8],
        stderr: &[u8],
        host_modes: Option<&[u32]>,
        guard: impl FnOnce() -> Result<()>,
    ) -> Result<Option<Value>> {
        let _p = super::clock::span("store_publish");
        ensure!(stdout.len() <= 1 << 20 && stderr.len() <= 1 << 20);
        let a = action(k)?;
        let tmp = tempfile::tempdir()?;
        let d = tmp.path();
        let mut objs = BTreeMap::new();
        let mut rows = Vec::new();
        let mut total = 0;
        for (i, n) in names.iter().enumerate() {
            let p = out.join(n);
            let st = p.symlink_metadata()?;
            let mode = st.permissions().mode() & 0o7777;
            ensure!(
                st.is_file()
                    && st.len() <= 512 << 20
                    && host_modes
                        .map_or(matches!(mode, 0o644 | 0o600 | 0o700 | 0o755), |m| m.get(i)
                            == Some(&mode))
            );
            total += st.len();
            ensure!(total <= 1 << 30);
            let b = Blob::read(File::open(&p)?)?;
            let f = d.join(name(&b));
            fs::copy(&p, &f)?;
            blob_file(&f, &b)?;
            rows.push(Member {
                name: n.clone(),
                mode,
                contents: b.clone(),
            });
            objs.insert(b, f);
        }
        let mut stage = |bytes: &[u8]| -> Result<Blob> {
            let b = Blob::bytes(bytes);
            let f = d.join(name(&b));
            fs::write(&f, bytes)?;
            objs.insert(b.clone(), f);
            Ok(b)
        };
        let r = Record {
            format: FORMAT.into(),
            action: a.clone(),
            stdout: stage(stdout)?,
            stderr: stage(stderr)?,
            files: rows,
        };
        let m = stage(&pack(&r)?)?;
        guard()?;
        match self {
            Self::File(p, writer) => {
                ensure!(*writer, "reader cannot publish");
                let o = p.join("objects");
                for (b, f) in objs {
                    put_once(&o, &name(&b), &fs::read(f)?)?;
                }
                File::open(&o)?.sync_all()?;
                let idx = p.join("entries");
                put_entry(&idx, &name(&a), &pack(&m)?)?;
                File::open(idx)?.sync_all()?;
            }
            Self::Remote(r) => r.publish_files(&a, &m, objs, d).await?,
        }
        Ok(receipt(k, &a, &m, &r))
    }
}
