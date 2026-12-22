//! Build-lifetime digest memo for nominated installed tools. No project inputs.
use super::owner::{addr, parent, peer, same_worker};
use anyhow::{ensure, Result};
use cargo_kiri::Blob;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
pub(super) type Stamp = (u64, u64, u64, u32, i64, i64, i64, i64);
pub(super) fn stamp(m: &fs::Metadata) -> Stamp {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec(),
    )
}
type Key = (PathBuf, Stamp);
type Cell = Arc<OnceLock<Option<(File, Blob)>>>;
#[derive(Default)]
pub(super) struct Cache {
    map: Mutex<BTreeMap<Key, Cell>>,
    sdk: Option<PathBuf>,
}
impl Cache {
    pub(super) fn new() -> Self {
        Self {
            sdk: std::env::var_os("RUSTC")
                .and_then(|p| fs::canonicalize(p).ok())
                .and_then(|p| p.parent()?.parent().map(Path::to_owned)),
            ..Default::default()
        }
    }
    fn allowed(&self, p: &Path) -> bool {
        self.sdk.as_ref().is_some_and(|r| {
            r.parent().is_some() && (p.starts_with(r.join("bin")) || p.starts_with(r.join("lib")))
        }) || ["/usr/bin", "/usr/lib", "/usr/lib64", "/usr/libexec"]
            .iter()
            .any(|r| p.starts_with(r))
    }
    fn get(&self, key: &Key) -> Result<Option<Blob>> {
        let (p, s) = key;
        if !self.allowed(p) {
            return Ok(None);
        }
        ensure!(p.canonicalize()? == *p && stamp(&fs::symlink_metadata(p)?) == *s);
        let cell = {
            let mut map = self.map.lock().map_err(|_| anyhow::anyhow!("memo lock"))?;
            if map.len() >= 1024 && !map.contains_key(key) {
                return Ok(None);
            }
            map.entry(key.clone()).or_default().clone()
        };
        let item = cell.get_or_init(|| {
            (|| -> Result<_> {
                let f = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                    .open(p)?;
                ensure!(f.metadata()?.is_file() && stamp(&f.metadata()?) == *s);
                let b = Blob::read(&f)?;
                ensure!(
                    b.size == s.2 && stamp(&f.metadata()?) == *s && stamp(&fs::metadata(p)?) == *s
                );
                Ok((f, b))
            })()
            .ok()
        });
        let Some((f, b)) = item else { return Ok(None) };
        ensure!(
            stamp(&f.metadata()?) == *s
                && p.canonicalize()? == *p
                && stamp(&fs::metadata(p)?) == *s
        );
        Ok(Some(b.clone()))
    }
    pub(super) fn serve(&self, mut s: UnixStream) -> Result<()> {
        let mut buf = Vec::new();
        (&mut s).take(2 << 20).read_to_end(&mut buf)?;
        ensure!(buf.len() < 2 << 20);
        let keys: Vec<Key> = serde_json::from_slice(&buf)?;
        ensure!(keys.len() <= 4096);
        let v = keys
            .iter()
            .map(|k| self.get(k))
            .collect::<Result<Vec<_>>>()?;
        serde_json::to_writer(&mut s, &v)?;
        Ok(())
    }
}
pub(super) fn request(keys: &[Key]) -> Result<Vec<Option<Blob>>> {
    let _tim = crate::worker::clock::span("digest_rpc");
    let owner = parent(unsafe { libc::getppid() } as u32)?;
    let mut s = UnixStream::connect_addr(&addr(owner)?)?;
    let cred = peer(&s)?;
    ensure!(
        cred.pid == owner as i32 && cred.uid == unsafe { libc::geteuid() } && same_worker(owner)?
    );
    s.write_all(b"D")?;
    serde_json::to_writer(&mut s, keys)?;
    s.shutdown(Shutdown::Write)?;
    let v: Vec<Option<Blob>> = serde_json::from_reader(s.take(2 << 20))?;
    ensure!(v.len() == keys.len());
    for ((_, st), b) in keys.iter().zip(&v) {
        if let Some(b) = b {
            b.validate()?;
            ensure!(b.size == st.2)
        }
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_owner_same_mtime_edit_and_replace() -> Result<()> {
        let d = tempfile::tempdir()?;
        let bin = d.path().join("bin");
        fs::create_dir(&bin)?;
        let p = bin.join("tool");
        fs::write(&p, b"abcd")?;
        let m = fs::metadata(&p)?.modified()?;
        let c = Cache {
            sdk: Some(d.path().into()),
            ..Cache::default()
        };
        let key = || -> Result<Key> { Ok((p.clone(), stamp(&fs::metadata(&p)?))) };
        let k0 = key()?;
        std::thread::scope(|sc| {
            for _ in 0..4 {
                sc.spawn(|| assert_eq!(c.get(&k0).unwrap().unwrap(), Blob::bytes(b"abcd")));
            }
        });
        assert_eq!(c.map.lock().unwrap().len(), 1);
        fs::write(&p, b"ABCD")?;
        File::open(&p)?.set_modified(m)?;
        let k1 = key()?;
        assert_eq!(k0.1 .1, k1.1 .1);
        assert_eq!(k0.1 .6, k1.1 .6);
        assert_eq!(k0.1 .7, k1.1 .7);
        assert!(c.get(&k0).is_err());
        assert_eq!(c.get(&k1)?.unwrap(), Blob::bytes(b"ABCD"));
        let q = bin.join("other");
        fs::write(&q, b"efgh")?;
        File::open(&q)?.set_modified(m)?;
        fs::rename(q, &p)?;
        let k2 = key()?;
        assert_ne!(k1.1 .1, k2.1 .1);
        assert!(c.get(&k1).is_err());
        assert_eq!(c.get(&k2)?.unwrap(), Blob::bytes(b"efgh"));
        Ok(())
    }
}
