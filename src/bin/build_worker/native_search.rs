//! Positive AND preceding-negative selection of native library operands. This is
//! an input component, not authorization for a complete linker or compiler job.
//! Caller holds the directory namespace and selected files stable through use.
#[path = "group_search.rs"]
pub(crate) mod group_search;
use anyhow::{ensure, Context, Result};
use cargo_kiri::Blob;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
enum Request {
    Named(String, bool),
    Exact(String),
    Archive(PathBuf),
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct SearchPlan {
    dirs: Vec<PathBuf>,
    requests: Vec<Request>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct Selected {
    path: PathBuf,
    mode: u32,
    bytes: Blob,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct Row {
    absent: Vec<PathBuf>,
    selected: Selected,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct SearchSnapshot {
    plan: SearchPlan,
    rows: Vec<Row>,
}
fn basename(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && n.bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        && n.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._+".contains(&c))
}
fn absolute(n: &str) -> Result<PathBuf> {
    let p = Path::new(n);
    ensure!(
        p.is_absolute()
            && p.as_os_str().len() <= 4096
            && p.components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
            && !n.contains("//")
            && !n.contains("/./")
            && !n.ends_with("/.")
            && !n.ends_with('/'),
        "nonliteral path"
    );
    Ok(p.into())
}
fn pinned_dir(p: &Path) -> Result<()> {
    ensure!(
        p.is_dir() && p.canonicalize()?.as_os_str() == p.as_os_str(),
        "missing, symlink or ambiguous library root"
    );
    Ok(())
}
fn archive(p: &Path) -> bool {
    matches!(p.extension().and_then(|v| v.to_str()), Some("a" | "rlib"))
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
fn member(p: &Path) -> Result<Option<Selected>> {
    pinned_dir(p.parent().context("missing root")?)?;
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        m.is_file() && m.len() <= 512 << 20,
        "unsupported library candidate"
    );
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(p)?;
    ensure!(stamp(&m) == stamp(&f.metadata()?));
    let mut magic = [0; 8];
    f.read_exact(&mut magic)?;
    // A shared object or a script of that name *wins* a dynamic search. Do not
    // skip it and falsely choose a later archive. Thin members have other inputs.
    ensure!(
        archive(p) && magic == *b"!<arch>\n",
        "not a self-contained regular archive (shared object, script, thin or malformed)"
    );
    f.seek(SeekFrom::Start(0))?;
    let bytes = Blob::read(&mut f)?;
    ensure!(stamp(&m) == stamp(&f.metadata()?) && stamp(&m) == stamp(&fs::symlink_metadata(p)?));
    Ok(Some(Selected {
        path: p.into(),
        mode: m.mode() & 0o7777,
        bytes,
    }))
}
impl SearchPlan {
    /// Component API for a checked driver's *complete ordered search operands*.
    /// All -L roots participate, including ones spelled after a request. Explicit
    /// roots only: an unresolved request is NOT a claim that defaults have no match.
    pub(super) fn from_search_operands(a: &[String]) -> Result<Self> {
        ensure!(a.len() <= 2048);
        let mut dirs = vec![];
        let mut requests = vec![];
        let mut dynamic = true;
        let mut i = 0;
        while i < a.len() {
            let s = &a[i];
            i += 1;
            match s.as_str() {
                "-Bstatic" | "-static" => {
                    dynamic = false;
                    continue;
                }
                "-Bdynamic" => {
                    dynamic = true;
                    continue;
                }
                _ => {}
            }
            let (k, v) = if s == "-L" || s == "-l" || s == "--library-path" || s == "--library" {
                let v = a.get(i).context("missing library operand")?;
                i += 1;
                (
                    if s == "-L" || s == "--library-path" {
                        'L'
                    } else {
                        'l'
                    },
                    v.as_str(),
                )
            } else if let Some(v) = s
                .strip_prefix("-L")
                .or_else(|| s.strip_prefix("--library-path="))
            {
                ('L', v)
            } else if let Some(v) = s
                .strip_prefix("-l")
                .or_else(|| s.strip_prefix("--library="))
            {
                ('l', v)
            } else {
                let p = absolute(s)?;
                ensure!(
                    archive(&p) && basename(p.file_name().and_then(|v| v.to_str()).unwrap_or("")),
                    "not an explicit archive"
                );
                requests.push(Request::Archive(p));
                continue;
            };
            if k == 'L' {
                dirs.push(absolute(v)?)
            } else if let Some(n) = v.strip_prefix(':') {
                ensure!(basename(n) && archive(Path::new(n)));
                requests.push(Request::Exact(n.into()))
            } else {
                ensure!(basename(v) && v.len() <= 248);
                requests.push(Request::Named(v.into(), dynamic))
            }
        }
        ensure!(dirs.len() <= 64 && !requests.is_empty() && requests.len() <= 128);
        Ok(Self { dirs, requests })
    }
    /// Strict full final argv (excluding argv0), deliberately much smaller than
    /// GNU ld's grammar. Unknown options, scripts, implicit searches, -T, -R,
    /// plugins, sysroots and response files fail, not silently stripped.
    pub(super) fn from_explicit_lld(a: &[String]) -> Result<Self> {
        ensure!(a.len() < 2048);
        let mut ops = vec![];
        let (mut isolated, mut no_deps, mut output) = (false, false, false);
        let mut i = 0;
        while i < a.len() {
            let s = &a[i];
            i += 1;
            match s.as_str() {
                "-flavor" => {
                    ensure!(i == 1 && a.get(i).map(String::as_str) == Some("gnu"));
                    i += 1
                }
                "--nostdlib" | "-nostdlib" => isolated = true,
                "--no-dependent-libraries" => no_deps = true,
                "-o" => {
                    ensure!(!output);
                    absolute(a.get(i).context("missing output")?)?;
                    i += 1;
                    output = true
                }
                "-m" => {
                    ensure!(matches!(
                        a.get(i).map(String::as_str),
                        Some("elf_x86_64" | "aarch64linux")
                    ));
                    i += 1
                }
                "-e" => {
                    ensure!(basename(a.get(i).context("entry symbol")?));
                    i += 1
                }
                "--gc-sections" | "--build-id" | "--eh-frame-hdr" => (),
                "-l" | "-L" | "--library" | "--library-path" => {
                    ops.push(s.clone());
                    ops.push(a.get(i).context("operand")?.clone());
                    i += 1
                }
                _ if s.starts_with('/') && s.ends_with(".o") => {
                    let p = absolute(s)?;
                    let mut b = [0; 18];
                    File::open(p)?.read_exact(&mut b)?;
                    ensure!(
                        &b[..6] == b"\x7fELF\x02\x01" && b[16..18] == [1, 0],
                        "not an ELF relocatable"
                    )
                }
                _ if s.starts_with("-L/")
                    || s.starts_with("--library-path=")
                    || s.starts_with("--library=")
                    || matches!(s.as_str(), "-Bstatic" | "-static" | "-Bdynamic")
                    || s.starts_with('/') =>
                {
                    ops.push(s.clone())
                }
                _ => anyhow::bail!("unmodeled linker syntax; use separated -l in strict full mode"),
            }
        }
        ensure!(
            isolated && no_deps && output,
            "explicit search scope and output required"
        );
        Self::from_search_operands(&ops)
    }
    pub(super) fn observe(&self) -> Result<SearchSnapshot> {
        for p in &self.dirs {
            pinned_dir(p)?
        }
        let mut rows = vec![];
        let mut total = 0u64;
        for req in &self.requests {
            let candidates = match req {
                Request::Archive(p) => vec![p.clone()],
                Request::Exact(n) => self.dirs.iter().map(|d| d.join(n)).collect(),
                Request::Named(n, dynamic) => {
                    let mut v = vec![];
                    for d in &self.dirs {
                        if *dynamic {
                            v.push(d.join(format!("lib{n}.so")))
                        }
                        v.push(d.join(format!("lib{n}.a")))
                    }
                    v
                }
            };
            let mut absent = vec![];
            let mut found = None;
            for p in candidates {
                if let Some(f) = member(&p)? {
                    found = Some(f);
                    break;
                }
                absent.push(p)
            }
            let selected = found.context("no selected archive in explicit roots")?;
            total += selected.bytes.size;
            ensure!(total <= 1 << 30);
            rows.push(Row { absent, selected })
        }
        Ok(SearchSnapshot {
            plan: self.clone(),
            rows,
        })
    }
}
impl SearchSnapshot {
    pub(super) fn matches_link_depfile(&self, paths: &[PathBuf]) -> bool {
        let actual = paths.iter().filter(|p| archive(p)).collect::<BTreeSet<_>>();
        let wanted = self
            .rows
            .iter()
            .map(|r| &r.selected.path)
            .collect::<BTreeSet<_>>();
        actual == wanted
    }
    pub(super) fn current(&self, plan: &SearchPlan) -> Result<bool> {
        Ok(plan == &self.plan && plan.observe()? == *self)
    }
    pub(super) fn component(&self) -> Result<Blob> {
        Blob::of(&("native-library-selection/1", self))
    }
}

#[cfg(test)]
#[path = "native_search_tests.rs"]
mod tests;
