//! Folders that differ between two checkouts of the same work: the target directory, the
//! Cargo home, the toolchain and the directory a command runs in.
//!
//! Keys, lists, dep-info and messages name them by a symbol. After a run the outputs are
//! searched for the real folders. One that is found is *bound*: its real path joins the
//! key, because the result only belongs there. The outputs are never changed.
//!
//! A search only finds what is written as text, and a program can do anything with a path.
//! So the folders that a command was told are bound before the run, whatever the search
//! finds: see `Action::belongs`. What only the run tells is in `Action::used`.
use super::{
    digest,
    executor::{Request, Text},
    rustc::values,
};
use crate::Blob;
use anyhow::Result;
use memchr::memmem::{self, Finder};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

/// The names of bound folders. One with REMAPPED binds only what the compiler writes instead.
pub type Bound = BTreeSet<String>;

const REMAPPED: &str = " remapped";

struct Place {
    name: &'static str,
    path: Vec<u8>,
    /// Finds it. To make this takes longer than to use it on an argument.
    find: Finder<'static>,
    /// Where links lead. Programs may record this form instead.
    real: Vec<u8>,
    /// What the compiler writes instead, if an option replaces a folder around it.
    remapped: BTreeSet<Vec<u8>>,
    /// The first two, and the last, as bitcode may hold them.
    shifted: [Vec<Vec<u8>>; 2],
}
pub struct Places {
    /// Longest path first, because one is often inside another.
    all: Vec<Place>,
    /// Folders whose path cannot have a symbol. They are part of every key.
    fixed: Vec<(&'static str, OsString)>,
    /// What `--remap-path-prefix` replaces, and by what.
    remaps: Vec<[PathBuf; 2]>,
    /// The compiler never writes a replaced path in its first form.
    everywhere: bool,
}

impl Places {
    /// `out` is where the outputs go, somewhere in the target directory.
    pub fn new(request: &Request, out: &Path, toolchain: &Path) -> Self {
        let target = out
            .ancestors()
            .find(|d| d.join("CACHEDIR.TAG").exists() || d.join(".rustc_info.json").exists());
        let home = request.cargo_home();
        let (mut all, mut fixed) = (Vec::new(), Vec::new());
        let remaps: Vec<_> = values(&request.args, "--remap-path-prefix")
            .into_iter()
            .filter_map(|v| {
                let at = v.as_bytes().iter().rposition(|b| *b == b'=')?;
                let (from, to) = v.as_bytes().split_at(at);
                Some([from, &to[1..]].map(|p| PathBuf::from(OsStr::from_bytes(p))))
            })
            .collect();
        for (name, p) in [
            ("target", target),
            ("home", home.as_deref()),
            ("toolchain", Some(toolchain)),
            ("directory", Some(&request.cwd)),
        ] {
            let Some(p) = p else { continue };
            let path = p.as_os_str().as_bytes().to_vec();
            // Written the same way in dep-info, in JSON and in shell-like text.
            let plain = path.starts_with(b"/")
                && path.len() > 1
                && !path.ends_with(b"/")
                && !path.iter().any(|c| {
                    c.is_ascii_whitespace() || c.is_ascii_control() || b"\"'\\#$:;,=".contains(c)
                });
            let Some(real) = p.canonicalize().ok().filter(|_| plain) else {
                fixed.push((name, p.into()));
                continue;
            };
            let real = real.into_os_string().into_vec();
            // If the option names the folder itself, the key has all there is to know.
            let remapped: BTreeSet<_> = [&path, &real]
                .into_iter()
                .flat_map(|p| remaps.iter().map(move |r| (OsStr::from_bytes(p), r)))
                .filter_map(|(p, [from, to])| Some((Path::new(p).strip_prefix(from).ok()?, to)))
                .filter(|(rest, _)| !rest.as_os_str().is_empty())
                .map(|(rest, to)| to.join(rest).into_os_string().into_vec())
                .collect();
            all.push(Place {
                name,
                shifted: [
                    BTreeSet::from([&path, &real])
                        .into_iter()
                        .flat_map(|p| shifted(p))
                        .collect(),
                    remapped.iter().flat_map(|p| shifted(p)).collect(),
                ],
                remapped,
                find: Finder::new(&path).into_owned(),
                path,
                real,
            });
        }
        all.sort_by_key(|p| std::cmp::Reverse((p.path.len(), p.path.clone())));
        all.dedup_by(|a, b| a.path == b.path);
        let scopes = values(&request.args, "--remap-path-scope");
        Self {
            all,
            fixed,
            remaps,
            everywhere: scopes.iter().all(|s| *s == "all"),
        }
    }
    /// Every selector and key of a command is made here, from its parts. Sets of paths
    /// belong in maps: their order would depend on where the folders are.
    pub fn key(&self, parts: &impl Serialize) -> Result<Blob> {
        let mut named = self.named(parts)?;
        named.sort_all_objects();
        let fixed = self.fixed.iter().map(|(name, p)| (name, Text::from(p)));
        digest::key(&(named, fixed.collect::<Vec<_>>()))
    }
    /// The key of a result that belongs to these bound folders.
    pub fn bind(&self, key: &Blob, bound: &Bound) -> Result<Blob> {
        let real: Vec<_> = self
            .all
            .iter()
            .filter(|p| bound.contains(p.name))
            .map(|p| {
                (
                    p.name,
                    Text::from(OsStr::from_bytes(&p.path)),
                    Text::from(OsStr::from_bytes(&p.real)),
                )
            })
            .collect();
        let remapped = |p: &&Place| bound.contains(&format!("{}{REMAPPED}", p.name));
        let instead = self.all.iter().filter(remapped);
        let instead: Vec<_> = instead.map(|p| (p.name, &p.remapped)).collect();
        // One this machine cannot name must not match one that was bound elsewhere.
        digest::key(&("kiri/places/3", key, bound, real, instead))
    }
    /// `value` as JSON, with symbols in every string.
    pub fn named(&self, value: &impl Serialize) -> Result<Value> {
        each(serde_json::to_value(value)?, &|t| self.name(t))
    }
    /// The reverse, for this machine's folders.
    pub fn located<T: DeserializeOwned>(&self, value: Value) -> Result<T> {
        let value = each(value, &|t| self.real(t))?;
        Ok(serde_json::from_value(value)?)
    }
    /// The same bytes with every folder replaced by its symbol. A NUL cannot occur
    /// in an argument, a variable or a path, so nothing else reads like one.
    pub fn name(&self, text: &[u8]) -> Vec<u8> {
        let mut text = text.to_vec();
        for p in &self.all {
            let (mut out, mut at) = (Vec::new(), 0);
            for i in p.find.find_iter(&text) {
                let end = i + p.path.len();
                let whole = text.get(end).is_none_or(|c| *c == b'/' || !in_path(*c));
                // Not the rest of a longer path: only a flag such as `-L` may be before it.
                let before = text[..i].iter().rev().take_while(|c| in_path(**c)).count();
                let before = &text[i - before..i];
                let flag = before.strip_prefix(b"-");
                let start = before.is_empty()
                    || flag.is_some_and(|f| f.iter().all(u8::is_ascii_alphabetic));
                if whole && start {
                    out.extend_from_slice(&text[at..i]);
                    out.extend_from_slice(format!("\0{}\0", p.name).as_bytes());
                    at = end;
                }
            }
            if at > 0 {
                out.extend_from_slice(&text[at..]);
                text = out;
            }
        }
        text
    }
    pub fn real(&self, text: &[u8]) -> Vec<u8> {
        let mut text = text.to_vec();
        for p in &self.all {
            let symbol = format!("\0{}\0", p.name);
            let mut out = Vec::with_capacity(text.len());
            let mut at = 0;
            for i in memmem::find_iter(&text, symbol.as_bytes()) {
                out.extend_from_slice(&text[at..i]);
                out.extend_from_slice(&p.path);
                at = i + symbol.len();
            }
            out.extend_from_slice(&text[at..]);
            text = out;
        }
        text
    }
    /// Add the folders that `bytes` contain.
    pub fn search(&self, bytes: &[u8], bound: &mut Bound) {
        Look::new(self, bound).at(bytes, true);
    }
    /// The digest of `file`, made while its contents are searched.
    pub fn read(&self, file: &File, bound: &mut Bound) -> Result<Blob> {
        Blob::read(Searching {
            file,
            look: Look::new(self, bound),
            window: vec![],
        })
    }
    /// Add the folders in a path that the compiler was told, as it may write that path.
    pub fn told(&self, path: &Path, bound: &mut Bound) {
        // The last option that fits counts.
        let instead = self.remaps.iter().rev().find_map(|[from, to]| {
            let rest = path.strip_prefix(from).ok()?;
            Some(match rest.as_os_str().is_empty() {
                true => to.clone(),
                false => to.join(rest),
            })
        });
        if instead.is_none() || !self.everywhere {
            self.search(path.as_os_str().as_bytes(), bound);
        }
        if let Some(p) = instead {
            self.search(p.as_os_str().as_bytes(), bound);
        }
    }
    pub fn all(&self) -> Bound {
        self.all.iter().map(|p| p.name.into()).collect()
    }
}
/// Whether a path goes on with `c`. The end of a symbol counts too.
fn in_path(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c >= 0x80 || b"/._-+@~%\0".contains(&c)
}
/// Change every string of a JSON value, also names in maps and `OsStr`, which serde writes
/// as `{"Unix":[bytes]}`.
fn each(value: Value, change: &impl Fn(&[u8]) -> Vec<u8>) -> Result<Value> {
    let text = |s: String| anyhow::Ok(String::from_utf8(change(s.as_bytes()))?);
    Ok(match value {
        Value::String(s) => Value::String(text(s)?),
        Value::Array(all) => {
            let all = all.into_iter().map(|v| each(v, change));
            Value::Array(all.collect::<Result<_>>()?)
        }
        Value::Object(all) => {
            let raw = all.get("Unix").filter(|_| all.len() == 1);
            // Only what is not UTF-8 is this, one number for each byte.
            let byte = |v: &Value| u8::try_from(v.as_u64()?).ok();
            let bytes =
                raw.and_then(|v| v.as_array()?.iter().map(byte).collect::<Option<Vec<_>>>());
            if let Some(b) = bytes {
                let bytes = Value::from(change(&b));
                return Ok(Value::Object(Map::from_iter([("Unix".into(), bytes)])));
            }
            let all = all
                .into_iter()
                .map(|(k, v)| Ok((text(k)?, each(v, change)?)));
            Value::Object(all.collect::<Result<_>>()?)
        }
        other => other,
    })
}
/// Older compilers compress the metadata of a macro library or a dylib like this.
const SNAPPY: &[u8] = b"\xff\x06\0\0sNaPpY";
const BITCODE: &[u8] = b"BC\xC0\xDE";

/// One search, over contents that arrive in parts.
struct Look<'a> {
    places: &'a Places,
    bound: &'a mut Bound,
    /// The longest text that is looked for.
    longest: usize,
    bitcode: bool,
}
impl<'a> Look<'a> {
    fn new(places: &'a Places, bound: &'a mut Bound) -> Self {
        let forms = |p: &'a Place| [&p.path, &p.real].into_iter().chain(&p.remapped);
        let lengths = places.all.iter().flat_map(forms).map(Vec::len);
        Self {
            places,
            bound,
            longest: lengths.max().unwrap_or(0).max(SNAPPY.len()),
            bitcode: false,
        }
    }
    /// Look at `bytes` and return how many are done with. The others may be the start of
    /// something, unless this is the end.
    fn at(&mut self, bytes: &[u8], end: bool) -> usize {
        let done = match end {
            true => bytes.len(),
            false => bytes.len().saturating_sub(self.longest),
        };
        let all = &self.places.all;
        if !self.places.all().is_subset(self.bound) {
            let has = |text: &[u8]| memmem::find(bytes, text).is_some_and(|i| i < done);
            self.bitcode |= has(BITCODE);
            if has(SNAPPY) {
                *self.bound = self.places.all();
                return done;
            }
            for p in all {
                if self.bound.contains(p.name) {
                    continue;
                }
                let instead = format!("{}{REMAPPED}", p.name);
                if !self.bound.contains(&instead)
                    && (p.remapped.iter().any(|r| has(r))
                        || (self.bitcode && p.shifted[1].iter().any(|s| has(s))))
                {
                    self.bound.insert(instead);
                }
                if has(&p.path)
                    || (p.real != p.path && has(&p.real))
                    || (self.bitcode && p.shifted[0].iter().any(|s| has(s)))
                {
                    self.bound.insert(p.name.into());
                }
            }
        }
        done
    }
}
struct Searching<'a> {
    file: &'a File,
    look: Look<'a>,
    /// What was read and may be the start of something.
    window: Vec<u8>,
}
impl Read for Searching<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.window.extend_from_slice(&buf[..n]);
        let done = self.look.at(&self.window, n == 0);
        self.window.drain(..done);
        Ok(n)
    }
}
/// LLVM bitcode packs strings into 7 or 8 bits a character at any bit offset. These
/// are the whole bytes that such a string has in it.
fn shifted(text: &[u8]) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for width in [7, 8] {
        let bits: Vec<bool> = text
            .iter()
            .flat_map(|c| (0..width).map(move |i| c >> i & 1 == 1))
            .collect();
        for skip in 0..8 {
            let bytes = bits[skip..]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|b| b.iter().rev().fold(0, |v, b| v << 1 | u8::from(*b)))
                .collect();
            if (width, skip) != (8, 0) {
                all.push(bytes);
            }
        }
    }
    all
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};
    fn places() -> Places {
        let p = |name, path: &str| Place {
            name,
            path: path.into(),
            find: Finder::new(path).into_owned(),
            real: path.into(),
            remapped: BTreeSet::new(),
            shifted: [shifted(path.as_bytes()), vec![]],
        };
        Places {
            all: vec![p("target", "/a/one/target"), p("directory", "/a/one")],
            fixed: vec![],
            remaps: vec![],
            everywhere: true,
        }
    }
    fn found(b: &[u8]) -> Vec<String> {
        let mut bound = Bound::new();
        places().search(b, &mut bound);
        bound.into_iter().collect()
    }
    #[test]
    fn names_are_reversible_and_whole() {
        let p = places();
        for s in ["-L/a/one/target/x:/a/one", "/a/one-more /a/one/target2", ""] {
            assert_eq!(p.real(&p.name(s.as_bytes())), s.as_bytes());
        }
        assert_eq!(p.name(b"/a/one-more"), b"/a/one-more");
        assert_eq!(p.name(b"/a/one/target/x"), b"\0target\0/x");
        assert_eq!(p.name(b"/a/one/targets"), b"\0directory\0/targets");
        for (text, named) in [
            ("-L/a/one", "-L\0directory\0"),
            (
                "native=/a/one:/a/one/x",
                "native=\0directory\0:\0directory\0/x",
            ),
            ("/opt/a/one/lib", "/opt/a/one/lib"),
            ("src/a/one", "src/a/one"),
            ("/a/one/target/a/one", "\0target\0/a/one"),
        ] {
            assert_eq!(p.name(text.as_bytes()), named.as_bytes(), "{text}");
            assert_eq!(p.real(named.as_bytes()), text.as_bytes());
        }
    }
    #[test]
    fn every_string_of_a_key_is_named() -> Result<()> {
        let p = places();
        let path = Path::new("/a/one/target/x");
        let parts = (
            path,
            path.as_os_str(),
            [(path, 1)]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let named = p.named(&parts)?;
        assert!(!serde_json::to_string(&named)?.contains("/a/one"));
        assert!(!named[1].to_string().contains("47,97,47"));
        assert_eq!(p.located::<Value>(named)?, serde_json::to_value(parts)?);
        Ok(())
    }
    #[test]
    fn an_argument_that_is_not_text_counts_byte_for_byte() -> Result<()> {
        let key = |b: &[u8]| places().key(&Text::from(OsStr::from_bytes(b)));
        let plain = String::from_utf8_lossy(b"-o\xff").into_owned();
        assert_ne!(key(b"-o\xff")?, key(b"-o\xfe")?);
        assert_ne!(key(b"-o\xff")?, key(plain.as_bytes())?);
        assert_ne!(key(b"-o\xff")?, key(br#"{"Unix":[45,111,255]}"#)?);
        let in_place = |p: &[u8]| places().named(&Text::from(OsStr::from_bytes(p)));
        assert!(!in_place(b"/a/one/x\xff")?.to_string().contains("47,97,47"));
        Ok(())
    }
    #[test]
    fn a_folder_without_a_symbol_stays_in_the_key() -> Result<()> {
        let key = |toolchain: &str| {
            let mut p = places();
            p.fixed.push(("toolchain", toolchain.into()));
            p.key(&"command")
        };
        assert_ne!(key("/a b")?, key("/a c")?);
        let tmp = tempfile::tempdir()?;
        let odd = tmp.path().join("a b");
        std::fs::create_dir(&odd)?;
        let request = Request {
            program: "rustc".into(),
            args: vec![],
            cwd: tmp.path().into(),
            env: Default::default(),
            script: false,
            doctest: None,
            id: String::new(),
            watch: None,
            announced: false,
            cargo: None,
        };
        let p = Places::new(&request, tmp.path(), &odd);
        assert_eq!(p.fixed, [("toolchain", odd.into_os_string())]);
        Ok(())
    }
    #[test]
    fn folders_are_found_in_every_form() {
        assert_eq!(found(b"x/a/one/target/y"), ["directory", "target"]);
        assert_eq!(found(b"x/a/one/src"), ["directory"]);
        // Only begins like the target directory.
        assert!(found(b"x/a/one/targets/leaf").contains(&"directory".into()));
        assert!(found(b"/a/other").is_empty());
        // 7 bits a character, three bits into the stream.
        let mut bits = vec![true, false, true];
        for c in b"/a/one/target/lib.rs" {
            bits.extend((0..7).map(|i| c >> i & 1 == 1));
        }
        bits.resize(bits.len().next_multiple_of(8), false);
        let mut b = b"BC\xC0\xDE".to_vec();
        b.extend(
            bits.chunks(8)
                .map(|c| c.iter().rev().fold(0u8, |v, b| v << 1 | u8::from(*b))),
        );
        assert_eq!(found(&b), ["directory", "target"]);
        assert_eq!(found(b"x\xff\x06\0\0sNaPpY").len(), 2);
    }
    #[test]
    fn a_file_is_searched_across_its_parts() -> Result<()> {
        let read = |bytes: &[u8]| -> Result<Vec<String>> {
            let (mut f, mut bound) = (tempfile::tempfile()?, Bound::new());
            f.write_all(bytes)?;
            f.rewind()?;
            assert_eq!(places().read(&f, &mut bound)?, Blob::bytes(bytes));
            Ok(bound.into_iter().collect())
        };
        // The digest reads 128 KiB at a time.
        let edge = 128 << 10;
        for before in edge - 16..edge + 2 {
            let mut b = vec![b'x'; before];
            b.extend(b"/a/one/target/lib.rs");
            assert_eq!(read(&b)?, ["directory", "target"], "{before}");
            b.extend(vec![b'x'; edge]);
            assert_eq!(read(&b)?, ["directory", "target"], "{before}");
        }
        assert!(read(b"")?.is_empty());
        Ok(())
    }
}
