//! Trusted, dedicated Linux runner boundary. No secrets cross into the SDK.
mod export;
#[cfg(all(test, target_os = "linux"))]
mod tests;

use crate::Remote;
use anyhow::{ensure, Context, Result};
use cargo_kiri::{safe, Blob};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File, Permissions},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, UNIX_EPOCH},
};
use tokio::process::Command;

#[cfg(not(feature = "offline-proof"))]
const ROOT: &str = "/etc/gl-hermetic/kiri";
pub(crate) const SDK: &str = "/opt/gl-hermetic/sdk";

fn valid_scope(scope: &str) -> bool {
    scope.len() <= 255
        && scope.ends_with("/cargo-demand")
        && scope.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

#[test]
fn cache_scope_requires_a_dedicated_namespace() {
    assert!(valid_scope("example/pilot/cargo-demand"));
    for invalid in [
        "",
        "cargo-demand",
        "/cargo-demand",
        "a/../cargo-demand",
        "a//cargo-demand",
        "a/other",
    ] {
        assert!(!valid_scope(invalid));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub source: PathBuf,
    pub commit: String,
    pub epoch: u64,
    pub sdk_sha256: String,
    pub scope: String,
    #[serde(default)]
    pub generated_dirs: Vec<String>,
    #[serde(default)]
    pub commit_env: Option<String>,
    #[serde(default, deserialize_with = "crate::test_cache::declared")]
    pub test_cache: Option<crate::test_cache::TestCache>,
    pub role: String,
    #[cfg(not(feature = "offline-proof"))]
    endpoint: String,
    #[cfg(not(feature = "offline-proof"))]
    domain: String,
    pub jobs: usize,
    pub comparison: Option<Blob>,
}

#[cfg(not(feature = "offline-proof"))]
fn trusted(file: &str) -> Result<Vec<u8>> {
    cargo_kiri::auth::operator_file(Path::new(ROOT), file)
}

#[cfg(feature = "offline-proof")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineStamp {
    commit: String,
    epoch: u64,
    jobs: usize,
    #[serde(default)]
    generated_dirs: Vec<String>,
    #[serde(default)]
    commit_env: Option<String>,
    #[serde(default, deserialize_with = "crate::test_cache::declared")]
    test_cache: Option<crate::test_cache::TestCache>,
}

#[cfg(feature = "offline-proof")]
fn offline_stamp() -> Result<OfflineStamp> {
    let Some(name) = std::env::var_os("KIRI_PROOF_POLICY") else {
        return Ok(OfflineStamp {
            commit: "0".repeat(40),
            epoch: 1700000000,
            jobs: 3,
            generated_dirs: vec![],
            commit_env: None,
            test_cache: None,
        });
    };
    // Provision separately from source. Do not accept secrets, endpoints or keys.
    let path = PathBuf::from(name);
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "offline policy alias"
    );
    for node in path.ancestors() {
        let meta = node.symlink_metadata()?;
        ensure!(
            meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "untrusted offline policy"
        );
    }
    let meta = path.metadata()?;
    ensure!(
        meta.is_file() && meta.len() < 128 * 1024,
        "bad offline policy"
    );
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

impl Policy {
    pub fn load() -> Result<Self> {
        ensure!(
            cfg!(all(target_os = "linux", target_arch = "aarch64"))
                && unsafe { libc::geteuid() } != 0,
            "requires unprivileged Linux/aarch64"
        );
        #[cfg(feature = "offline-proof")]
        let stamp = offline_stamp()?;
        #[cfg(feature = "offline-proof")]
        let p = Self {
            source: std::env::var("KIRI_PROOF_SOURCE")?.into(),
            commit: stamp.commit,
            epoch: stamp.epoch,
            sdk_sha256: std::env::var("KIRI_PROOF_SDK")?,
            scope: "offline/cargo-demand".into(),
            generated_dirs: stamp.generated_dirs,
            commit_env: stamp.commit_env,
            test_cache: stamp.test_cache,
            role: std::env::var("KIRI_PROOF_ROLE")?,
            jobs: stamp.jobs,
            comparison: None,
        };
        #[cfg(not(feature = "offline-proof"))]
        ensure!(
            Path::new(ROOT).join("policy.json").try_exists()?,
            "runner policy /etc/gl-hermetic/kiri/policy.json not found"
        );
        #[cfg(not(feature = "offline-proof"))]
        let p: Self = serde_json::from_slice(&trusted("policy.json")?)?;
        ensure!(
            valid_scope(&p.scope)
                && matches!(p.role.as_str(), "writer" | "reader")
                && (1..=64).contains(&p.jobs)
                && (1..=u32::MAX as u64).contains(&p.epoch),
            "runner policy"
        );
        if let Some(key) = &p.commit_env {
            ensure!(
                key.ends_with("_SOURCE_COMMIT")
                    && key.len() <= 128
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()),
                "invalid commit variable"
            );
        }
        for dir in &p.generated_dirs {
            safe(dir)?;
            ensure!(
                !dir.split('/')
                    .any(|part| matches!(part, ".git" | ".cargo" | "target")),
                "invalid generated directory"
            );
        }
        ensure!(
            matches!(p.commit.len(), 40 | 64) && p.commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "source stamp"
        );
        Blob {
            hash: p.sdk_sha256.clone(),
            size: 0,
        }
        .validate()?;
        ensure!(
            p.source.canonicalize()? == p.source && p.source.is_dir(),
            "source path"
        );
        // The operator binds sdk_sha256 to this specific mount at provisioning.
        // Never learn a replacement pin from a result, repository, or peer.
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        let mut found = 0;
        for line in mounts.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            ensure!(
                fields.len() > 5 && !fields[4].starts_with(&format!("{SDK}/")),
                "nested SDK mount"
            );
            if fields[4] == SDK {
                ensure!(
                    fields[3] == "/"
                        && fields[5].split(',').any(|f| f == "ro")
                        && line.contains(" - squashfs "),
                    "mutable SDK"
                );
                found += 1;
            }
        }
        ensure!(found == 1, "missing immutable SDK");
        Ok(p)
    }
    pub fn writer(&self) -> bool {
        self.role == "writer"
    }
    #[cfg(feature = "offline-proof")]
    pub async fn remote(&self) -> Result<Remote> {
        Remote::private(std::env::var("KIRI_PROOF_CACHE")?.into(), self.writer())
    }
    #[cfg(not(feature = "offline-proof"))]
    pub async fn remote(&self) -> Result<Remote> {
        Remote::connect(
            &self.endpoint,
            &self.domain,
            &self.scope,
            self.writer(),
            trusted("ca.pem")?,
            trusted("client.pem")?,
            trusted("client.key")?,
        )
        .await
    }
}

