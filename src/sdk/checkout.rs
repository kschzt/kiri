//! Static inventory, not Cargo resolution. No process, hook, Git, environment
//! discovery or filesystem walk of the checkout. Read only named manifests.
use super::{approved, canonical_dir, regular, verify, RECIPE};
use anyhow::{bail, ensure, Context, Result};
use cargo_kiri::Blob;
use serde::Deserialize;
use serde_json::{json, Value as Json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Component, Path, PathBuf},
};
use toml::Value;

mod vendor;
const TARGET: &str = "aarch64-unknown-linux-gnu";
const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

fn small(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut file =
        regular(path).with_context(|| format!("need regular file {}", path.display()))?;
    let len = file.metadata()?.len();
    ensure!(len <= limit, "oversize file: {}", path.display());
    let mut data = Vec::new();
    (&mut file).take(len + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == len, "input changed during read");
    Ok(data)
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn directory(root: &Path, base: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(!relative.is_empty(), "empty workspace/path input");
    let mut path = base.to_owned();
    for component in Path::new(relative).components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                ensure!(
                    path != root,
                    "workspace/path input escapes checkout; supply a self-contained export"
                );
                path.pop();
            }
            Component::Normal(s) => {
                let s = s.to_str().context("non-UTF8 directory")?;
                ensure!(!s.starts_with('.') && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
                    "workspace/path input must be literal and in-tree (no globs, hidden directories or links)");
                path.push(s);
                ensure!(
                    path.symlink_metadata()
                        .with_context(|| format!("missing path input: {}", path.display()))?
                        .is_dir(),
                    "symlink or non-directory workspace/path input: {}",
                    path.display()
                );
            }
            _ => bail!("absolute workspace/path input unsupported"),
        }
    }
    Ok(path)
}

fn relative(root: &Path, path: &Path) -> Result<String> {
    let s = path
        .strip_prefix(root)?
        .to_str()
        .context("non-UTF8 checkout path")?;
    Ok(if s.is_empty() { "." } else { s }.into())
}

struct Inputs<'a> {
    root: &'a Path,
    files: BTreeMap<String, String>,
    manifests: BTreeMap<PathBuf, Value>,
}

impl Inputs<'_> {
    fn parse(&mut self, path: &Path) -> Result<Value> {
        let key = relative(self.root, path)?;
        ensure!(self.files.len() < 512, "workspace manifest bound");
        let raw = small(path, 2 << 20)?;
        // Parser errors can include the original line; never print project values.
        let value = std::str::from_utf8(&raw)?
            .parse()
            .map_err(|_: toml::de::Error| anyhow::anyhow!("invalid TOML in {key}"))?;
        self.files.insert(key, Blob::bytes(&raw).hash);
        Ok(value)
    }

    fn manifest(&mut self, dir: &Path) -> Result<Value> {
        if let Some(doc) = self.manifests.get(dir) {
            return Ok(doc.clone());
        }
        let doc = self.parse(&dir.join("Cargo.toml"))?;
        ensure!(
            ["patch", "replace", "cargo-features"]
                .iter()
                .all(|k| doc.get(*k).is_none()),
            "{}: patched, replaced or unstable Cargo inputs need a separate recipe",
            relative(self.root, dir)?
        );
        self.manifests.insert(dir.to_owned(), doc.clone());
        Ok(doc)
    }
}

fn list<'a>(table: &'a Value, key: &str) -> Result<Vec<&'a str>> {
    let Some(value) = table.get(key) else {
        return Ok(vec![]);
    };
    value
        .as_array()
        .with_context(|| format!("expected array: {key}"))?
        .iter()
        .map(|s| s.as_str().context("expected literal string"))
        .collect()
}

#[derive(Deserialize)]
struct Locked {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}
#[derive(Deserialize)]
struct CargoLock {
    version: u32,
    package: Vec<Locked>,
}

struct Project {
    recipe: Json,
    crates: BTreeMap<String, String>, // versioned directory -> approved *archive* checksum
}

