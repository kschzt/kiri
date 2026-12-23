//! Build-owner discovery for native GNU cc + rustup LLD. Not an admission record.
//! Queries run once per effective driver profile, never inside a rustc wrapper.
use super::runtime_identity::MutableSelection;
use anyhow::{bail, ensure, Context, Result};
use cargo_kiri::Blob;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
#[path = "memo.rs"]
pub(crate) mod memo;
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Profile {
    pub compiler: PathBuf,
    pub cc: PathBuf,
    pub prefixes: Vec<PathBuf>,
    pub flags: Vec<String>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Manifest {
    pub libdir: PathBuf,
    pub searchdirs: Vec<PathBuf>,
    pub sysroot: PathBuf,
    pub compiler: PathBuf,
    pub selected_ld: PathBuf,
    pub loader: PathBuf,
    pub sdk: Vec<PathBuf>,
    pub drivers: Vec<PathBuf>,
    pub runtime: Vec<PathBuf>,
    pub negatives: Vec<PathBuf>,
    pub package: String,
    pub profile: Blob,
}
fn output(c: &mut Command) -> Result<String> {
    let o = c.output()?;
    ensure!(o.status.success(), "tool introspection failed");
    Ok(String::from_utf8(o.stdout)?.trim().to_owned())
}
fn stamp(p: &Path) -> Result<(u64, u64, u64, i64, i64)> {
    let m = p.metadata()?;
    Ok((m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}
fn absent(p: &Path) -> Result<bool> {
    match p.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn absolute(s: &str) -> Result<PathBuf> {
    let p = PathBuf::from(s);
    ensure!(p.is_absolute());
    Ok(p)
}
fn interp(tool: &Path) -> Result<PathBuf> {
    let text = output(
        memo::cmd("readelf")
            .env("LC_ALL", "C")
            .args(["-lW"])
            .arg(tool),
    )?;
    absolute(
        text.lines()
            .find_map(|l| {
                l.split_once("Requesting program interpreter: ")?
                    .1
                    .strip_suffix(']')
            })
            .context("missing PT_INTERP")?,
    )
}
// Source contract for the installed rust-lang lld-wrapper (Unix): choose
// flavor by the running executable basename, then exec ../../bin/rust-lld.
// This profile nominates paths; it is independently checked by a live child
// control before crossing even the frontend admission boundary.
fn child_selection(wrapper: &Path) -> Result<PathBuf> {
    let p = wrapper.canonicalize()?;
    ensure!(p.file_name() == Some(std::ffi::OsStr::new("ld.lld")));
    Ok(p.parent()
        .and_then(Path::parent)
        .context("wrapper has no tool bin")?
        .join("rust-lld"))
}
impl Manifest {
    pub fn discover(p: &Profile) -> Result<Self> {
        let _tim = crate::worker::clock::span("discovery_rpc");
        match memo::get(p) {
            Ok((m, warm)) => {
                super::editable::installed_event(
                    serde_json::json!({"phase":"owner_discovery","warm":warm}),
                );
                Ok(m)
            }
            Err(_) => Self::uncached(p),
        }
    }
    fn uncached(p: &Profile) -> Result<Self> {
        let _tim = crate::worker::clock::span("cold_discovery");
        ensure!(
            p.compiler.is_absolute()
                && p.cc.is_absolute()
                && p.prefixes.iter().all(|d| d.is_absolute())
                && p.flags
                    .iter()
                    .all(|f| matches!(f.as_str(), "-m64" | "-fuse-ld=lld"))
                && p.flags.iter().any(|f| f == "-fuse-ld=lld")
        );
        for k in [
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_DEBUG_OUTPUT",
            "GCC_EXEC_PREFIX",
            "COMPILER_PATH",
            "COLLECT_GCC",
            "LD_PROFILE",
        ] {
            ensure!(
                std::env::var_os(k).is_none(),
                "unsupported tool environment"
            );
        }
        let sysroot = absolute(&output(
            memo::cmd(&p.compiler).args(["--print", "sysroot"]),
        )?)?
        .canonicalize()?;
        let version = output(memo::cmd(&p.compiler).arg("-vV"))?;
        let host = version
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .context("rustc host")?;
        ensure!(host == crate::host::triple());
        let gcc = |arg: &str| {
            let mut cmd = memo::cmd(&p.cc);
            for d in &p.prefixes {
                cmd.arg("-B").arg(d);
            }
            cmd.args(&p.flags).arg(arg);
            output(&mut cmd)
        };
        let search = gcc("-print-search-dirs")?;
        let paths = search
            .lines()
            .find_map(|l| l.strip_prefix("programs: ="))
            .context("GCC program search path")?;
        let mut neg = BTreeSet::new();
        let prog = |name: &str, neg: &mut BTreeSet<PathBuf>| -> Result<PathBuf> {
            let result = absolute(&gcc(&format!("-print-prog-name={name}"))?)?;
            let id = stamp(&result)?;
            let mut found = false;
            for d in p
                .prefixes
                .iter()
                .cloned()
                .chain(std::env::split_paths(paths))
            {
                let f = d.join(name);
                if absent(&f)? {
                    neg.insert(f);
                } else if stamp(&f)? == id {
                    found = true;
                    break;
                } else {
                    bail!("unmodeled GCC candidate before selected program");
                }
            }
            ensure!(
                found,
                "selected GCC program not reached through search dirs"
            );
            Ok(result)
        };
        for d in p.prefixes.iter().cloned().chain(
            search
                .lines()
                .filter_map(|l| l.split_once(": =").map(|(_, v)| v))
                .flat_map(std::env::split_paths),
        ) {
            for name in ["specs", "liblto_plugin.so"] {
                memo::watch(d.join(name));
            }
        }
        for p in [
            "/var/lib/dpkg/status",
            "/var/lib/dpkg/info",
            "/var/lib/dpkg/updates",
            "/etc/dpkg/dpkg.cfg",
            "/etc/ld.so.cache",
            "/etc/ld.so.preload",
        ] {
            memo::watch(p.into());
        }
        let ld = prog("ld.lld", &mut neg)?;
        let collect = prog("collect2", &mut neg)?;
        let wrapper = prog("lto-wrapper", &mut neg)?;
        let plugin = absolute(&gcc("-print-file-name=liblto_plugin.so")?)?;
        let plugin_canon = plugin.canonicalize()?;
        // GCC's plugin-file lookup is distinct from its executable lookup.
        for prefix in &p.prefixes {
            let candidate = prefix.join("liblto_plugin.so");
            if absent(&candidate)? {
                neg.insert(candidate);
            } else {
                ensure!(
                    candidate.canonicalize()? == plugin_canon,
                    "unmodeled earlier GCC plugin candidate"
                );
                break;
            }
        }
        // Use -###, not an actual link. Confirm normal driver dispatch agrees with
        // the query, even when GCC spells the plugin through its libexec alias.
        let mut cmd = memo::cmd(&p.cc);
        for d in &p.prefixes {
            cmd.arg("-B").arg(d);
        }
        let o = cmd
            .args(&p.flags)
            .args(["-###", "-x", "assembler", "/dev/null", "-o", "/dev/null"])
            .output()?;
        ensure!(o.status.success());
        let diag = String::from_utf8(o.stderr)?;
        let dispatch = diag
            .lines()
            .find(|l| l.split_whitespace().next() == collect.to_str())
            .context("GCC dry run did not dispatch expected collect2")?;
        let words: Vec<_> = dispatch
            .split_whitespace()
            .map(|s| s.trim_matches('"'))
            .collect();
        let dry_plugin = absolute(
            words
                .windows(2)
                .find(|a| a[0] == "-plugin")
                .context("plugin not identified")?[1],
        )?;
        ensure!(
            dry_plugin.canonicalize()? == plugin_canon
                && words.iter().any(|w| w
                    .strip_prefix("-plugin-opt=")
                    .is_some_and(|s| Path::new(s) == wrapper))
        );
        let sdk_lld = child_selection(&ld)?;
        ensure!(
            sdk_lld.canonicalize()?.starts_with(&sysroot),
            "linker delegate outside installed sysroot"
        );
        let loader = interp(&p.compiler)?;
        let mut sdk = BTreeSet::new();
        let mut rt = BTreeSet::new();
        let drivers = vec![p.cc.clone(), collect, wrapper, dry_plugin.clone()];
        let mut deps = drivers.clone();
        deps.extend([ld.clone(), sdk_lld.clone(), p.compiler.clone()]);
        for exe in &deps {
            if exe != &dry_plugin {
                ensure!(
                    interp(exe)?.canonicalize()? == loader.canonicalize()?,
                    "different ELF interpreter"
                );
            }
            let o = memo::cmd(&loader)
                .env("LC_ALL", "C")
                .env("LD_DEBUG", "libs")
                .arg("--list")
                .arg(exe)
                .output()?;
            ensure!(o.status.success(), "loader selection refused");
            let trace = String::from_utf8(o.stderr)?;
            for l in trace.lines() {
                if let Some((_, f)) = l.split_once("trying file=") {
                    let f = absolute(f.trim())?;
                    if absent(&f)? {
                        neg.insert(f);
                    }
                }
                if let Some((_, f)) = l.split_once("search cache=") {
                    rt.insert(absolute(f.trim())?);
                }
            }
            let lines = String::from_utf8(o.stdout)?;
            for l in lines.lines() {
                // The loader may also list the program itself, without a name.
                if l.contains("linux-vdso.so.") || l.trim_start().starts_with("(0x") {
                    continue;
                }
                let s = l
                    .split_once("=>")
                    .map_or(l, |v| v.1)
                    .split_whitespace()
                    .next()
                    .context("empty loader result")?;
                let path = absolute(s)?;
                if path.canonicalize()?.starts_with(&sysroot) {
                    sdk.insert(path);
                } else {
                    rt.insert(path);
                }
            }
        }
        let preload = PathBuf::from("/etc/ld.so.preload");
        ensure!(absent(&preload)?, "preload file present");
        neg.insert(preload);
        sdk.insert(sdk_lld);
        let owner = output(memo::cmd("dpkg-query").arg("-S").arg(p.cc.canonicalize()?))?;
        let package = owner.split_once(": ").context("package owner")?.0;
        let package = output(memo::cmd("dpkg-query").args([
            "-W",
            "-f=${binary:Package} ${Version}",
            package,
        ]))?;
        let vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let mut vars = vars;
        vars.sort();
        let profile = Blob::of(&(
            "kiri/gnu-tool-selection/1",
            &p.compiler,
            &p.cc,
            &p.prefixes,
            &p.flags,
            version,
            &package,
            &search,
            &vars,
        ))?;
        let libdir = absolute(&output(
            memo::cmd(&p.compiler).args(["--print", "target-libdir"]),
        )?)?;
        ensure!(libdir == sysroot.join(crate::host::rustlib()).join("lib"));
        let searchdirs = std::env::split_paths(
            search
                .lines()
                .find_map(|s| s.strip_prefix("libraries: ="))
                .context("GCC libraries")?,
        )
        .collect();
        Ok(Self {
            libdir,
            searchdirs,
            sysroot,
            compiler: p.compiler.clone(),
            selected_ld: ld,
            loader,
            sdk: sdk.into_iter().collect(),
            drivers,
            runtime: rt.into_iter().collect(),
            negatives: neg.into_iter().collect(),
            package,
            profile,
        })
    }
    /// Per-unit verification of these nominations only. The caller must qualify
    /// actual driver argv, plugin activation, linker-wrapper exec and other reads.
    pub fn nominations(&self) -> MutableSelection<'_> {
        MutableSelection {
            sysroot: &self.sysroot,
            compiler: &self.compiler,
            sdk_files: &self.sdk,
            linker: &self.selected_ld,
            driver_tools: &self.drivers,
            loader: &self.loader,
            runtime_files: &self.runtime,
            negatives: &self.negatives,
        }
    }
    #[cfg(test)]
    fn selected_component(&self) -> Result<super::runtime_identity::Identity> {
        super::runtime_identity::mutable_current(self.nominations())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::{io::Write, time::Instant};
    #[test]
    #[ignore = "native installed GNU SDK profile control"]
    fn normal_install() -> Result<()> {
        let compiler = absolute(&std::env::var("CONTROL_COMPILER")?)?;
        let cc = absolute(&std::env::var("CONTROL_CC")?)?;
        let sys = absolute(&output(memo::cmd(&compiler).args(["--print", "sysroot"]))?)?;
        let host = output(memo::cmd(&compiler).arg("-vV"))?
            .lines()
            .find_map(|s| s.strip_prefix("host: "))
            .context("host")?
            .to_owned();
        let sdk = sys.join("lib/rustlib").join(host).join("bin/gcc-ld");
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            compiler,
            cc,
            prefixes: vec![tmp.path().into(), sdk],
            flags: crate::host::lld_driver_flags(),
        };
        let start = Instant::now();
        let m = Manifest::discover(&profile)?;
        let discovery = start.elapsed();
        let t = Instant::now();
        let id = m.selected_component()?;
        let capture = t.elapsed();
        let t = Instant::now();
        id.digest()?;
        let recheck = t.elapsed();
        let candidate = tmp.path().join("liblto_plugin.so");
        fs::copy(m.drivers.last().context("missing plugin")?, &candidate)?;
        ensure!(id.digest().is_err(), "earlier plugin was not invalidated");
        fs::remove_file(candidate)?;
        let shadow = tmp.path().join("ld.lld");
        std::os::unix::fs::symlink(&m.selected_ld, &shadow)?;
        assert!(id.digest().is_err());
        let n = Manifest::discover(&profile)?;
        assert_eq!(n.selected_ld, shadow);
        let prior = n.selected_component()?;
        fs::remove_file(&shadow)?;
        fs::copy(&m.selected_ld, &shadow)?;
        fs::OpenOptions::new()
            .append(true)
            .open(&shadow)?
            .write_all(b"changed")?;
        assert!(prior.digest().is_err());
        println!("build_selection_us={} mutable_capture_us={} unit_recheck_us={} sdk={} runtime={} tools={} negatives={} package={} profile_hash={} earlier_rejected=true changed_tool_rejected=true",discovery.as_micros(),capture.as_micros(),recheck.as_micros(),m.sdk.len(),m.runtime.len(),m.drivers.len(),m.negatives.len(),m.package,m.profile.hash);
        Ok(())
    }
}