pub fn stamp(path: &Path, mode: u32, epoch: u64) -> Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    File::open(path)?.set_modified(UNIX_EPOCH + Duration::from_secs(epoch))?;
    Ok(())
}

pub type Inventory = BTreeMap<String, (u32, Blob)>;

pub(crate) const NATIVE: &str = "aarch64-unknown-linux-gnu";

// Deliberately not a general cfg evaluator. Only the two reviewed predicates
// and array-valued rustflags from ripgrep have a proof here.
fn inactive_config(bytes: &[u8], host: &str, target: &str) -> bool {
    if host != NATIVE || target != NATIVE {
        return false;
    }
    let Some(table) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
    else {
        return false;
    };
    table.len() == 1
        && table
            .get("target")
            .and_then(toml::Value::as_table)
            .is_some_and(|targets| {
                !targets.is_empty()
                    && targets.iter().all(|(selector, opts)| {
                        matches!(
                            selector.as_str(),
                            r#"cfg(all(target_os = "windows", target_env = "msvc"))"#
                                | "x86_64-unknown-linux-musl"
                        ) && opts.as_table().is_some_and(|t| {
                            t.len() == 1
                                && t.get("rustflags")
                                    .and_then(toml::Value::as_array)
                                    .is_some_and(|flags| flags.iter().all(toml::Value::is_str))
                        })
                    })
            })
}

fn config_bytes(dir: &Path) -> Result<Vec<u8>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    // Pin the directory descriptor before checking entries or opening the file.
    let fd = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    let before = fd.metadata()?;
    let pinned = export::pinned(&fd);
    let mut entries = fs::read_dir(&pinned)?;
    ensure!(
        entries
            .next()
            .transpose()?
            .is_some_and(|e| e.file_name() == "config.toml")
            && entries.next().is_none(),
        "expected only root .cargo/config.toml"
    );
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(pinned.join("config.toml"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= 65536,
        "unsupported root Cargo config"
    );
    let mut bytes = vec![];
    (&mut file).take(65537).read_to_end(&mut bytes)?;
    export::unchanged(&meta, &file.metadata()?)?;
    export::unchanged(&before, &fd.metadata()?)?;
    ensure!(
        bytes.len() as u64 == meta.len(),
        "changed root Cargo config"
    );
    Ok(bytes)
}

