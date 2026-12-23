//! Host-trust disk reuse. A key selects a Cargo target, never a build or test verdict.
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;

#[cfg(unix)]
#[path = "checkout/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "checkout/windows.rs"]
mod platform;
use platform::*;

/// Hosts where `local --cargo-owned` works.
pub(crate) const CARGO_OWNED: bool = cfg!(any(
    all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "macos")
    ),
    all(windows, target_arch = "x86_64", target_env = "msvc")
));
const CONFIG_REFUSED: &str = "`local` does not support this Cargo configuration file (.cargo/config.toml in the project, a parent directory or Cargo's home). Run Cargo directly.";
const ROOT_CONFIG_REFUSED: &str = "unsupported root Cargo config. See https://github.com/kschzt/kiri/blob/main/docs/checkout.md for what `local --cargo-owned` accepts, or run Cargo directly.";
const OPTION_REFUSED: &str = "unsupported local operation or option. Use build, check or test with the flags listed in https://github.com/kschzt/kiri/blob/main/docs/checkout.md, or run Cargo directly.";

pub(crate) fn allow_checkout() -> Result<()> {
    unprivileged()?;
    ensure!(
        !cfg!(any(feature = "offline-proof", feature = "managed-runner"))
            && env::var_os("KIRI_PROOF_ROLE").is_none(),
        "proof roles cannot use local mode"
    );
    #[cfg(unix)]
    ensure!(
        absent(Path::new("/etc/gl-hermetic/kiri")),
        "this machine is configured as a Kiri runner, which does not allow `local`"
    );
    Ok(())
}

fn absent(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

// Wrappers and build-dir overrides can route host artifacts into other stores. Cargo
// discovers configuration above the invocation directory as well as in CARGO_HOME.
fn configuration(root: &Path, cargo_owned: bool) -> Result<Option<String>> {
    let cargo = cargo_home()?;
    for dir in root
        .ancestors()
        .skip(1)
        .map(|p| p.join(".cargo"))
        .chain([cargo])
    {
        ensure!(
            absent(&dir.join("config")) && absent(&dir.join("config.toml")),
            CONFIG_REFUSED
        );
    }
    for key in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC",
        "RUSTDOC",
        "RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ] {
        ensure!(
            env::var_os(key).is_none_or(|v| v.is_empty()),
            "unsupported host compiler override. Unset RUSTC, RUSTDOC, RUSTFLAGS, RUSTDOCFLAGS and the RUSTC_WRAPPER variables, or run Cargo directly."
        );
    }
    let dir = root.join(".cargo");
    let config = dir.join("config.toml");
    ensure!(absent(&dir.join("config")), CONFIG_REFUSED);
    if cargo_owned {
        for (key, value) in env::vars_os() {
            // Windows looks up environment names without regard to ASCII case.
            #[cfg(windows)]
            let key = key.to_ascii_uppercase();
            let k = key.as_encoded_bytes();
            ensure!(
                !k.starts_with(b"CARGO_")
                    || k == b"CARGO_HOME"
                    || (k == b"CARGO_NET_OFFLINE" && value == "true"),
                "unsupported Cargo environment override. Unset the CARGO_* variables other than CARGO_HOME, or run Cargo directly."
            );
        }
    }
    if absent(&config) {
        return Ok(None);
    }
    ensure!(cargo_owned && directory(&dir), CONFIG_REFUSED);
    let meta = config.symlink_metadata()?;
    ensure!(regular(&config) && meta.len() <= 65536, ROOT_CONFIG_REFUSED);
    Ok(Some(fs::read_to_string(config)?))
}

// A PATH basename for a trusted preinstalled C driver, never a path, command
// line or shell. Only the exact selected built-in target may activate it.
fn linker_driver(name: &str) -> bool {
    name.len() <= 128
        && name.split('-').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && matches!(name.rsplit('-').next(), Some("gcc" | "clang"))
}

