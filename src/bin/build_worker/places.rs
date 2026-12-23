//! Folders that differ between two checkouts of the same work: the target
//! directory, the Cargo home, the toolchain and the directory a command runs in.
//!
//! Keys, input lists, dep-info and messages name them by a symbol. After a run the
//! outputs are searched for the real folders. One that is found is *bound*: its real
//! path joins the key, because the result only belongs there. The outputs
//! themselves are never changed.
use anyhow::Result;
use cargo_kiri::Blob;
use memchr::memmem;
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

pub(super) type Bound = BTreeSet<String>;

struct Place {
    name: &'static str,
    path: Vec<u8>,
    /// Where links lead. Programs may record this form instead.
    real: Vec<u8>,
}
/// Longest path first, because one is often inside another.
pub(super) struct Places(Vec<Place>);

impl Places {
    /// `inside` is any path in the target directory.
    pub(super) fn new(inside: &Path, cwd: &Path, toolchain: Option<&Path>) -> Self {
        let target = inside
            .ancestors()
            .find(|d| d.join("CACHEDIR.TAG").exists() || d.join(".rustc_info.json").exists());
        let home = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".cargo")));
        let mut found: Vec<Place> = [
            ("target", target),
            ("home", home.as_deref()),
            ("toolchain", toolchain),
            ("directory", Some(cwd)),
        ]
        .into_iter()
        .filter_map(|(name, p)| {
            let path = p?.as_os_str().as_bytes().to_vec();
            // Written the same way in dep-info, in JSON and in shell-like text. Any
            // other path simply stays in the key.
            let plain = path.starts_with(b"/")
                && path.len() > 1
                && !path.ends_with(b"/")
                && !path.iter().any(|c| {
                    c.is_ascii_whitespace() || c.is_ascii_control() || b"\"'\\#$:;,=".contains(c)
                });
            let real = p?.canonicalize().ok()?.into_os_string().into_vec();
            plain.then_some(Place { name, path, real })
        })
        .collect();
        found.sort_by_key(|p| std::cmp::Reverse(p.path.len()));
        found.dedup_by(|a, b| a.path == b.path);
        Self(found)
    }
    /// The same bytes with every folder replaced by its symbol. A NUL cannot occur
    /// in an argument, a variable or a path, so nothing else reads like one.
    pub(super) fn name(&self, text: &[u8]) -> Vec<u8> {
        let mut text = text.to_vec();
        for p in &self.0 {
            let mut out = Vec::with_capacity(text.len());
            let mut at = 0;
            for i in memmem::find_iter(&text, &p.path) {
                let end = i + p.path.len();
                let whole = text.get(end).is_none_or(|c| {
                    !(c.is_ascii_alphanumeric() || *c >= 0x80 || b"._-+@~%".contains(c))
                });
                if whole {
                    out.extend_from_slice(&text[at..i]);
                    out.extend_from_slice(format!("\0{}\0", p.name).as_bytes());
                    at = end;
                }
            }
            out.extend_from_slice(&text[at..]);
            text = out;
        }
        text
    }
    pub(super) fn real(&self, text: &[u8]) -> Vec<u8> {
        let mut text = text.to_vec();
        for p in &self.0 {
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
    pub(super) fn name_os(&self, s: impl AsRef<OsStr>) -> OsString {
        OsString::from_vec(self.name(s.as_ref().as_bytes()))
    }
    pub(super) fn name_path(&self, p: &Path) -> PathBuf {
        self.name_os(p).into()
    }
    pub(super) fn real_path(&self, p: &Path) -> PathBuf {
        OsString::from_vec(self.real(p.as_os_str().as_bytes())).into()
    }
    /// The key of a result that belongs to these bound folders.
    pub(super) fn bind(&self, key: &Blob, bound: &Bound) -> Result<Blob> {
        let real: Vec<_> = self
            .0
            .iter()
            .filter(|p| bound.contains(p.name))
            .map(|p| {
                (
                    p.name,
                    OsStr::from_bytes(&p.path),
                    OsStr::from_bytes(&p.real),
                )
            })
            .collect();
        // One this machine cannot name must not match one that was bound elsewhere.
        Blob::of(&("kiri/places/1", key, bound, real))
    }
    /// Add the folders that `bytes` contain.
    pub(super) fn search(&self, bytes: &[u8], bound: &mut Bound) {
        let bitcode = memmem::find(bytes, b"BC\xC0\xDE").is_some();
        let packed = compressed(bytes);
        for p in &self.0 {
            if bound.contains(p.name) {
                continue;
            }
            // Longer folders inside this one are looked for on their own.
            let inner: Vec<_> = self
                .0
                .iter()
                .filter(|q| q.path.len() > p.path.len() && q.path.starts_with(&p.path))
                .collect();
            let plain = |form: &[u8]| {
                memmem::find_iter(bytes, form)
                    .any(|i| !inner.iter().any(|q| bytes[i..].starts_with(&q.path)))
            };
            let found = packed
                || plain(&p.path)
                || (p.real != p.path && plain(&p.real))
                || (bitcode
                    && shifted(&p.path)
                        .iter()
                        .any(|s| memmem::find(bytes, s).is_some()));
            if found {
                bound.insert(p.name.into());
            }
        }
    }
    pub(super) fn search_file(&self, p: &Path, bound: &mut Bound) -> Result<()> {
        self.search(&fs::read(p)?, bound);
        Ok(())
    }
    /// The folders that a value such as an environment variable names.
    pub(super) fn named_in(&self, value: &OsStr, bound: &mut Bound) {
        let text = self.name(value.as_bytes());
        for p in &self.0 {
            if memmem::find(&text, format!("\0{}\0", p.name).as_bytes()).is_some() {
                bound.insert(p.name.into());
            }
        }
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
/// A compressed file, or an object in `b` with a compressed section: nothing can be
/// found in those. Looks at section headers, because any short pattern turns up in
/// code by chance.
fn compressed(b: &[u8]) -> bool {
    let magic: [&[u8]; 4] = [
        b"\x1f\x8b\x08",
        b"\x28\xb5\x2f\xfd",
        b"\xfd7zXZ\0",
        b"PK\x03\x04",
    ];
    magic.iter().any(|m| b.starts_with(m))
        || memmem::find_iter(b, b"\x7fELF\x02\x01").any(|i| sections(&b[i..]).unwrap_or(false))
}
/// Whether this little-endian 64-bit object has a compressed section. An older
/// object says so by name instead.
fn sections(o: &[u8]) -> Option<bool> {
    let number = |at: usize, n: usize| {
        let b = o.get(at..at.checked_add(n)?)?;
        Some(b.iter().rev().fold(0, |v, b| v << 8 | usize::from(*b)))
    };
    let (table, size) = (number(40, 8)?, number(58, 2)?);
    let row = |i: usize| table.checked_add(i.checked_mul(size)?);
    // With very many sections, the first header holds their count.
    let count = match number(60, 2)? {
        0 => number(row(0)?.checked_add(32)?, 8)?,
        n => n,
    };
    let names = number(row(number(62, 2)?)?.checked_add(24)?, 8)?;
    for i in 0..count {
        let name = o.get(names.checked_add(number(row(i)?, 4)?)?..)?;
        if number(row(i)?.checked_add(8)?, 8)? & 0x800 != 0 || name.starts_with(b".zdebug_") {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn places() -> Places {
        let p = |name, path: &str| Place {
            name,
            path: path.into(),
            real: path.into(),
        };
        Places(vec![p("target", "/a/one/target"), p("directory", "/a/one")])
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
    }
    #[test]
    fn folders_are_found_in_every_form() {
        assert_eq!(found(b"x/a/one/target/y"), ["target"]);
        assert_eq!(found(b"x/a/one/src"), ["directory"]);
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
        assert_eq!(found(b"\x1f\x8b\x08\0\0\0").len(), 2);
        assert!(found(b"..\x1f\x8b\x08\0\0\0").is_empty());
    }
}