pub async fn snapshot(
    p: &Policy,
    work: &Path,
    request: &crate::cargo::Request,
) -> Result<Inventory> {
    ensure!(!work.starts_with(&p.source), "scratch inside source");
    let root = work.join("src");
    for name in [
        "src",
        "target",
        "pilot",
        "tmp",
        "tmp/home",
        "tmp/cargo",
        "tmp/trace",
    ] {
        fs::create_dir(work.join(name))?;
    }
    let mut inventory = Inventory::new();
    let source = export::directory(&p.source)?;
    let mut pending = vec![(PathBuf::new(), source.metadata()?)];
    let mut link = None;
    let mut dirs = vec![root.clone()];
    let mut size = 0u64;
    while let Some((relative, seen)) = pending.pop() {
        let parent = export::descend(&source, &relative)?;
        export::unchanged(&seen, &parent.metadata()?)?;
        for entry in fs::read_dir(export::pinned(&parent))? {
            let entry = entry?;
            let path = entry.path();
            let relative = relative.join(entry.file_name());
            let name = relative.to_str().context("non-UTF8 input")?;
            safe(name)?;
            if name == ".cargo" {
                // The caller's source is not the build cwd. Refuse inherited
                // config rather than silently changing its Cargo semantics.
                for parent in p.source.ancestors().skip(1).chain([Path::new(SDK)]) {
                    for entry in ["config", "config.toml"] {
                        ensure!(
                            matches!(parent.join(".cargo").join(entry).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                            "ancestor Cargo config unsupported"
                        );
                    }
                }
                ensure!(request.cwd == "/src", "ancestor Cargo config unsupported");
                let bytes = config_bytes(&path)?;
                let probe = sandbox(p, work, "/src", false, &BTreeMap::new())?
                    .args(["/opt/rust/bin/rustc", "-vV"])
                    .output()
                    .await?;
                ensure!(probe.status.success(), "SDK host probe failed");
                let mut hosts = std::str::from_utf8(&probe.stdout)?
                    .lines()
                    .filter_map(|s| s.strip_prefix("host: "));
                ensure!(
                    inactive_config(&bytes, hosts.next().unwrap_or(""), &request.target)
                        && hosts.next().is_none(),
                    "unsupported root Cargo config"
                );
                let dest = root.join(name);
                fs::create_dir(&dest)?;
                fs::write(dest.join("config.toml"), &bytes)?;
                stamp(&dest.join("config.toml"), 0o644, p.epoch)?;
                dirs.push(dest);
                inventory.insert(name.into(), (0o40755, Blob::bytes(b"directory")));
                inventory.insert(".cargo/config.toml".into(), (0o644, Blob::bytes(&bytes)));
                continue;
            }
            ensure!(
                !name
                    .split('/')
                    .any(|part| matches!(part, ".git" | ".cargo" | "target")),
                "export clean source without git, target or .cargo"
            );
            let dest = root.join(name);
            let meta = path.symlink_metadata()?;
            let value = if meta.is_dir() {
                fs::create_dir(&dest)?;
                dirs.push(dest);
                pending.push((relative.clone(), meta));
                (0o40755, Blob::bytes(b"directory"))
            } else if name == export::LINK && meta.is_symlink() {
                let text = fs::read_link(&path)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("unsupported link text"))?;
                export::unchanged(&meta, &path.symlink_metadata()?)?;
                let id = Blob::bytes(text.as_bytes());
                link = Some(text);
                (0o120000, id)
            } else {
                ensure!(
                    meta.is_file() && meta.len() <= 4 << 30,
                    "source symlink, special or oversized file"
                );
                size += meta.len();
                ensure!(size <= 64 << 30, "source too large");
                export::copy(&path, &meta, &dest)?;
                let mode = if meta.mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                stamp(&dest, mode, p.epoch)?;
                (mode, Blob::read(File::open(&dest)?)?)
            };
            inventory.insert(name.to_owned(), value);
            ensure!(inventory.len() <= 200_000, "source file limit");
        }
        export::unchanged(&seen, &parent.metadata()?)?;
    }
    if let Some(target) = link {
        export::install_link(p, &root, &target, &inventory)?;
    }
    for name in &p.generated_dirs {
        // Never overlay an existing source directory or create missing parents.
        fs::create_dir(root.join(name))?;
        dirs.push(root.join(name));
    }
    for path in dirs.iter().rev() {
        stamp(path, 0o755, p.epoch)?;
    }
    ensure!(
        root.join("Cargo.toml").is_file() && root.join("Cargo.lock").is_file(),
        "not a locked workspace"
    );
    Ok(inventory)
}