// local_options only supplies a triple for an explicit Cargo-owned build. A
// matching runner is active configuration, not an inactive selector: `build`
// never dispatches it. Admit one literal program, not arguments or shell text.
fn unused_build_runner(value: &toml::Value) -> bool {
    let name = match value {
        toml::Value::String(s) => Some(s.as_str()),
        toml::Value::Array(a) if a.len() == 1 => a[0].as_str(),
        _ => None,
    };
    name.is_some_and(|s| {
        let basename = s.strip_prefix("./").unwrap_or(s);
        s.len() <= 128
            && basename
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && basename
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    })
}

fn cross_config(table: &toml::Table, triple: &str) -> bool {
    table.len() == 1
        && table
            .get("target")
            .and_then(toml::Value::as_table)
            .is_some_and(|targets| {
                targets.len() == 1
                    && targets
                        .get(triple)
                        .and_then(toml::Value::as_table)
                        .is_some_and(|options| {
                            !options.is_empty()
                                && options.iter().all(|(key, value)| match key.as_str() {
                                    "linker" => value.as_str().is_some_and(linker_driver),
                                    "runner" => unused_build_runner(value),
                                    _ => false,
                                })
                        })
            })
}

fn inactive_target_config(
    table: &toml::Table,
    host: &str,
    build_target: &str,
    builtins: &str,
) -> bool {
    let Some(targets) = table.get("target").and_then(toml::Value::as_table) else {
        return false;
    };
    table.len() == 1
        && !targets.is_empty()
        && targets.iter().all(|(selector, options)| {
            let Some(opts) = options.as_table() else {
                return false;
            };
            let strings = |v: &toml::Value| {
                v.as_array()
                    .is_some_and(|a| a.iter().all(toml::Value::is_str))
            };
            // Preserve the existing narrow cfg rule, not a general cfg evaluator.
            if selector == r#"cfg(all(target_os = "windows", target_env = "msvc"))"# {
                return matches!(host, "aarch64-unknown-linux-gnu" | "aarch64-apple-darwin")
                    && build_target == host
                    && opts.len() == 1
                    && opts.get("rustflags").is_some_and(strings);
            }
            selector != host
                && selector != build_target
                && builtins.lines().any(|t| t == selector)
                && !opts.is_empty()
                && opts.iter().all(|(k, v)| match k.as_str() {
                    "rustflags" => v.is_str() || strings(v),
                    "runner" => {
                        v.as_str().is_some_and(|s| !s.trim().is_empty())
                            || (strings(v)
                                && v.as_array()
                                    .and_then(|a| a.first())
                                    .and_then(toml::Value::as_str)
                                    .is_some_and(|s| !s.is_empty()))
                    }
                    _ => false,
                })
        })
}

