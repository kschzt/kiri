//! The files of this machine that a remote run sees, at the paths they have here.
use super::{
    digest::{settled, stamp, Digests},
    executor::Request,
};
use crate::Blob;
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

/// Real files, and the symbolic links on the way to them. Tools find their own parts
/// from the place that a link leads to.
#[derive(Default)]
pub struct Sent {
    pub files: BTreeSet<PathBuf>,
    pub links: BTreeMap<PathBuf, PathBuf>,
    /// Directories that have to be there, empty or not.
    pub folders: BTreeSet<PathBuf>,
    /// Files of which only the name was asked for so far. The worker has them empty.
    pub names: BTreeSet<PathBuf>,
    dirs: BTreeMap<PathBuf, PathBuf>,
}
impl Sent {
    /// False if this is not a file, or already here.
    pub fn add(&mut self, p: &Path) -> bool {
        // A chain of links that ends in a file ends.
        p.is_file() && self.follow(p)
    }
    /// Have there what is here at a path that a tool looked for; a slash at the end means
    /// that it listed the directory. False if nothing is new.
    pub fn look(&mut self, path: &OsStr) -> bool {
        let p = Path::new(path);
        if !p.is_dir() {
            self.add(p)
        } else if path.as_bytes().ends_with(b"/") {
            self.listing(p)
        } else {
            self.folder(p)
        }
    }
    fn follow(&mut self, p: &Path) -> bool {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
            return false;
        };
        let dir = self.dir(dir);
        let at = dir.join(name);
        self.names.remove(&at);
        match fs::read_link(&at) {
            Ok(to) => {
                let next = dir.join(&to);
                let new = self.links.insert(at, to).is_none();
                self.follow(&next) || new
            }
            Err(_) => self.files.insert(at),
        }
    }
    /// Whether this file is here, with its contents. Links on the way to it are added.
    pub fn has(&mut self, p: &Path) -> bool {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
            return false;
        };
        let at = self.dir(dir).join(name);
        self.files.contains(&at) || self.links.contains_key(&at)
    }
    /// It grows with everything new, except when a name becomes a file.
    pub fn len(&self) -> usize {
        self.files.len() + self.links.len() + self.folders.len() + self.names.len()
    }
    /// False if the directory is known to be there. Its contents are not sent.
    pub fn folder(&mut self, p: &Path) -> bool {
        let at = self.dir(p);
        let below = |set: &BTreeSet<PathBuf>| {
            let next = set.range::<PathBuf, _>(&at..).next();
            next.is_some_and(|q| q.starts_with(&at))
        };
        let there = below(&self.files) || below(&self.folders) || below(&self.names);
        !there && self.folders.insert(at)
    }
    /// The worker lists this directory. False if it saw all the names that are here.
    pub fn listing(&mut self, p: &Path) -> bool {
        let mut new = self.folder(p);
        let at = self.dir(p);
        for e in fs::read_dir(&at).into_iter().flatten().flatten() {
            let q = e.path();
            if q.is_dir() {
                new |= self.folder(&q);
            } else if q.is_file() && !self.files.contains(&q) && !self.links.contains_key(&q) {
                new |= self.names.insert(q);
            }
        }
        new
    }
    /// Where a directory really is. Every one in between may be a link.
    pub fn dir(&mut self, p: &Path) -> PathBuf {
        if let Some(known) = self.dirs.get(p) {
            return known.clone();
        }
        let real = match (p.parent(), p.components().next_back()) {
            (Some(up), Some(Component::Normal(name))) => {
                let up = self.dir(up);
                let at = up.join(name);
                match fs::read_link(&at) {
                    Ok(to) if at.exists() => {
                        let next = up.join(&to);
                        self.links.insert(at, to);
                        self.dir(&next)
                    }
                    _ => at,
                }
            }
            (Some(up), Some(Component::ParentDir)) => {
                let up = self.dir(up);
                up.parent().unwrap_or(&up).to_owned()
            }
            _ => PathBuf::from("/"),
        };
        self.dirs.insert(p.into(), real.clone());
        real
    }
}
/// The shared libraries that these programs or libraries load.
pub fn shared<'a>(
    digests: &Digests,
    request: &Request,
    files: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<BTreeSet<PathBuf>> {
    let search = request.var("LD_LIBRARY_PATH");
    let (mut loaded, mut new) = (BTreeSet::new(), Vec::new());
    for f in files {
        let m = fs::metadata(f)?;
        let name = Blob::of(&("ldd/1", f, stamp(&m), search))?;
        let known = digests.recall::<BTreeSet<PathBuf>>(&name);
        match known.filter(|k| k.iter().all(|p| p.exists())) {
            Some(known) => loaded.extend(known),
            None => new.push((f.clone(), name, settled(&m))),
        }
    }
    if !new.is_empty() {
        let files: Vec<_> = new.iter().map(|n| n.0.clone()).collect();
        let mut ldd = request.start("ldd");
        let o = ldd.args(&files).env("LC_ALL", "C").output()?;
        // It also fails when one of them is static.
        let found = listed(&String::from_utf8_lossy(&o.stdout), &files)?;
        for ((_, name, settled), found) in new.into_iter().zip(found) {
            if settled {
                digests.remember(&name, &found);
            }
            loaded.extend(found);
        }
    }
    ensure!(!loaded.is_empty(), "ldd lists no libraries");
    Ok(loaded)
}
/// `/file:` starts what `ldd` says about it, unless there is only one. A library is
/// `a => /b (0x1)`, or only `/b (0x1)`.
fn listed(text: &str, files: &[PathBuf]) -> Result<Vec<BTreeSet<PathBuf>>> {
    let mut found = vec![BTreeSet::new(); files.len()];
    let mut at = 0;
    for l in text.lines() {
        if let Some(l) = l.strip_prefix('\t') {
            let path = l
                .rsplit_once(" (0x")
                .and_then(|l| l.0.rsplit(" => ").next());
            found[at].extend(path.map(PathBuf::from).filter(|p| p.is_absolute()));
        } else {
            let file = l.strip_suffix(':').map(Path::new);
            let file = files.iter().position(|f| Some(&**f) == file);
            at = file.context("ldd is about another file")?;
        }
    }
    Ok(found)
}
/// Files of this machine that a message of a linker may be about. It names them by path,
/// by file name, or as `-lNAME`.
pub fn mentioned(text: &str, dirs: &[PathBuf]) -> BTreeSet<PathBuf> {
    let between = |c: char| c.is_whitespace() || "`'\",:;()=".contains(c);
    let mut found = BTreeSet::new();
    for word in text.split(between).collect::<BTreeSet<_>>() {
        let name = word.strip_prefix("-l").unwrap_or(word);
        if name.starts_with('/') {
            found.insert(PathBuf::from(name));
        } else if !name.is_empty() && !name.contains('/') {
            let names = [
                name.to_owned(),
                format!("lib{name}.so"),
                format!("lib{name}.a"),
            ];
            found.extend(
                names
                    .iter()
                    .flat_map(|n| dirs.iter().map(move |d| d.join(n))),
            );
        }
    }
    found.retain(|p| p.is_file());
    found
}
pub fn is_shared(p: &Path) -> bool {
    p.extension() == Some(OsStr::new("so"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn libraries_are_listed_by_file() {
        let files = ["/bin/a", "/bin/static", "/lib/c"].map(PathBuf::from);
        let text = "/bin/a:\n\tlinux-vdso.so.1 (0x1)\n\tlibc.so.6 => /lib/libc.so.6 (0x2)\n\
                    \t/lib/ld.so (0x3)\n/bin/static:\n\tnot a dynamic executable\n/lib/c:\n\
                    \tlibx.so => not found\n\tliby.so => /lib/liby.so (0x4)\n";
        let set = |p: &[&str]| p.iter().map(PathBuf::from).collect::<BTreeSet<_>>();
        let a = set(&["/lib/libc.so.6", "/lib/ld.so"]);
        let expected = vec![a.clone(), set(&[]), set(&["/lib/liby.so"])];
        assert_eq!(listed(text, &files).unwrap(), expected);
        let (_, alone) = text.split_once('\n').unwrap();
        let (alone, _) = alone.split_once("/bin/static").unwrap();
        assert_eq!(listed(alone, &files[..1]).unwrap(), [a]);
    }
    #[test]
    fn links_are_kept_and_files_are_at_their_real_place() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(top.join("usr/lib")).unwrap();
        fs::write(top.join("usr/lib/x.so.1"), "").unwrap();
        symlink("usr/lib", top.join("lib")).unwrap();
        symlink("../lib/x.so.1", top.join("usr/lib/x.so")).unwrap();
        let mut sent = Sent::default();
        assert!(sent.add(&top.join("lib/x.so")));
        assert!(!sent.add(&top.join("usr/lib/x.so.1")));
        assert!(!sent.add(&top.join("lib/gone")));
        assert_eq!(sent.files, [top.join("usr/lib/x.so.1")].into());
        let links = [
            (top.join("lib"), "usr/lib".into()),
            (top.join("usr/lib/x.so"), "../lib/x.so.1".into()),
        ];
        assert_eq!(sent.links, links.into());
    }
    #[test]
    fn a_name_becomes_a_file_when_it_is_looked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(top.join("d/empty")).unwrap();
        fs::write(top.join("d/x"), "x").unwrap();
        let mut sent = Sent::default();
        assert!(sent.folder(&top) && !sent.folder(&top));
        assert!(sent.listing(&top.join("d")) && !sent.listing(&top.join("d")));
        assert!(!sent.folder(&top.join("d/empty")));
        assert_eq!(sent.names, [top.join("d/x")].into());
        assert!(sent.add(&top.join("d/x")) && sent.names.is_empty());
        assert!(!sent.listing(&top.join("d")));
    }
    #[test]
    fn a_linker_names_what_it_misses() {
        let tmp = tempfile::tempdir().unwrap();
        for n in ["libz.so", "libz.a", "crt1.o", "p.so", "other.o"] {
            fs::write(tmp.path().join(n), "").unwrap();
        }
        let at = |n: &str| tmp.path().join(n);
        let dirs = [tmp.path().to_owned()];
        for (text, want) in [
            (
                "ld: cannot find -lz: No such file",
                vec!["libz.so", "libz.a"],
            ),
            (
                "mold: fatal: library not found: z",
                vec!["libz.so", "libz.a"],
            ),
            ("ld: cannot find crt1.o: No such file", vec!["crt1.o"]),
            ("undefined symbol: other", vec![]),
        ] {
            assert_eq!(mentioned(text, &dirs), want.into_iter().map(at).collect());
        }
        let text = format!("ld: {}: error loading plugin", at("p.so").display());
        assert_eq!(mentioned(&text, &[]), [at("p.so")].into());
    }
}