pub fn install(work: &Path, name: &str, content: &str) -> Result<()> {
    let path = work.join("pilot").join(name);
    fs::write(&path, content)?;
    fs::set_permissions(path, Permissions::from_mode(0o755))?;
    Ok(())
}

pub fn sandbox(
    p: &Policy,
    work: &Path,
    cwd: &str,
    build: bool,
    extra: &BTreeMap<String, String>,
) -> Result<Command> {
    sandbox_inner(p, work, cwd, build, extra, false)
}

pub fn test_sandbox(
    p: &Policy,
    work: &Path,
    cwd: &str,
    extra: &BTreeMap<String, String>,
) -> Result<Command> {
    sandbox_inner(p, work, cwd, false, extra, p.test_cache.is_some())
}

fn sandbox_inner(
    p: &Policy,
    work: &Path,
    cwd: &str,
    build: bool,
    extra: &BTreeMap<String, String>,
    test_cache: bool,
) -> Result<Command> {
    ensure!(
        cwd == "/src"
            || cwd.starts_with("/src/")
            || (build
                && cwd.starts_with("/opt/vendor/")
                && extra.get("CARGO_MANIFEST_DIR").map(String::as_str) == Some(cwd)),
        "bad working directory"
    );
    safe(&cwd[1..])?;
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.kill_on_drop(true)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--hostname",
            "kiri",
            "--uid",
            "1000",
            "--gid",
            "1000",
            "--ro-bind",
            SDK,
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ]);
    let empty = work.join("pilot/empty");
    if !empty.exists() {
        File::create_new(&empty)?;
    }
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("proc name")?;
        if matches!(name, "self" | "thread-self" | "net" | "mounts") || name.parse::<u64>().is_ok()
        {
            continue;
        }
        if entry.path().is_dir() {
            cmd.args(["--perms", "000", "--tmpfs"]).arg(entry.path());
        } else {
            cmd.arg("--ro-bind").arg(&empty).arg(entry.path());
        }
    }
    for (name, writable) in [
        ("src", false),
        ("target", build),
        ("pilot", false),
        ("tmp", true),
    ] {
        cmd.arg(if writable { "--bind" } else { "--ro-bind" })
            .arg(work.join(name))
            .arg(format!("/{name}"));
    }
    if build {
        for name in &p.generated_dirs {
            let dir = work.join("src").join(name);
            if dir.is_dir() {
                cmd.arg("--bind").arg(dir).arg(format!("/src/{name}"));
            }
        }
    }
    if test_cache {
        // /pilot is a trusted, read-only overlay. Reserve the destination there,
        // never in a directory writable by the harness or a build script.
        let dest = work.join(crate::test_cache::SOURCE);
        if !dest.exists() {
            fs::create_dir(&dest)?;
        }
        cmd.arg("--ro-bind")
            .arg(Path::new(SDK).join(crate::test_cache::SOURCE))
            .arg(crate::test_cache::DEST);
    }
    cmd.arg("--clearenv");
    let mut env: BTreeMap<String, String> = [
        ("PATH", "/pilot:/opt/rust/bin:/usr/bin:/bin"),
        ("HOME", "/tmp/home"),
        ("CARGO_HOME", "/tmp/cargo"),
        ("TMPDIR", "/tmp"),
        ("CARGO_TARGET_DIR", "/target"),
        ("CARGO_NET_OFFLINE", "true"),
        ("CARGO_INCREMENTAL", "0"),
        ("CARGO_TERM_COLOR", "never"),
        ("LC_ALL", "C"),
        ("TZ", "UTC"),
        ("RUSTC", "/opt/rust/bin/rustc"),
        ("RUSTDOC", "/opt/rust/bin/rustdoc"),
        ("LIBZ_SYS_STATIC", "1"),
        ("PYTHONNOUSERSITE", "1"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    env.insert("SOURCE_DATE_EPOCH".into(), p.epoch.to_string());
    if let Some(key) = &p.commit_env {
        env.insert(key.clone(), p.commit.clone());
    }
    env.insert("CARGO_BUILD_JOBS".into(), p.jobs.to_string());
    env.extend(extra.clone());
    if test_cache {
        env.insert("XDG_CACHE_HOME".into(), crate::test_cache::DEST.into());
    }
    for (k, v) in env {
        cmd.arg("--setenv").arg(k).arg(v);
    }
    cmd.args(["--chdir", cwd, "--"]);
    Ok(cmd)
}