fn base_tool(name: &str) -> Command {
    let mut cmd = Command::new(name);
    cmd.kill_on_drop(true).env_clear();
    for key in [
        "PATH",
        "HOME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

#[derive(Deserialize)]
struct Workspace {
    workspace_root: PathBuf,
    packages: Vec<Package>,
}
#[derive(Deserialize)]
struct Package {
    dependencies: Vec<serde::de::IgnoredAny>,
    targets: Vec<Target>,
}
#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

// Only fixed eligibility labels may reach the selection line. Other errors (I/O,
// deserialization, etc.) may carry private input and use a generic reason instead.
#[derive(Debug)]
struct Fallback(&'static str);

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Fallback {}

// Hash only the manifest, lock and ordinary Rust inputs, never a checkout archive,
// ignored credentials, raw environment or Cargo home. No Git/index dependency.
fn sources(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Blob>) -> Result<()> {
    for item in fs::read_dir(dir)? {
        let path = item?.path();
        let relative = path.strip_prefix(root)?;
        let meta = path.symlink_metadata()?;
        ensure!(
            relative.components().count() <= 32
                && files.len() < 4096
                && !path
                    .file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b"."),
            Fallback("nonstandard-source")
        );
        if directory(&path) {
            sources(root, &path, files)?;
        } else {
            ensure!(
                regular(&path)
                    && path.extension().is_some_and(|s| s == "rs")
                    && meta.len() <= 4 << 20,
                Fallback("nonstandard-source")
            );
            let text = fs::read_to_string(path.as_path())?;
            // External compile-time inputs are Cargo's job, not inferred from dep-info.
            ensure!(
                !["include", "env!", "path", "macro_rules", "link_section"]
                    .iter()
                    .any(|token| text.contains(*token)),
                Fallback("external-input-marker")
            );
            files.insert(relative.to_owned(), Blob::bytes(text.as_bytes()));
        }
    }
    Ok(())
}

async fn identity(root: &Path) -> Result<String> {
    let manifest = root.join("Cargo.toml");
    ensure!(regular(&manifest), Fallback("package-root"));
    let metadata = host_tool("cargo")?
        .args(["metadata", "--offline", "--format-version=1", "--no-deps"])
        .output()
        .await?;
    ensure!(metadata.status.success(), Fallback("metadata-unavailable"));
    let mut workspace: Workspace = serde_json::from_slice(&metadata.stdout)?;
    for p in &mut workspace.packages {
        for t in &mut p.targets {
            t.src_path = normal_path(&t.src_path)?;
        }
    }
    ensure!(
        normal_path(&workspace.workspace_root)? == root && workspace.packages.len() == 1,
        Fallback("workspace-layout")
    );
    let package = &workspace.packages[0];
    ensure!(package.dependencies.is_empty(), Fallback("dependencies"));
    ensure!(
        !package
            .targets
            .iter()
            .any(|target| target.kind.iter().any(|kind| kind == "custom-build")),
        Fallback("build-script")
    );
    let src = root.join("src");
    ensure!(
        directory(&src)
            && package.targets.iter().all(|t| t.src_path.starts_with(&src)
                && t.kind.iter().all(|k| matches!(k.as_str(), "bin" | "lib"))),
        Fallback("unsupported-target")
    );
    let mut files = BTreeMap::new();
    sources(root, &src, &mut files)?;
    ensure!(
        package.targets.iter().all(|t| t
            .src_path
            .strip_prefix(root)
            .is_ok_and(|path| files.contains_key(path))),
        Fallback("unsupported-target")
    );
    for name in ["Cargo.toml", "Cargo.lock"] {
        let path = root.join(name);
        if name == "Cargo.lock" && absent(&path) {
            // As with Cargo itself, allow first use in a newly-created crate.
            ensure!(
                host_tool("cargo")?
                    .args(["generate-lockfile", "--offline"])
                    .output()
                    .await?
                    .status
                    .success(),
                Fallback("lock-unavailable")
            );
        }
        ensure!(regular(&path), Fallback("aliased-package-input"));
        files.insert(PathBuf::from(name), Blob::read(fs::File::open(path)?)?);
    }
    let version = |name: &'static str| async move {
        let report = host_tool(name)?.arg("-Vv").output().await?;
        ensure!(
            report.status.success() && !report.stdout.is_empty(),
            "{name} version unavailable"
        );
        Ok::<_, anyhow::Error>(report.stdout)
    };
    let (cargo, rustc) = tokio::try_join!(version("cargo"), version("rustc"))?;
    Ok(Blob::of(&("kiri/host-target/2", root, files, cargo, rustc))?.hash)
}

// A separate namespace and explicit CLI contract: Cargo, not an inferred
// closure of script/FFI inputs, decides whether each unit is fresh.
async fn cargo_owned_id(
    root: &Path,
    config: Option<String>,
    flags: &[String],
    package: Option<&str>,
    target: Option<&str>,
) -> Result<String> {
    let tool = |name: &'static str| async move {
        let output = host_tool(name)?.arg("-Vv").output().await?;
        let report = std::str::from_utf8(&output.stdout)?;
        ensure!(
            output.status.success()
                && report
                    .lines()
                    .any(|l| l.strip_prefix("host: ") == Some(HOST))
                && report.lines().any(|l| l == "release: 1.100.1"),
            "`local --cargo-owned` needs Rust 1.100.1. Install it with `rustup toolchain install 1.100.1` and put its bin directory first on PATH."
        );
        Ok::<_, anyhow::Error>(output.stdout)
    };
    let rustc = tool("rustc").await?;
    // Use a direct installation, not PATH wrappers/proxies. Version reports
    // identify releases, not necessarily the bytes of a patched frontend.
    let query = host_tool("rustc")?
        .args(["--print", "sysroot"])
        .output()
        .await?;
    ensure!(query.status.success(), "sysroot unavailable");
    let bin = Path::new(std::str::from_utf8(&query.stdout)?.trim())
        .join("bin")
        .canonicalize()?;
    let path = env::var_os("PATH").context("missing tool PATH")?;
    ensure!(
        env::split_paths(&path)
            .next()
            .is_some_and(|p| p.is_absolute() && p.canonicalize().ok().as_ref() == Some(&bin)),
        "put the direct pinned toolchain bin first on PATH: export PATH=\"$(rustc +1.100.1 --print sysroot)/bin:$PATH\""
    );
    let mut tools = BTreeMap::new();
    for name in ["cargo", "rustc", "rustdoc"] {
        let exe = bin.join(format!("{name}{}", env::consts::EXE_SUFFIX));
        ensure!(executable(&exe), "expected direct toolchain executables");
        tools.insert(name, Blob::read(fs::File::open(exe)?)?);
    }
    let config = if config.is_some() || target.is_some() {
        let list = host_tool("rustc")?
            .args(["--print", "target-list"])
            .output()
            .await?;
        ensure!(list.status.success(), "rustc target list unavailable");
        let builtins = std::str::from_utf8(&list.stdout)?;
        if let Some(triple) = target {
            ensure!(
                builtins.lines().any(|t| t == triple),
                "expected a built-in rustc target"
            );
        }
        if let Some(text) = config {
            let table = text
                .parse::<toml::Table>()
                .map_err(|_| anyhow::anyhow!(ROOT_CONFIG_REFUSED))?;
            ensure!(
                match target {
                    Some(triple) => cross_config(&table, triple),
                    None => inactive_target_config(&table, HOST, HOST, builtins),
                },
                ROOT_CONFIG_REFUSED
            );
            Some(Blob::bytes(text.as_bytes()))
        } else {
            None
        }
    } else {
        None
    };
    let cargo = tool("cargo").await?;
    let lock = root.join("Cargo.lock");
    ensure!(
        regular(&lock),
        "`local --cargo-owned` needs a Cargo.lock in the current directory. Run it from the workspace root, after `cargo generate-lockfile` if there is none."
    );
    let out = host_tool("cargo")?
        .args(["metadata", "--locked", "--offline", "--format-version=1"])
        // Cross builds can compile host build-dependencies and target dependencies.
        // Check the whole graph rather than admitting only the native half.
        .args(
            target
                .is_none()
                .then_some(["--filter-platform", HOST])
                .into_iter()
                .flatten(),
        )
        .args(
            flags
                .iter()
                .filter(|s| matches!(s.as_str(), "--all-features" | "--no-default-features")),
        )
        .output()
        .await?;
    ensure!(
        out.status.success(),
        "locked offline workspace metadata unavailable. Run `cargo fetch --locked` first; if that fails, Cargo will say why."
    );
    #[derive(Deserialize)]
    struct Graph {
        workspace_root: PathBuf,
        packages: Vec<Member>,
        workspace_members: Vec<String>,
    }
    #[derive(Deserialize)]
    struct Member {
        id: String,
        name: String,
        manifest_path: PathBuf,
        source: Option<String>,
    }
    let graph: Graph = serde_json::from_slice(&out.stdout)?;
    ensure!(
        normal_path(&graph.workspace_root)? == root,
        "run this from the workspace root, where Cargo.lock is"
    );
    if let Some(name) = package {
        let mut matches = graph.packages.iter().filter(|p| p.name == name);
        ensure!(
            matches
                .next()
                .is_some_and(|p| graph.workspace_members.contains(&p.id))
                && matches.next().is_none(),
            "select an unambiguous workspace package name"
        );
    }
    let mut manifests = BTreeMap::new();
    let manifest = root.join("Cargo.toml");
    ensure!(regular(&manifest), "expected regular workspace manifest");
    manifests.insert(manifest.clone(), Blob::read(fs::File::open(manifest)?)?);
    for member in graph.packages {
        match member.source.as_deref() {
            None => {
                let p = normal_path(&member.manifest_path)?;
                ensure!(
                    p.starts_with(root) && regular(&p),
                    "external or aliased workspace input"
                );
                let digest = Blob::read(fs::File::open(&p)?)?;
                manifests.insert(p, digest);
            }
            Some("registry+https://github.com/rust-lang/crates.io-index") => (),
            _ => anyhow::bail!("unsupported dependency source: `local --cargo-owned` accepts only workspace members and crates.io. Run Cargo directly for this project."),
        }
    }
    let (dev, ino) = workspace_id(root)?;
    let native_id = Blob::of(&(
        "kiri/cargo-owned/1",
        root,
        dev,
        ino,
        Blob::read(fs::File::open(lock)?)?,
        config,
        manifests,
        bin,
        tools,
        cargo,
        rustc,
    ))?
    .hash;
    match target {
        None => Ok(native_id),
        Some(triple) => Ok(Blob::of(&("kiri/cargo-owned-cross/1", native_id, triple))?.hash),
    }
}

