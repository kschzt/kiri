//! Build-owned memo of discovery observations; never a product resolver.
use super::{Manifest, Profile};
use crate::worker::owner::{addr, parent, peer, same_worker};
use anyhow::{ensure, Context, Result};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
#[derive(serde::Serialize, serde::Deserialize)]
struct ContextKey {
    p: Profile,
    cwd: PathBuf,
    vars: BTreeMap<OsString, OsString>,
}
thread_local! {static CTX:RefCell<Option<(PathBuf,BTreeMap<OsString,OsString>)>>=const { RefCell::new(None) };static EXTRA:RefCell<BTreeSet<PathBuf>>=const { RefCell::new(BTreeSet::new()) };}
pub(super) fn cmd(p: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(p);
    CTX.with(|x| {
        if let Some((cwd, vars)) = &*x.borrow() {
            c.current_dir(cwd).env_clear().envs(vars);
        }
    });
    c
}
pub(super) fn watch(p: PathBuf) {
    EXTRA.with(|x| {
        x.borrow_mut().insert(p);
    });
}
fn vars() -> BTreeMap<OsString, OsString> {
    env::vars_os()
        .filter(|(k, _)| {
            let s = k.to_string_lossy();
            !s.starts_with("CARGO_")
                && !s.starts_with("KIRI_")
                && !matches!(
                    s.as_ref(),
                    "OUT_DIR" | "NUM_JOBS" | "OPT_LEVEL" | "PROFILE" | "DEBUG"
                )
        })
        .collect()
}
type Stamp = (PathBuf, u64, u64, u64, u32, i64, i64, i64, i64);
fn state(p: &Path) -> Result<Option<Stamp>> {
    match fs::metadata(p) {
        Ok(m) => Ok(Some((
            p.canonicalize()?,
            m.dev(),
            m.ino(),
            m.len(),
            m.mode(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            );
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}
thread_local! {static LAST:RefCell<Option<Entry>>=const{RefCell::new(None)};}
pub(crate) fn last() -> Option<Entry> {
    LAST.with(|x| x.borrow().clone())
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Entry {
    pub(crate) manifest: Manifest,
    paths: BTreeMap<PathBuf, Option<Stamp>>,
}
impl Entry {
    pub(crate) fn current(&self) -> bool {
        self.paths
            .iter()
            .all(|(p, s)| state(p).is_ok_and(|v| v == *s))
    }
}
type Slot = Arc<Mutex<Option<Entry>>>;
#[derive(Default)]
pub(crate) struct Cache {
    entries: Mutex<BTreeMap<Vec<u8>, Slot>>,
}
const LIMIT: u64 = 2 << 20;
fn send<T: serde::Serialize>(s: &mut UnixStream, v: &T) -> Result<()> {
    let b = serde_json::to_vec(v)?;
    ensure!(b.len() as u64 <= LIMIT);
    s.write_all(&(b.len() as u64).to_le_bytes())?;
    s.write_all(&b)?;
    Ok(())
}
fn recv<T: serde::de::DeserializeOwned>(s: &mut UnixStream) -> Result<T> {
    let mut n = [0; 8];
    s.read_exact(&mut n)?;
    let n = u64::from_le_bytes(n);
    ensure!(n <= LIMIT);
    let mut b = vec![0; n as usize];
    s.read_exact(&mut b)?;
    Ok(serde_json::from_slice(&b)?)
}
impl Cache {
    pub(crate) fn serve(&self, mut s: UnixStream) -> Result<()> {
        let key: String = recv(&mut s)?;
        ensure!(key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()));
        let cell = {
            let mut es = self.entries.lock().unwrap();
            ensure!(es.len() < 256 || es.contains_key(key.as_bytes()));
            es.entry(key.into_bytes()).or_default().clone()
        };
        let mut slot = cell.lock().unwrap();
        if let Some(e) = slot.as_ref().filter(|e| e.current()) {
            send(&mut s, &Some(e))?;
            return Ok(());
        }
        send(&mut s, &None::<Entry>)?;
        // Discovery runs a dozen tools; a client that dies closes the socket.
        s.set_read_timeout(Some(std::time::Duration::from_secs(60)))?;
        let e: Entry = recv(&mut s)?;
        ensure!(e.paths.len() <= 16384 && e.current());
        *slot = Some(e);
        send(&mut s, &true)
    }
}
pub(super) fn get(p: &Profile) -> Result<(Manifest, bool)> {
    let pid = parent(unsafe { libc::getppid() } as u32)?;
    let mut s = UnixStream::connect_addr(&addr(pid)?)?;
    let c = peer(&s)?;
    ensure!(c.pid == pid as i32 && c.uid == unsafe { libc::geteuid() } && same_worker(pid)?);
    s.write_all(b"M")?;
    let ctx = ContextKey {
        p: p.clone(),
        cwd: env::current_dir()?,
        vars: vars(),
    };
    let key = cargo_kiri::Blob::of(&(&ctx.p, &ctx.cwd, ctx.vars.iter().collect::<Vec<_>>()))?;
    send(&mut s, &key.hash)?;
    LAST.with(|x| *x.borrow_mut() = None);
    if let Some(e) = recv::<Option<Entry>>(&mut s)? {
        LAST.with(|x| *x.borrow_mut() = Some(e.clone()));
        return Ok((e.manifest, true));
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CTX.with(|x| *x.borrow_mut() = None)
        }
    }
    let _reset = Reset;
    CTX.with(|x| *x.borrow_mut() = Some((ctx.cwd.clone(), ctx.vars.clone())));
    EXTRA.with(|x| x.borrow_mut().clear());
    let m = Manifest::uncached(p)?;
    let mut paths = EXTRA.with(|x| x.borrow().clone());
    paths.extend(
        m.sdk
            .iter()
            .chain(&m.drivers)
            .chain(&m.runtime)
            .chain(&m.negatives)
            .cloned(),
    );
    paths.extend([m.compiler.clone(), m.selected_ld.clone(), m.loader.clone()]);
    for n in ["readelf", "dpkg-query"] {
        let mut found = false;
        for d in env::split_paths(ctx.vars.get(std::ffi::OsStr::new("PATH")).context("PATH")?) {
            ensure!(d.is_absolute());
            let p = d.join(n);
            paths.insert(p.clone());
            if p.is_file() {
                found = true;
                break;
            }
        }
        ensure!(found)
    }
    let paths = paths
        .into_iter()
        .map(|p| Ok((p.clone(), state(&p)?)))
        .collect::<Result<_>>()?;
    let e = Entry { manifest: m, paths };
    ensure!(e
        .manifest
        .negatives
        .iter()
        .all(|p| e.paths.get(p) == Some(&None)));
    send(&mut s, &e)?;
    ensure!(recv::<bool>(&mut s)?);
    LAST.with(|x| *x.borrow_mut() = Some(e.clone()));
    Ok((e.manifest, false))
}