fn discover(root: &Path, location: &str) -> Result<Project> {
    let ws = directory(root, root, location)?;
    let mut inputs = Inputs {
        root,
        files: BTreeMap::new(),
        manifests: BTreeMap::new(),
    };
    // Never consult rustup or ancestors outside the specified checkout.
    let mut toolchain = None;
    for d in ws.ancestors().take_while(|d| d.starts_with(root)) {
        ensure!(
            !exists(&d.join("rust-toolchain"))?,
            "legacy rust-toolchain unsupported; provide rust-toolchain.toml with exact release"
        );
        let p = d.join("rust-toolchain.toml");
        if exists(&p)? {
            toolchain = Some(inputs.parse(&p)?);
            break;
        }
    }
    let toolchain = toolchain.context(
        "missing rust-toolchain.toml; start at the pinned checkout root and select its workspace",
    )?;
    let pin = toolchain.get("toolchain").context("missing [toolchain]")?;
    let release = pin.get("channel").and_then(Value::as_str).unwrap_or("");
    ensure!(
        release.split('.').count() == 3
            && release
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())),
        "pin Rust to an exact X.Y.Z release, not a moving channel/path"
    );
    ensure!(
        pin.as_table()
            .context("invalid toolchain table")?
            .keys()
            .all(|k| matches!(k.as_str(), "channel" | "profile" | "components" | "targets"))
            && pin
                .get("profile")
                .is_none_or(|p| matches!(p.as_str(), Some("minimal" | "default"))),
        "unsupported Rust toolchain profile/override"
    );
    let components: BTreeSet<_> = list(pin, "components")?.into_iter().collect();
    ensure!(
        components
            .iter()
            .all(|s| matches!(*s, "clippy" | "rustfmt")),
        "unsupported Rust component; review a separate tool supply"
    );
    ensure!(
        list(pin, "targets")?.iter().all(|t| *t == TARGET),
        "cross targets not supported by native ARM64 recipe"
    );

    let lock: CargoLock = inputs
        .parse(&ws.join("Cargo.lock"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid Cargo.lock package records"))?;
    ensure!(
        matches!(lock.version, 3 | 4) && !lock.package.is_empty(),
        "unsupported or empty Cargo.lock"
    );
    let (mut crates, mut locals) = (BTreeMap::new(), BTreeMap::new());
    for p in lock.package {
        ensure!(
            name_ok(&p.name)
                && !p.version.is_empty()
                && p.version
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c)),
            "invalid lock package name/version"
        );
        if let Some(source) = p.source {
            ensure!(
                source == REGISTRY,
                "{}: git/alternate registry not supported; need a separately verified source recipe",
                p.name
            );
            let sum = p.checksum.context("missing crates.io archive checksum")?;
            Blob {
                hash: sum.clone(),
                size: 0,
            }
            .validate()?;
            ensure!(
                crates
                    .insert(format!("{}-{}", p.name, p.version), sum)
                    .is_none(),
                "duplicate versioned package directory"
            );
        } else {
            ensure!(
                locals.insert(p.name, p.version).is_none(),
                "ambiguous local package names in lock"
            );
        }
    }

    let mut pending = BTreeSet::from([ws.clone()]);
    let mut visited = BTreeSet::new();
    if let Some(workspace) = inputs.manifest(&ws)?.get("workspace") {
        for m in list(workspace, "members")? {
            pending.insert(directory(root, &ws, m)?);
        }
    }
    let (mut packages, mut scripts) = (BTreeMap::new(), BTreeSet::new());
    while let Some(d) = pending.pop_first() {
        if !visited.insert(d.clone()) {
            continue;
        }
        let doc = inputs.manifest(&d)?;
        let mut owner = None;
        for parent in d.ancestors().take_while(|d| d.starts_with(root)) {
            let cfg = parent.join(".cargo");
            if exists(&cfg)? {
                ensure!(cfg.symlink_metadata()?.is_dir() && !exists(&cfg.join("config"))? && !exists(&cfg.join("config.toml"))?,
                    "checkout Cargo configuration unsupported; review flags, source replacement, tools and runners explicitly");
            }
            if owner.is_none() && exists(&parent.join("Cargo.toml"))? {
                if let Some(ws) = inputs.manifest(parent)?.get("workspace") {
                    owner = Some((parent, ws.clone()));
                }
            }
        }
        if let Some(pkg) = doc.get("package") {
            ensure!(
                pkg.get("workspace").is_none(),
                "explicit package.workspace redirect unsupported; select its owning workspace"
            );
            let name = pkg
                .get("name")
                .and_then(Value::as_str)
                .context("missing local package name")?;
            let mut version = pkg.get("version");
            if version
                .and_then(|v| v.get("workspace"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                version = owner
                    .as_ref()
                    .and_then(|(_, ws)| ws.get("package")?.get("version"));
                ensure!(version.is_some(), "missing inherited package version");
            }
            ensure!(
                locals.get(name).map(String::as_str)
                    == Some(
                        version
                            .map_or(Some("0.0.0"), Value::as_str)
                            .context("invalid package version")?
                    ),
                "{name}: manifest/locked version mismatch; review owning workspace and lock"
            );
            ensure!(
                packages
                    .insert(name.to_owned(), relative(root, &d)?)
                    .is_none(),
                "duplicate local package name"
            );
            if pkg
                .get("build")
                .map_or(exists(&d.join("build.rs"))?, |v| v.as_bool() != Some(false))
            {
                scripts.insert(name.to_owned());
            }
        }
        let mut tables = vec![&doc];
        if let Some(target) = doc.get("target") {
            tables.extend(target.as_table().context("invalid target table")?.values());
        }
        for t in tables {
            for section in [
                "dependencies",
                "build-dependencies",
                "dev-dependencies",
                "build_dependencies",
                "dev_dependencies",
            ] {
                let Some(deps) = t.get(section) else { continue };
                for (name, spec) in deps.as_table().context("invalid dependency table")? {
                    let (base, spec) =
                        if spec.get("workspace").and_then(Value::as_bool) == Some(true) {
                            let (base, ws) = owner
                                .as_ref()
                                .context("missing workspace dependency owner")?;
                            (
                                *base,
                                ws.get("dependencies")
                                    .and_then(|deps| deps.get(name))
                                    .context("unresolved inherited dependency")?,
                            )
                        } else {
                            (d.as_path(), spec)
                        };
                    ensure!(
                        ["git", "registry", "registry-index", "artifact"]
                            .iter()
                            .all(|k| spec.get(*k).is_none()),
                        "{name}: alternate source/tool dependency not supported"
                    );
                    if let Some(path) = spec.get("path") {
                        pending.insert(directory(
                            root,
                            base,
                            path.as_str().context("invalid path dependency")?,
                        )?);
                    }
                }
            }
        }
    }
    ensure!(
        packages.keys().eq(locals.keys()),
        "unmapped local lock package; check workspace membership/path inputs"
    );
    let recipe = json!({"format":"kiri-checkout-sdk-v1", "assembly_recipe":RECIPE, "target":TARGET,
        "workspace":relative(root,&ws)?, "release":release, "components":components,
        "checkout_file_sha256":inputs.files, "local_packages":packages, "registry_archive_sha256":crates,
        "local_build_scripts":scripts,
        "supplies":null, "compile_link_test_qualified":false});
    Ok(Project { recipe, crates })
}