// Keep Cargo's option grammar closed. In particular, package IDs and target
// globs are not literal names; never pass them through as selectors.
fn local_options<'a>(
    owned: bool,
    op: &str,
    flags: &'a [String],
) -> Result<(Option<&'a str>, Option<&'a str>)> {
    ensure!(matches!(op, "build" | "check" | "test"), OPTION_REFUSED);
    let mut args = flags.iter();
    let mut package = None;
    let mut named_test = None;
    let mut target = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--target" if owned && op == "build" && !cfg!(windows) => {
                let triple = args.next().context("missing cross target")?.as_str();
                ensure!(
                    triple != HOST
                        && triple.len() <= 128
                        && triple.contains('-')
                        && triple.split('-').all(|part| !part.is_empty()
                            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')),
                    "expected a literal cross target"
                );
                ensure!(target.replace(triple).is_none(), "duplicate cross target");
            }
            "-p" | "--package" | "--test" if owned => {
                let value = args.next().context("missing local selector name")?.as_str();
                ensure!(
                    value.len() <= 64
                        && value
                            .bytes()
                            .next()
                            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                    "expected a literal local selector name"
                );
                let slot = if flag == "--test" {
                    &mut named_test
                } else {
                    &mut package
                };
                ensure!(slot.replace(value).is_none(), "duplicate local selector");
            }
            "--release"
            | "--workspace"
            | "--all-targets"
            | "--lib"
            | "--bins"
            | "--tests"
            | "--all-features"
            | "--no-default-features"
            | "--verbose"
            | "--message-format=json" => (),
            _ => anyhow::bail!(OPTION_REFUSED),
        }
    }
    ensure!(
        package.is_none() || !flags.iter().any(|f| f == "--workspace"),
        "select one package or the workspace"
    );
    ensure!(
        named_test.is_none()
            || (op == "test"
                && !flags.iter().any(|f| matches!(
                    f.as_str(),
                    "--all-targets" | "--lib" | "--bins" | "--tests"
                ))),
        "select a single test target"
    );
    Ok((package, target))
}

