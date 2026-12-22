//! Build-owned content identity. The optional protocol describes TWO complete
//! sealed volumes; a directory timestamp or caller-supplied digest is not a proof.
//! This component does not establish that the caller listed all external reads.
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        linux::net::SocketAddrExt,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{SocketAddr, UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Serialize, Deserialize)]
struct Volume {
    root: PathBuf,
    dev: u64,
    ino: u64,
    mount_id: u64,
    image: Blob,
}
#[derive(Clone, Serialize, Deserialize)]
struct View {
    sdk: Volume,
    runtime: Volume,
    ns: u64,
}
enum Guard {
    Sealed(View, PathBuf, Vec<PathBuf>),
    Mutable(Mutable),
    #[cfg(test)]
    Mechanics,
}
#[derive(Serialize)]
pub(super) struct Identity(Blob, #[serde(skip)] Guard);
impl Identity {
    pub(super) fn digest(&self) -> Result<&Blob> {
        match &self.1 {
            Guard::Sealed(view, compiler, runtime) => ensure!(
                component(view, compiler, runtime)? == self.0,
                "tool/runtime view changed"
            ),
            Guard::Mutable(m) => ensure!(m.check()? == self.0, "mutable tool/runtime changed"),
            #[cfg(test)]
            Guard::Mechanics => (),
        };
        Ok(&self.0)
    }
    #[cfg(test)]
    pub(super) fn mechanics_only() -> Self {
        Self(
            Blob::bytes(b"test-only/not-a-runtime-proof"),
            Guard::Mechanics,
        )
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
    Ok(Identity(state.check()?, Guard::Mutable(state)))
}
fn dup(fd: i32) -> Result<File> {
    ensure!(fd > 2);
    let n = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    ensure!(n >= 0);
    Ok(unsafe { File::from_raw_fd(n) })
}
fn ns() -> Result<u64> {
    Ok(fs::metadata("/proc/self/ns/mnt")?.ino())
}
// Check the dedicated filesystem root, device, mount options and mounted
// subtree, just as in the original sealed-SDK verifier. Reject obscured roots.
fn mounted(root: &Path) -> Result<(u64, u64, u64)> {
    ensure!(root.is_absolute() && root.canonicalize()? == root);
    let st = root.metadata()?;
    ensure!(st.is_dir());
    let dev = st.dev();
    let number = format!("{}:{}", libc::major(dev), libc::minor(dev));
    let mut id = None;
    for line in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        let f: Vec<_> = line.split_whitespace().collect();
        ensure!(f.len() >= 10);
        let raw = f[4]
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        let p = Path::new(&raw);
        if p == root {
            ensure!(
                id.is_none()
                    && f[2] == number
                    && f[3] == "/"
                    && f[5].split(',').any(|v| v == "ro")
                    && (line.contains(" - ext4 ") || line.contains(" - squashfs "))
            );
            id = Some(f[0].parse()?);
        } else {
            ensure!(!p.starts_with(root), "submount masks verified volume");
        }
    }
    Ok((dev, st.ino(), id.context("not a dedicated mount")?))
}
fn volume(root: PathBuf, loop_fd: i32, image_fd: i32) -> Result<(Volume, File, File)> {
    let (dev, ino, mount_id) = mounted(&root)?;
    let device = dup(loop_fd)?;
    let image = dup(image_fd)?;
    let m = image.metadata()?;
    ensure!(m.is_file() && m.len() > 0 && m.len() <= 16u64 << 30);
    let seals = unsafe { libc::fcntl(image.as_raw_fd(), libc::F_GET_SEALS) };
    ensure!(seals >= 0 && seals & 15 == 15, "image is not sealed");
    let dm = device.metadata()?;
    ensure!(dm.file_type().is_block_device() && dm.rdev() == dev);
    let mut info = [0u64; 29];
    ensure!(unsafe { libc::ioctl(device.as_raw_fd(), 0x4c05, info.as_mut_ptr()) } == 0);
    let flags =
        unsafe { std::ptr::read_unaligned(info.as_ptr().cast::<u8>().add(52).cast::<u32>()) };
    ensure!(
        flags & 1 != 0 && info[0] == m.dev() && info[1] == m.ino() && info[3] == 0 && info[4] == 0,
        "wrong backing image"
    );
    // Independent open-file description: never hash from an inherited offset.
    let content = File::open(format!("/proc/self/fd/{}", image.as_raw_fd()))?;
    let hash = Blob::read(content)?;
    ensure!(hash.size == m.len() && mounted(&root)? == (dev, ino, mount_id));
    Ok((
        Volume {
            root,
            dev,
            ino,
            mount_id,
            image: hash,
        },
        device,
        image,
    ))
}
fn addr(pid: u32) -> Result<SocketAddr> {
    Ok(SocketAddr::from_abstract_name(format!(
        "kiri.sdk.runtime.v1.{pid}"
    ))?)
}
fn peer(s: &UnixStream) -> Result<libc::ucred> {
    let mut c: libc::ucred = unsafe { std::mem::zeroed() };
    let mut n = std::mem::size_of_val(&c) as libc::socklen_t;
    ensure!(
        unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut c as *mut libc::ucred).cast(),
                &mut n,
            )
        } == 0
    );
    Ok(c)
}
fn owner() -> Result<u32> {
    let p = unsafe { libc::getppid() };
    let s = fs::read_to_string(format!("/proc/{p}/status"))?;
    Ok(s.lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .context("parent")?
        .trim()
        .parse()?)
}
fn relative(vol: &Volume, p: &Path) -> Result<PathBuf> {
    let canon = p.canonicalize()?;
    ensure!(canon.is_file() && canon.metadata()?.dev() == vol.dev);
    let rel = canon.strip_prefix(&vol.root)?;
    ensure!(!rel.as_os_str().is_empty());
    Ok(rel.into())
}
/// Caller must supply the actual compiler and selected runtime files, and
/// independently bind their resolution/closure and invocation path semantics.
pub(super) fn current(compiler: &Path, runtime_files: &[PathBuf]) -> Result<Identity> {
    let pid = owner()?;
    let socket = UnixStream::connect_addr(&addr(pid)?)?;
    let c = peer(&socket)?;
    ensure!(c.pid == pid as i32 && c.uid == unsafe { libc::geteuid() });
    let me = fs::metadata("/proc/self/exe")?;
    let they = fs::metadata(format!("/proc/{pid}/exe"))?;
    ensure!((me.dev(), me.ino()) == (they.dev(), they.ino()));
    let mut bytes = Vec::new();
    socket.take(65537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536);
    let view: View = serde_json::from_slice(&bytes)?;
    let digest = component(&view, compiler, runtime_files)?;
    Ok(Identity(
        digest,
        Guard::Sealed(view, compiler.into(), runtime_files.into()),
    ))
}
fn component(view: &View, compiler: &Path, runtime_files: &[PathBuf]) -> Result<Blob> {
    ensure!(view.ns == ns()? && !runtime_files.is_empty());
    for v in [&view.sdk, &view.runtime] {
        ensure!(mounted(&v.root)? == (v.dev, v.ino, v.mount_id));
        v.image.validate()?;
    }
    let compiler = relative(&view.sdk, compiler)?;
    let files = runtime_files
        .iter()
        .map(|p| relative(&view.runtime, p))
        .collect::<Result<Vec<_>>>()?;
    Blob::of(&(
        "kiri/verified-tools-and-runtime/1",
        &view.sdk.image,
        &view.runtime.image,
        compiler,
        files,
        std::env::consts::ARCH,
        fs::read_to_string("/proc/sys/kernel/osrelease")?,
        unsafe { libc::getauxval(libc::AT_HWCAP) },
        unsafe { libc::getauxval(libc::AT_HWCAP2) },
    ))
}
const VARS: [&str; 6] = [
    "KIRI_BUILD_SDK_VOLUME",
    "KIRI_BUILD_LOOP_FD",
    "KIRI_BUILD_IMAGE_FD",
    "KIRI_BUILD_RUNTIME_VOLUME",
    "KIRI_BUILD_RUNTIME_LOOP_FD",
    "KIRI_BUILD_RUNTIME_IMAGE_FD",
];
pub(super) fn launch(cargo: &OsStr, args: &[OsString]) -> Result<Option<i32>> {
    if VARS.iter().all(|v| env::var_os(v).is_none()) {
        return Ok(None);
    }
    let fd = |i: usize| -> Result<i32> { Ok(env::var(VARS[i])?.parse()?) };
    let prepared = (|| -> Result<_> {
        let (a, b, c, d) = (fd(1)?, fd(2)?, fd(4)?, fd(5)?);
        let (sdk, _sd, _si) = volume(env::var_os(VARS[0]).context("SDK root")?.into(), a, b)?;
        let (runtime, _rd, _ri) =
            volume(env::var_os(VARS[3]).context("runtime root")?.into(), c, d)?;
        Ok((
            View {
                sdk,
                runtime,
                ns: ns()?,
            },
            [_sd, _si, _rd, _ri],
            [a, b, c, d],
        ))
    })();
    let Ok((view, _pins, fds)) = prepared else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(&view)?;
    let addr = addr(std::process::id())?;
    let l = UnixListener::bind_addr(&addr)?;
    let stop = AtomicBool::new(false);
    // No env digest input or new Cargo flags. Loop/image descriptors are not tool inputs.
    let mut cmd = Command::new(cargo);
    cmd.args(args);
    for v in VARS {
        cmd.env_remove(v);
    }
    for f in fds {
        ensure!(unsafe { libc::fcntl(f, libc::F_SETFD, libc::FD_CLOEXEC) } == 0);
    }
    let status = std::thread::scope(|scope| {
        let done = &stop;
        scope.spawn(move || {
            for s in l.incoming() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(mut s) = s {
                    if peer(&s).is_ok_and(|v| v.uid == unsafe { libc::geteuid() }) {
                        let _ = s.write_all(&bytes);
                    }
                }
            }
        });
        let r = cmd.status();
        stop.store(true, Ordering::Release);
        let _ = UnixStream::connect_addr(&addr);
        r
    })?;
    if let Some(sig) = status.signal() {
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
    Ok(Some(status.code().unwrap_or(1)))
}

#[cfg(test)]
mod controls {
    use super::*;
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
    #[test]
    #[ignore = "requires private sealed SDK/runtime mounts"]
    fn owner_pair() -> Result<()> {
        let cmd=[OsString::from("-ec"),OsString::from("\"$TEST_EXE\" --ignored --exact worker::runtime_identity::controls::unit; \"$TEST_EXE\" --ignored --exact worker::runtime_identity::controls::unit; :")];
        assert_eq!(launch(OsStr::new("/bin/sh"), &cmd)?, Some(0));
        Ok(())
    }
    #[test]
    #[ignore = "called by owner_pair"]
    fn unit() -> Result<()> {
        let c = PathBuf::from(env::var_os("TEST_COMPILER").unwrap());
        let r = PathBuf::from(env::var_os("TEST_RUNTIME").unwrap());
        let id = current(&c, &[r])?;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(env::var_os("TEST_OUTPUT").unwrap())?;
        writeln!(f, "{}", id.digest()?.hash)?;
        Ok(())
    }
}