fn separate(checkout: &Path, path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path.canonicalize()? == path
            && !path.starts_with(checkout)
            && !checkout.starts_with(path),
        "supply must be a canonical absolute path separate from checkout"
    );
    Ok(())
}

pub(super) fn run(args: &[String]) -> Result<bool> {
    let cwd = std::env::current_dir()?;
    ensure!(
        cwd.parent().is_some(),
        "invoke SDK checkout preflight from the checkout root, not /"
    );
    let op = args[0].as_str();
    let location = match (op,args.len()) {
        ("checkout",1) => ".",
        ("checkout",2) | ("checkout-vendor",3) | ("checkout-verify",7..=39) => &args[1],
        _ => bail!("sdk checkout [WORKSPACE] | checkout-vendor WORKSPACE VERSIONED_VENDOR | checkout-verify WORKSPACE SDK_LOCK LOCK_SHA256 BUILT_ROOT VERSIONED_VENDOR VENDOR_TREE_SHA256 [REQUIRED_PC_MODULE ...]"),
    };
    let mut p = discover(&cwd, location)?;
    if op != "checkout" {
        let v = Path::new(if op == "checkout-vendor" {
            &args[2]
        } else {
            &args[5]
        });
        separate(&cwd, v)?;
        let id = vendor::identity(v, &p.crates)?;
        if op == "checkout-vendor" {
            p.recipe["proposed_vendor_tree_sha256"] = id.into();
        } else {
            ensure!(
                id == args[6],
                "vendor logical tree differs from approved vendor pin"
            );
            let root = Path::new(&args[4]);
            separate(&cwd, root)?;
            separate(&cwd, Path::new(&args[2]))?;
            ensure!(
                !root.starts_with(v) && !v.starts_with(root),
                "vendor must be separate from SDK root"
            );
            let lock = approved(&args[2], &args[3])?;
            super::executable(root, "opt/rust/bin/rustc")
                .context("expected an assembled SDK root with its own ARM64 rustc")?;
            for (component, binary) in [("clippy", "clippy-driver"), ("rustfmt", "rustfmt")] {
                if p.recipe["components"]
                    .as_array()
                    .context("missing component list")?
                    .iter()
                    .any(|c| c == component)
                {
                    super::executable(root, &format!("opt/rust/bin/{binary}")).with_context(|| format!("requested component {component} missing/incompatible; supply a reviewed Rust prefix containing {binary}"))?;
                }
            }
            verify(root, &lock)?;
            // Operator-selected target requirements only. Presence is weaker
            // than pkg-config resolution, compilation, linking or execution.
            let required_pc: BTreeSet<_> = args[7..].iter().collect();
            for module in &required_pc {
                ensure!(
                    !module.is_empty()
                        && module.len() <= 128
                        && module
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"+-_.".contains(&c)),
                    "invalid required pkg-config module name"
                );
                ensure!(["usr/lib/aarch64-linux-gnu/pkgconfig", "usr/lib/pkgconfig", "usr/share/pkgconfig"].iter().any(|d| root.join(d).join(format!("{module}.pc")).is_file()), "missing {module}.pc in SDK's standard ARM64 pkg-config directories; provide the reviewed development package in linux/ and re-approve the SDK lock");
            }
            p.recipe["supplies"] = json!({"sdk_lock_sha256":args[3], "sdk_lock":lock,
                "vendor_tree_sha256":id, "required_pc_files_present":required_pc});
        }
    }
    println!("{}", serde_json::to_string_pretty(&p.recipe)?);
    Ok(true)
}