pub async fn run(args: &[String]) -> Result<bool> {
    allow_checkout()?;
    let cargo_owned = args.first().is_some_and(|s| s == "--cargo-owned");
    let [directory, op, flags @ ..] = &args[usize::from(cargo_owned)..] else {
        anyhow::bail!("`local` needs a private directory and then build, check or test. For example: mkdir -m 700 ~/kiri-targets && cargo kiri local ~/kiri-targets test");
    };
    ensure!(
        !cargo_owned || CARGO_OWNED,
        "`local --cargo-owned` does not support this platform. Use `local` without it, or run Cargo directly."
    );
    let (package, triple) = local_options(cargo_owned, op, flags)?;
    let root = env::current_dir()?;
    #[cfg(unix)]
    let root = root.canonicalize()?;
    let root = normal_path(&root)?;
    let cache = Path::new(directory);
    private(cache)?;
    let cache = normal_path(cache)?;
    separate(&root, &cache)?;
    let config = configuration(&root, cargo_owned)?;
    #[cfg(not(target_os = "linux"))]
    if !cargo_owned {
        ensure!(
            cfg!(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(windows, target_arch = "x86_64", target_env = "msvc")
            )),
            "`local` does not support this platform. Run Cargo directly."
        );
        for name in ["cargo", "rustc"] {
            let report = host_tool(name)?.arg("-Vv").output().await?;
            ensure!(
                report.status.success()
                    && std::str::from_utf8(&report.stdout)?
                        .lines()
                        .any(|l| l.strip_prefix("host: ") == Some(HOST)),
                "`local` needs a Rust toolchain built for this machine, not an emulated one"
            );
        }
    }
    let mut scratch = None;
    let (namespace, label, selection) = if cargo_owned {
        (
            "cargo-owned-v1",
            "cargo-owned ",
            Ok(cargo_owned_id(&root, config, flags, package, triple).await?),
        )
    } else {
        ("host-v2", "", identity(&root).await)
    };
    let target = match selection {
        Ok(id) => {
            let target = cache.join(format!("{namespace}-{id}"));
            let mode = match create_private(&target) {
                Ok(()) => "cold",
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => "retained",
                Err(e) => return Err(e.into()),
            };
            private(&target)?;
            eprintln!("KIRI local {label}{mode} target={target:?}");
            if mode == "retained" && op == "test" && flags.iter().any(|flag| flag == "--verbose") {
                eprintln!("KIRI: Reusing the target directory, not a test result. Cargo decides what to rebuild and runs the tests.");
            }
            target
        }
        Err(error) => {
            let reason = error
                .downcast_ref::<Fallback>()
                .map_or("identity-unavailable", |r| r.0);
            let dir = tempfile::Builder::new()
                .prefix("uncached-")
                .tempdir_in(&cache)?;
            #[cfg(windows)]
            private(dir.path())?;
            let path = dir.path().to_owned();
            scratch = Some(dir);
            eprintln!("KIRI local uncached reason={reason} target={path:?}");
            path
        }
    };
    // Always invoke Cargo, even for an existing target. Cargo validates fingerprints,
    // owns target locking and runs tests. A directory is not evidence of a hit.
    let status = host_tool("cargo")?
        .arg(op)
        .args(cargo_owned.then_some("--locked"))
        .arg("--offline")
        .arg("--target-dir")
        .arg(&target)
        .args(flags)
        .status()
        .await
        .context(
            "could not start Cargo. Install Rust from https://rustup.rs or add cargo to PATH",
        )?;
    // A successful build must leave a usable artifact. Never select this directory again.
    if status.success() && op == "build" {
        if let Some(dir) = scratch {
            let _ = dir.keep();
        }
    }
    if status.success() {
        Ok(true)
    } else {
        Err(anyhow::Error::msg(status))
    }
}

