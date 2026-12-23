//! Selection component for already authenticated GNU-flavor ELF LLD invocations.
//! Caller holds every returned path/negative stable through use, and independently
//! binds the compiler, linker/plugin, generated operands, objects and runtime.
use super::tool_cache::stamp;
use anyhow::{bail, ensure, Context, Result};
use cargo_kiri::Blob;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
fn basename(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && n.bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        && n.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._+".contains(&c))
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct Edge {
    operand: String,
    parent: Option<PathBuf>,
    as_needed: bool,
    whole_archive: bool,
    absent: Vec<PathBuf>,
    path: PathBuf,
    resolved: PathBuf,
    mode: u32,
    blob: Blob,
}
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Groups {
    ordered_argv: Vec<String>,
    plugin_inputs: Vec<(PathBuf, PathBuf, u32, Blob)>,
    dirs: Vec<PathBuf>,
    cwd: PathBuf,
    edges: Vec<Edge>,
}
#[derive(Clone, Debug)]
enum Op {
    Named(String),
    Exact(String),
    File(PathBuf),
    Bare(String),
}
fn path(s: &str) -> Result<PathBuf> {
    ensure!(s.starts_with('/') && s.len() < 4096 && !s.contains(['\0', '\n', '$', '*', '?', '\\']));
    Ok(s.into())
}
fn lib(s: &str) -> Result<Op> {
    if let Some(n) = s.strip_prefix(':') {
        ensure!(basename(n));
        Ok(Op::Exact(n.into()))
    } else {
        ensure!(basename(s));
        Ok(Op::Named(s.into()))
    }
}
fn script(data: &[u8]) -> Result<Vec<(String, bool)>> {
    ensure!(data.len() <= 65536 && data.is_ascii());
    let mut i = 0;
    let mut toks = Vec::new();
    while i < data.len() {
        if data[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if data[i..].starts_with(b"/*") {
            let n = data[i + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .context("unterminated script comment")?;
            i += n + 4;
            continue;
        }
        let start = i;
        if matches!(data[i], b'(' | b')') {
            i += 1
        } else {
            while i < data.len()
                && (data[i].is_ascii_alphanumeric() || b"/.-_+:".contains(&data[i]))
                && !data[i..].starts_with(b"/*")
            {
                i += 1
            }
        }
        ensure!(
            i > start && toks.len() < 1024,
            "unsupported linker script token"
        );
        toks.push(std::str::from_utf8(&data[start..i])?);
    }
    let mut t = toks.as_slice();
    if t.starts_with(&["OUTPUT_FORMAT", "(", "elf64-x86-64", ")"]) {
        t = &t[4..]
    }
    ensure!(
        t.starts_with(&["GROUP", "("]) && t.last() == Some(&")"),
        "unsupported linker script grammar"
    );
    let mut out = vec![];
    let mut inside = false;
    let mut count = 0;
    let mut j = 2;
    while j < t.len() - 1 {
        let v = t[j];
        j += 1;
        if v == "AS_NEEDED" {
            ensure!(!inside && t.get(j) == Some(&"("));
            inside = true;
            count = 0;
            j += 1;
            continue;
        }
        if v == ")" {
            ensure!(inside && count > 0);
            inside = false;
            continue;
        }
        ensure!(
            !matches!(
                v,
                "(" | "INCLUDE" | "SEARCH_DIR" | "INPUT" | "GROUP" | "OUTPUT_FORMAT" | "SECTIONS"
            ) && (v.starts_with('/') || v.starts_with("-l") || basename(v)),
            "unsupported GROUP operand"
        );
        out.push((v.to_owned(), inside));
        count += 1
    }
    ensure!(!inside && !out.is_empty());
    Ok(out)
}
// A hint can nominate paths to look up, never their digests. Only reuse a
// digest returned by the authenticated build owner for this exact generation.
// Search, header/type checks, script reads, resolved bindings, and all prior
// absences are still evaluated on every pass; a generation miss hashes the fd.
#[derive(Default)]
pub(crate) struct NativeBytes(
    std::collections::BTreeMap<(PathBuf, crate::worker::tool_cache::Stamp), Blob>,
);
impl NativeBytes {
    pub(crate) fn for_hint(external: &[PathBuf], sysroot: &Path, drivers: &[PathBuf]) -> Self {
        let mut keys = BTreeSet::new();
        for p in external.iter().chain(drivers) {
            let Ok(r) = p.canonicalize() else { continue };
            if !(r.starts_with(sysroot.join("lib"))
                || r.starts_with("/usr/lib")
                || r.starts_with("/usr/lib64")
                || r.starts_with("/usr/libexec"))
            {
                continue;
            }
            let Ok(md) = r.metadata() else { continue };
            if md.is_file() {
                keys.insert((r, crate::worker::tool_cache::stamp(&md)));
            }
        }
        let keys = keys.into_iter().collect::<Vec<_>>();
        if keys.is_empty() {
            return Self::default();
        }
        let Ok(rows) = crate::worker::tool_cache::request(&keys) else {
            return Self::default();
        };
        Self(
            keys.into_iter()
                .zip(rows)
                .filter_map(|(k, b)| b.map(|x| (k, x)))
                .collect(),
        )
    }
    fn get(&self, r: &Path, m: &fs::Metadata) -> Option<Blob> {
        self.0
            .get(&(r.to_owned(), crate::worker::tool_cache::stamp(m)))
            .cloned()
    }
}
fn tool_file(cache: &NativeBytes, cwd: &Path, s: &str) -> Result<(PathBuf, PathBuf, u32, Blob)> {
    let p = cwd.join(s);
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&p)?;
    let md = f.metadata()?;
    ensure!(md.is_file());
    let r = p.canonicalize()?;
    let b = if let Some(b) = cache.get(&r, &md) {
        b
    } else {
        let _t = crate::worker::clock::span("plugin_hash");
        crate::worker::clock::bytes("plugin_hash", md.len());
        Blob::read(&f)?
    };
    ensure!(
        stamp(&md) == stamp(&f.metadata()?)
            && stamp(&md) == stamp(&p.metadata()?)
            && p.canonicalize()? == r
    );
    Ok((p, r, md.mode() & 0o7777, b))
}
impl Groups {
    /// Full actual LLD argv (without argv0). No compiler flags or reconstructed
    /// dry-run args. This parser recognizes the owner profile's other flags only
    /// to classify their arity; caller authenticates their values and effects.
    pub(crate) fn resolve(cwd: &Path, a: &[String]) -> Result<Self> {
        Self::resolve_with(cwd, a, &NativeBytes::default())
    }
    pub(crate) fn resolve_with(cwd: &Path, a: &[String], cache: &NativeBytes) -> Result<Self> {
        let _group = crate::worker::clock::span("ordered_search");
        ensure!(cwd.is_absolute() && cwd.canonicalize()? == cwd && a.len() <= 8192);
        let search_dir = |s: &str| -> Result<PathBuf> {
            ensure!(
                !s.is_empty() && !s.starts_with('=') && !s.starts_with("$SYSROOT"),
                "unresolved linker sysroot substitution"
            );
            Ok(cwd.join(s))
        };
        let mut dirs = vec![];
        let mut ops = vec![];
        let (mut dyn_, mut needed, mut whole) = (true, false, false);
        let mut plugin_inputs = Vec::new();
        let mut stack = Vec::new();
        let mut i = 0;
        while i < a.len() {
            let s = &a[i];
            i += 1;

            let mut next = || -> Result<&str> {
                let v = a.get(i).context("missing operand")?;
                i += 1;
                Ok(v)
            };
            match s.as_str() {
                "--whole-archive" | "--no-whole-archive" => whole = s == "--whole-archive",
                "--push-state" => stack.push((dyn_, needed, whole)),
                "--pop-state" => {
                    (dyn_, needed, whole) = stack.pop().context("missing saved linker state")?
                }
                "-flavor" | "-m" | "-e" | "-z" => {
                    next()?;
                }
                "--as-needed" => needed = true,
                "--no-as-needed" => needed = false,
                "-Bstatic" | "-static" => dyn_ = false,
                "-Bdynamic" => dyn_ = true,
                "-L" | "--library-path" => dirs.push(search_dir(next()?)?),
                "-l" | "--library" => ops.push((lib(next()?)?, dyn_, needed, whole)),
                "-o" | "--output" | "-dynamic-linker" | "--dynamic-linker" => {
                    next()?;
                }
                "-plugin" | "--plugin" => {
                    plugin_inputs.push(tool_file(cache, cwd, next()?)?);
                }
                // A script/response/plugin can itself read more files. Forward
                // it unchanged; its top-level bytes alone cannot prove closure.
                "-T"
                | "--script"
                | "--version-script"
                | "--dynamic-list"
                | "--retain-symbols-file"
                | "--symbol-ordering-file" => bail!("unbound auxiliary linker file: {}", next()?),
                "-Map" | "--Map" | "--reproduce" | "--why-extract" => {
                    bail!("undeclared auxiliary linker output")
                }
                _ if s.starts_with("-L") && s.len() > 2 => dirs.push(search_dir(&s[2..])?),
                _ if s.starts_with("--library-path=") => dirs.push(search_dir(&s[15..])?),
                _ if s.starts_with("-l") && !s[2..].contains('-') => {
                    ops.push((lib(&s[2..])?, dyn_, needed, whole))
                }
                _ if s.starts_with("--library=") => ops.push((lib(&s[10..])?, dyn_, needed, whole)),
                _ if s.starts_with("--dependency-file=/")
                    || s.starts_with("-plugin-opt=-fresolution=/") => {}
                _ if s.starts_with("-plugin-opt=/") => {
                    plugin_inputs.push(tool_file(cache, cwd, &s[12..])?)
                }
                _ if s.starts_with('@')
                    || s.starts_with("-T")
                    || s.contains("=@")
                    || s.starts_with("-Wl,@") =>
                {
                    bail!("unresolved indirect linker input: {s}")
                }
                _ if s.starts_with("--script=")
                    || s.starts_with("--version-script=")
                    || s.starts_with("--dynamic-list=")
                    || s.starts_with("--plugin=")
                    || s.starts_with("--load-pass-plugin=") =>
                {
                    bail!("unbound auxiliary linker input: {s}")
                }
                _ if s.starts_with("--Map=")
                    || s.starts_with("-Map=")
                    || s.starts_with("--reproduce=")
                    || s.starts_with("--why-extract=") =>
                {
                    bail!("undeclared auxiliary linker output: {s}")
                }
                _ if s.starts_with('/') => {
                    let p = path(s)?;
                    if p.extension().is_some_and(|x| x == "a" || x == "rlib") {
                        ops.push((Op::File(p), dyn_, needed, whole))
                    } else {
                        ensure!(
                            p.extension().is_some_and(|x| x == "o"),
                            "unsupported positional input"
                        )
                    }
                }
                _ => {
                    let value = s.split_once('=').map_or(s.as_str(), |v| v.1);
                    if value.contains('/') || value.starts_with('@') || cwd.join(value).exists() {
                        bail!("unresolved linker file operand: {value}")
                    }
                }
            }
        }
        ensure!(dirs.len() <= 128 && ops.len() <= 1024);
        let mut g = Self {
            cwd: cwd.into(),
            ordered_argv: a.to_vec(),
            plugin_inputs,
            dirs,
            edges: vec![],
        };
        let mut bytes = 0;
        for (op, d, n, whole) in ops {
            g.walk(
                cache,
                op,
                d,
                n,
                whole,
                None,
                &mut BTreeSet::new(),
                &mut bytes,
            )?
        }
        Ok(g)
    }
    fn walk(
        &mut self,
        cache: &NativeBytes,
        op: Op,
        dynamic: bool,
        needed: bool,
        whole: bool,
        parent: Option<&Path>,
        active: &mut BTreeSet<PathBuf>,
        total: &mut u64,
    ) -> Result<()> {
        ensure!(active.len() < 8 && self.edges.len() < 2048);
        let mut tries = vec![];
        let operand = match op {
            Op::Named(n) => {
                for d in &self.dirs {
                    if dynamic {
                        tries.push(d.join(format!("lib{n}.so")))
                    }
                    tries.push(d.join(format!("lib{n}.a")))
                }
                format!("-l{n}")
            }
            Op::Exact(n) => {
                tries.extend(self.dirs.iter().map(|d| d.join(&n)));
                format!("-l:{n}")
            }
            Op::File(p) => {
                tries.push(p.clone());
                p.to_str().context("path")?.into()
            }
            Op::Bare(n) => {
                ensure!(basename(&n));
                tries.push(
                    parent
                        .context("missing script")?
                        .parent()
                        .context("no parent")?
                        .join(&n),
                );
                tries.push(self.cwd.join(&n));
                tries.extend(self.dirs.iter().map(|d| d.join(&n)));
                n
            }
        };
        let mut absent = vec![];
        let mut selected = None;
        for p in tries {
            match fs::metadata(&p) {
                Ok(m) => {
                    ensure!(m.is_file(), "non-regular candidate");
                    selected = Some((p, m));
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                    ensure!(
                        fs::symlink_metadata(&p)
                            .is_err_and(|e| e.raw_os_error() == Some(libc::ENOENT)),
                        "dangling candidate"
                    );
                    absent.push(p)
                }
                Err(e) => return Err(e.into()),
            }
        }
        let (p, md) = selected.context("unresolved candidate or implicit default search")?;
        ensure!(md.len() <= 512 << 20);
        *total += md.len();
        ensure!(*total <= 2 << 30);
        let resolved = p.canonicalize()?;
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&p)?;
        ensure!(stamp(&f.metadata()?) == stamp(&md));
        let mut prefix = [0; 64];
        let n = f.read(&mut prefix)?;
        let mut children = None;
        if prefix.starts_with(b"!<arch>\n") {
            ensure!(n >= 8)
        } else if prefix.starts_with(b"\x7fELF") {
            ensure!(
                n >= 64 && prefix[4..7] == [2, 1, 1] && prefix[16..20] == [3, 0, 62, 0],
                "not x86_64 ET_DYN"
            )
        } else {
            ensure!(md.len() <= 65536 && !prefix.starts_with(b"!<thin>"));
            f.seek(SeekFrom::Start(0))?;
            let mut b = vec![];
            (&mut f).take(65537).read_to_end(&mut b)?;
            children = Some(script(&b)?)
        }
        f.seek(SeekFrom::Start(0))?;
        let blob = if let Some(b) = cache.get(&resolved, &md) {
            b
        } else {
            let kind = if resolved.starts_with("/usr") {
                "system_lib_hash"
            } else if resolved.components().any(|c| c.as_os_str() == "rustlib") {
                "sdk_archive_hash"
            } else {
                "other_archive_hash"
            };
            let _t = crate::worker::clock::span(kind);
            crate::worker::clock::bytes(kind, md.len());
            Blob::read(&mut f)?
        };
        ensure!(
            stamp(&md) == stamp(&f.metadata()?)
                && stamp(&md) == stamp(&fs::metadata(&p)?)
                && resolved == p.canonicalize()?
        );
        self.edges.push(Edge {
            operand,
            parent: parent.map(Path::to_owned),
            as_needed: needed,
            whole_archive: whole,
            absent,
            path: p.clone(),
            resolved: resolved.clone(),
            mode: md.mode() & 0o7777,
            blob,
        });
        if let Some(ch) = children {
            ensure!(active.insert(resolved.clone()), "cyclic GROUP");
            for (s, asc) in ch {
                let op = if s.starts_with('/') {
                    Op::File(path(&s)?)
                } else if let Some(n) = s.strip_prefix("-l") {
                    lib(n)?
                } else {
                    ensure!(!s.starts_with('-') && basename(&s));
                    Op::Bare(s)
                };
                self.walk(
                    cache,
                    op,
                    dynamic,
                    needed || asc,
                    whole,
                    Some(&p),
                    active,
                    total,
                )?
            }
            active.remove(&resolved);
        }
        Ok(())
    }
    pub(crate) fn component(&self) -> Result<Blob> {
        {
            let _t = crate::worker::clock::span("group_key");
            Blob::of(&("native/elf-lld-group-search/2", self))
        }
    }
    /// Cross-check the positive library/script set, ignoring only unrelated object
    /// inputs (which must be checked by the owner's generated/explicit guards).
    pub(crate) fn joins(&self, external: &[PathBuf]) -> Result<bool> {
        let _t = crate::worker::clock::span("join_external");
        let seen = self
            .edges
            .iter()
            .map(|e| e.resolved.clone())
            .collect::<BTreeSet<_>>();
        let mut actual = BTreeSet::new();
        for p in external {
            ensure!(p.is_absolute());
            if p.extension().is_some_and(|x| x == "o") {
                continue;
            }
            actual.insert(p.canonicalize()?);
        }
        Ok(actual == seen)
    }
    pub(crate) fn absences(&self) -> impl Iterator<Item = &Path> {
        self.edges
            .iter()
            .flat_map(|e| e.absent.iter().map(PathBuf::as_path))
    }
    pub(crate) fn selections(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.edges
            .iter()
            .map(|e| (e.path.as_path(), e.resolved.as_path()))
    }
}

#[cfg(test)]
#[path = "group_search_tests.rs"]
mod tests;
