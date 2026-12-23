//! Build-owned content identity. The optional protocol describes TWO complete
//! sealed volumes; a directory timestamp or caller-supplied digest is not a proof.
//! This component does not establish that the caller listed all external reads.
use anyhow::{ensure, Result};
use cargo_kiri::Blob;
use serde::Serialize;
use std::{
    fs::{self, File},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Serialize)]
pub(super) struct Identity(Blob, #[serde(skip)] Mutable);
impl Identity {
    pub(super) fn digest(&self) -> Result<&Blob> {
        ensure!(self.1.check()? == self.0, "mutable tool/runtime changed");
        Ok(&self.0)
    }
}
// Ordered, per-unit selections from the resolver. None is a meaningful miss.
// This type binds the file facts, NOT the completeness of its caller's resolver.
// The resolver also owns the namespace/custody guard through consumption.
struct Pin {
    memo: Option<Blob>,
    path: PathBuf,
    resolved: PathBuf,
    fd: File,
    stamp: (u64, u64, u64, u32, i64, i64, i64, i64),
}
fn stamp(m: &fs::Metadata) -> (u64, u64, u64, u32, i64, i64, i64, i64) {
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
struct Mutable {
    sysroot: PathBuf,
    root_id: (u64, u64),
    groups: [usize; 3],
    files: Vec<Pin>,
    negatives: Vec<PathBuf>,
}
impl Mutable {
    fn check(&self) -> Result<Blob> {
        let _tim = crate::worker::clock::span("descriptor_checks");
        let m = self.sysroot.metadata()?;
        ensure!((m.dev(), m.ino()) == self.root_id && self.sysroot.canonicalize()? == self.sysroot);
        let mut rows = Vec::new();
        for pin in &self.files {
            let check = || -> Result<()> {
                ensure!(
                    stamp(&pin.fd.metadata()?) == pin.stamp
                        && stamp(&fs::metadata(&pin.path)?) == pin.stamp
                        && pin.path.canonicalize()? == pin.resolved,
                    "mutable input binding changed"
                );
                Ok(())
            };
            check()?;
            let b = match &pin.memo {
                Some(b) => b.clone(),
                None => {
                    let _t = super::clock::span("fallback_hash");
                    super::clock::bytes("tool_fallback", pin.stamp.2);
                    Blob::read(File::open(format!("/proc/self/fd/{}", pin.fd.as_raw_fd()))?)?
                }
            };
            ensure!(b.size == pin.stamp.2);
            check()?;
            rows.push((&pin.path, &pin.resolved, pin.stamp.3, b));
        }
        for pin in &self.files {
            ensure!(
                stamp(&pin.fd.metadata()?) == pin.stamp
                    && stamp(&fs::metadata(&pin.path)?) == pin.stamp
                    && pin.path.canonicalize()? == pin.resolved
            );
        }
        for n in &self.negatives {
            ensure!(
                fs::symlink_metadata(n).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "negative tool/runtime path no longer absent"
            );
        }
        Blob::of(&(
            "kiri/mutable-selected-runtime/1",
            &self.sysroot,
            self.groups,
            rows,
            &self.negatives,
            std::env::consts::ARCH,
            fs::read_to_string("/proc/sys/kernel/osrelease")?,
            unsafe { libc::getauxval(libc::AT_HWCAP) },
            unsafe { libc::getauxval(libc::AT_HWCAP2) },
        ))
    }
}
/// Reopen/rehash current bytes for every validation. No persisted digest index,
/// job-scoped directory timestamps, or loop device is used for this mode.
/// Missing selection categories cannot be replaced by an empty list.
#[derive(Debug)]
pub(super) struct MutableSelection<'a> {
    pub sysroot: &'a Path,
    pub compiler: &'a Path,
    pub sdk_files: &'a [PathBuf],
    pub linker: &'a Path,
    pub driver_tools: &'a [PathBuf],
    pub loader: &'a Path,
    pub runtime_files: &'a [PathBuf],
    pub negatives: &'a [PathBuf],
}
pub(super) fn mutable_current(s: MutableSelection<'_>) -> Result<Identity> {
    let _tim = crate::worker::clock::span("descriptor_setup");
    ensure!(
        s.sysroot.is_absolute()
            && s.sysroot.is_dir()
            && !s.sdk_files.is_empty()
            && !s.runtime_files.is_empty()
    );
    let sysroot = s.sysroot.canonicalize()?;
    let m = sysroot.metadata()?;
    ensure!(s.compiler.canonicalize()?.starts_with(&sysroot));
    for f in s.sdk_files {
        ensure!(f.canonicalize()?.starts_with(&sysroot));
    }
    let mut files = Vec::new();
    for path in std::iter::once(s.compiler)
        .chain(s.sdk_files.iter().map(PathBuf::as_path))
        .chain([s.linker])
        .chain(s.driver_tools.iter().map(PathBuf::as_path))
        .chain([s.loader])
        .chain(s.runtime_files.iter().map(PathBuf::as_path))
    {
        ensure!(path.is_absolute() && files.len() < 4096);
        let resolved = path.canonicalize()?;
        let fd = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let md = fd.metadata()?;
        ensure!(md.is_file());
        files.push(Pin {
            memo: None,
            path: path.into(),
            resolved,
            fd,
            stamp: stamp(&md),
        });
    }
    ensure!(s.negatives.len() <= 16384 && s.negatives.iter().all(|n| n.is_absolute()));
    let keys = files
        .iter()
        .map(|p| (p.resolved.clone(), p.stamp))
        .collect::<Vec<_>>();
    if let Ok(rows) = super::tool_cache::request(&keys) {
        for (p, b) in files.iter_mut().zip(rows) {
            p.memo = b;
        }
    }
    let state = Mutable {
        sysroot,
        root_id: (m.dev(), m.ino()),
        groups: [
            s.sdk_files.len(),
            s.driver_tools.len(),
            s.runtime_files.len(),
        ],
        files,
        negatives: s.negatives.into(),
    };
    Ok(Identity(state.check()?, state))
}

#[cfg(test)]
mod controls {
    use super::*;
    use std::env;
    #[test]
    fn mutable_changes_and_negative() -> Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path();
        let paths: Vec<_> = ["cc", "sdk", "ld", "loader", "dso", "missing"]
            .iter()
            .map(|n| p.join(n))
            .collect();
        for f in &paths[..5] {
            fs::write(f, b"AAAA")?;
        }
        let make = || {
            mutable_current(MutableSelection {
                sysroot: p,
                compiler: &paths[0],
                sdk_files: &paths[1..2],
                linker: &paths[2],
                driver_tools: &[],
                loader: &paths[3],
                runtime_files: &paths[4..5],
                negatives: &paths[5..],
            })
        };
        let a = make()?;
        let key = a.digest()?.clone();
        fs::write(&paths[4], b"BBBB")?;
        assert!(a.digest().is_err());
        let b = make()?;
        assert_ne!(&key, b.digest()?);
        fs::write(&paths[0], b"CCCC")?;
        assert!(b.digest().is_err());
        let c = make()?;
        fs::write(&paths[5], b"new")?;
        assert!(c.digest().is_err());
        Ok(())
    }
    #[test]
    #[ignore = "independently inventoried host paths; no publication"]
    fn mutable_selected_cost() -> Result<()> {
        let path = |k| PathBuf::from(env::var_os(k).unwrap());
        let list = |k| env::split_paths(&env::var_os(k).unwrap()).collect::<Vec<_>>();
        let (sdk, tools, libs) = (
            list("CONTROL_SDK_FILES"),
            list("CONTROL_DRIVER_TOOLS"),
            list("CONTROL_RUNTIME_FILES"),
        );
        let mut pairs = Vec::new();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let id = mutable_current(MutableSelection {
                sysroot: &path("CONTROL_SYSROOT"),
                compiler: &path("CONTROL_COMPILER"),
                sdk_files: &sdk,
                linker: &path("CONTROL_LINKER"),
                driver_tools: &tools,
                loader: &path("CONTROL_LOADER"),
                runtime_files: &libs,
                negatives: &[],
            })?;
            let a = t.elapsed();
            let u = std::time::Instant::now();
            id.digest()?;
            pairs.push((a.as_micros(), u.elapsed().as_micros()));
        }
        println!(
            "selected-runtime microseconds (capture,revalidate): {:?}",
            pairs
        );
        Ok(())
    }
}