#[cfg(test)]
mod selector_tests {
    use super::*;

    #[test]
    fn cross_build_requires_a_literal_owned_target() {
        let parse = |owned, op, flags: &[&str]| {
            let args = flags.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            local_options(owned, op, &args).is_ok()
        };
        let triple = "x86_64-pc-windows-gnu";
        assert_eq!(parse(true, "build", &["--target", triple]), !cfg!(windows));
        assert_eq!(
            parse(true, "build", &["--target", "riscv64gc-unknown-linux-gnu"]),
            !cfg!(windows)
        );
        assert!(!parse(false, "build", &["--target", triple]));
        assert!(!parse(true, "test", &["--target", triple]));
        assert!(!parse(true, "check", &["--target", triple]));
        for flags in [
            &["--target"][..],
            &["--target", "../../escape"],
            &["--target", "x.json"],
            &["--target", "--release"],
            &["--target", triple, "--target", triple],
            &["--target", triple, "--target-dir", "/tmp"],
            &["--target", triple, "--config", "build.target-dir='bad'"],
        ] {
            assert!(!parse(true, "build", flags), "{flags:?}");
        }
    }

    #[test]
    fn native_windows_config_must_be_provably_inactive() {
        let windows = "x86_64-pc-windows-msvc";
        let linux = "aarch64-unknown-linux-gnu";
        let builtins = format!("{windows}\r\n{linux}\r\n");
        let allowed = |selector, host| {
            let table = format!("[target.'{selector}']\nrustflags=['--invalid']")
                .parse()
                .unwrap();
            inactive_target_config(&table, host, host, &builtins)
        };
        let cfg = r#"cfg(all(target_os = "windows", target_env = "msvc"))"#;
        assert!(!allowed(cfg, windows));
        assert!(allowed(cfg, linux));
        assert!(!allowed(windows, windows));
        assert!(allowed(linux, windows));
        assert!(!allowed("unknown-selector", windows));
    }

