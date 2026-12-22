//! Local-only incremental units. Only rewrite the requested state directory.
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};
fn prefix<'a>(a: &'a [OsString], i: usize) -> Option<&'static [u8]> {
    let b = a[i].as_bytes();
    if i > 0 && (a[i - 1] == "-C" || a[i - 1] == "--codegen") && b.starts_with(b"incremental=") {
        Some(b"incremental=")
    } else if b.starts_with(b"-Cincremental=") {
        Some(b"-Cincremental=")
    } else if b.starts_with(b"--codegen=incremental=") {
        Some(b"--codegen=incremental=")
    } else {
        None
    }
}
pub fn requested(a: &[OsString]) -> bool {
    (0..a.len()).any(|i| prefix(a, i).is_some())
}
fn private(p: &Path) -> Result<()> {
    let m = p.symlink_metadata()?;
    ensure!(
        m.is_dir()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
            && p.canonicalize()? == p,
        "incremental directory must be canonical, private, and owned by the build user"
    );
    Ok(())
}
/// Only explicit runner jobs get state. Never rewrite a workspace-wrapper command.
/// Use absolute RUSTC on the runner so a PATH change cannot select another tool.
pub fn enabled(tool: &OsStr) -> bool {
    env::var_os("KIRI_INCREMENTAL_ROOT").is_some_and(|p| !p.is_empty())
        && env::var_os("CARGO_MANIFEST_DIR").is_some()
        && Path::new(tool).is_absolute()
        && env::var_os("RUSTC").as_deref() == Some(tool)
        && env::var_os("RUSTC_WORKSPACE_WRAPPER").is_none_or(|v| v.is_empty())
}
/// Keep the lock alive through exec. Every fallible state operation happens
/// before any compiler launch, allowing the original argv to be used on failure.
pub fn prepare(tool: &OsStr, a: &[OsString]) -> Result<(Command, File, Blob)> {
    let root = PathBuf::from(env::var_os("KIRI_INCREMENTAL_ROOT").context("incremental root")?);
    private(&root)?;
    let mut v = a.to_vec();
    let mut it = (0..v.len()).filter_map(|i| prefix(&v, i).map(|p| (i, p)));
    let (i, pre) = it.next().context("incremental option")?;
    ensure!(
        it.next().is_none() && v[i].as_bytes().len() > pre.len(),
        "ambiguous incremental option"
    );
    v[i] = OsString::from_vec(pre.to_vec());
    let cwd = env::current_dir()?;
    let manifest = env::var_os("CARGO_MANIFEST_DIR").context("Cargo invocation required")?;
    let envs = [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "RUSTC_BOOTSTRAP",
        "RUSTC_WORKSPACE_WRAPPER",
        "LD_LIBRARY_PATH",
    ]
    .map(|k| (k, env::var_os(k)));
    // The complete argv binds source *path*, role, target triple, cfg/features,
    // metadata, profile, CGUs, linker, output layout and ordered externs, but not
    // edited source or dependency bytes: rustc owns incremental invalidation.
    let canonical = Path::new(tool).canonicalize()?;
    let key = Blob::of(&(
        "kiri/incremental-local/1",
        &cwd,
        manifest,
        tool,
        &canonical,
        Blob::read(File::open(&canonical)?)?,
        &envs,
        &v,
    ))?;
    let dir = root.join(&key.hash);
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    };
    private(&dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(".kiri.lock"))?;
    let m = lock.metadata()?;
    ensure!(m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0);
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    let mut b = pre.to_vec();
    b.extend(dir.as_os_str().as_bytes());
    v[i] = OsString::from_vec(b);
    let fd = lock.as_raw_fd();
    let mut cmd = Command::new(tool);
    cmd.args(v);
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((cmd, lock, key))
}