    #[test]
    fn cross_build_config_bounds_selected_driver_and_unused_runner() {
        let triple = "x86_64-pc-windows-gnu";
        let valid = |selector, options: &str, target: Option<&str>| {
            let text = format!("[target.{selector}]\n{options}");
            let table = text.parse().unwrap();
            match target {
                Some(t) => cross_config(&table, t),
                None => inactive_target_config(&table, HOST, HOST, triple),
            }
        };
        let driver = "linker='x86_64-w64-mingw32-gcc'";
        assert!(valid(triple, driver, Some(triple)));
        assert!(!valid(triple, driver, None));
        assert!(!valid("other-unknown-gnu", driver, Some(triple)));
        for options in [
            "runner='probe-runner'",
            "runner='./probe-runner'",
            "linker='gcc'\nrunner=['probe-runner']",
        ] {
            assert!(valid(triple, options, Some(triple)), "{options}");
            assert_eq!(valid(triple, options, None), !options.contains("linker"));
            assert!(!valid(triple, options, Some("another-unknown-gnu")));
        }
        for options in [
            "runner=''",
            "runner='../probe'",
            "runner='sh -c whoami'",
            "runner=['sh','-c','true']",
            "runner={command='probe'}",
            "linker='/bin/sh'",
            "linker='sh'",
            "linker='gcc -v'",
            "linker='../gcc'",
            "linker='a;sh-gcc'",
            "rustflags=['-o','outside']",
            "linker='clang'\n[build]\ntarget-dir='outside'",
            "runner='probe-runner'\nrustflags=[]",
        ] {
            assert!(!valid(triple, options, Some(triple)), "{options}");
        }
        // Previously allowed only because this native selector was inactive.
        assert!(!valid(
            "x86_64-unknown-linux-musl",
            "rustflags=['--invalid']",
            Some("x86_64-unknown-linux-musl")
        ));
    }

    #[test]
    fn selectors_are_literal_cargo_owned_arguments_only() {
        let parse = |owned, flags: &[&str]| {
            let args = flags.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            local_options(owned, "test", &args).is_ok()
        };
        assert!(parse(true, &["-p", "pkg-a", "--test", "suite_2"]));
        assert!(parse(true, &["--lib", "--package", "pkg-a"]));
        for flags in [
            &["-p"][..],
            &["--test", ""],
            &["-p", "--release"],
            &["--package", "a@1"],
            &["-p", "../a"],
            &["-p", "pkg*"],
            &["-p", "a", "--test", "two words"],
            &["-p", "a", "--test", "--config"],
            &["--package=a"],
            &["-pa"],
            &["-p", "a", "--package", "b"],
            &["--workspace", "-p", "a"],
            &["-p", "a", "--test", "one", "--test", "two"],
            &["-p", "a", "--", "--ignored"],
            &["--test", "one", "--lib"],
            &["-p", "a", "--target-dir", "/tmp"],
        ] {
            assert!(!parse(true, flags), "{flags:?}");
        }
        assert!(!parse(false, &["-p", "a"]));
        assert!(!parse(false, &["--test", "suite"]));
    }
}
