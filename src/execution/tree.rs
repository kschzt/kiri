//! The files an action gets.
use super::wire as x;
use crate::Blob;
use anyhow::{Context, Result};
use prost::Message;
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

pub fn insert(blobs: &mut BTreeMap<Blob, Vec<u8>>, bytes: Vec<u8>) -> Blob {
    let digest = Blob::bytes(&bytes);
    blobs.insert(digest.clone(), bytes);
    digest
}

#[derive(Default)]
struct Dir {
    files: BTreeMap<String, (Blob, bool)>,
    dirs: BTreeMap<String, Dir>,
}

/// Folders with at most so many others and no files are not sent.
const FEW: usize = 8;
impl Dir {
    /// Take out the topmost folders that hold something of their own, with their paths. A service
    /// stores each folder for itself, and those above them would be others for every action.
    fn gather(self, path: String, found: &mut Vec<(String, Dir)>) {
        if !self.files.is_empty() || self.dirs.is_empty() || self.dirs.len() > FEW {
            return found.push((path, self));
        }
        for (name, dir) in self.dirs {
            dir.gather(format!("{path}/{name}"), found);
        }
    }
}

/// Every absolute client path `/a/b` appears as `a/b` below the action root.
#[derive(Default)]
pub struct Inputs {
    root: Dir,
    pub local: BTreeMap<Blob, PathBuf>,
}

impl Inputs {
    pub fn dir(&mut self, path: &Path) -> Result<()> {
        self.at(path).map(drop)
    }
    fn at(&mut self, path: &Path) -> Result<&mut Dir> {
        let mut names = Vec::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => names.push(name),
                Component::ParentDir => drop(names.pop()),
                _ => {}
            }
        }
        let mut dir = &mut self.root;
        for name in names {
            let name = name.to_str().context("non-UTF-8 input path")?;
            dir = dir.dirs.entry(name.into()).or_default();
        }
        Ok(dir)
    }
    pub fn put(&mut self, path: &Path, blob: Blob, executable: bool) -> Result<()> {
        let name = path.file_name().and_then(|n| n.to_str());
        let name = name.context("bad input name")?.to_owned();
        let parent = path.parent().context("input without parent")?;
        self.at(parent)?.files.insert(name, (blob, executable));
        Ok(())
    }
    /// A file without contents.
    pub fn empty(&mut self, path: &Path) -> Result<()> {
        self.put(path, Blob::bytes(b""), false)
    }
    /// The same with its folders in `to`, each under a number. Returns the paths that belong to the
    /// numbers, from 0 on.
    pub fn gathered(mut self, to: &str) -> (Self, Vec<String>) {
        let mut found = vec![];
        for (name, dir) in std::mem::take(&mut self.root.dirs) {
            dir.gather(format!("/{name}"), &mut found);
        }
        let mut paths = vec![];
        let all = self.root.dirs.entry(to.into()).or_default();
        for (n, (path, dir)) in found.into_iter().enumerate() {
            all.dirs.insert(n.to_string(), dir);
            paths.push(path);
        }
        (self, paths)
    }
    pub fn encode(&self, blobs: &mut BTreeMap<Blob, Vec<u8>>) -> Blob {
        encode(&self.root, blobs)
    }
}

fn encode(dir: &Dir, blobs: &mut BTreeMap<Blob, Vec<u8>>) -> Blob {
    let files = dir.files.iter().map(|(name, (blob, exec))| x::FileNode {
        name: name.clone(),
        digest: Some(blob.into()),
        is_executable: *exec,
    });
    let files = files.collect();
    let mut children = BTreeMap::new();
    for (name, child) in &dir.dirs {
        children.insert(name.clone(), encode(child, blobs));
    }
    let directories = children.iter().map(|(name, blob)| x::DirectoryNode {
        name: name.clone(),
        digest: Some(blob.into()),
    });
    let directories = directories.collect();
    let node = x::Directory {
        files,
        directories,
        symlinks: vec![],
    };
    insert(blobs, node.encode_to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_above_another_package_is_not_sent() {
        let sent = |package: &str| {
            let mut i = Inputs::default();
            for p in ["/h/u/reg/a/lib.rs", "/h/u/reg/a/src/b.rs", "/usr/lib/c.so"] {
                i.put(Path::new(p), Blob::bytes(b"x"), false).unwrap();
            }
            let own = format!("/h/u/ws/{package}/src/lib.rs");
            let new = Blob::bytes(package.as_bytes());
            i.put(Path::new(&own), new, false).unwrap();
            i.dir(Path::new("/h/u/ws/target/deps")).unwrap();
            let mut blobs = BTreeMap::new();
            let (i, paths) = i.gathered("k");
            i.encode(&mut blobs);
            (blobs, paths)
        };
        let ((one, paths), (two, _)) = (sent("one"), sent("two"));
        let own = "/h/u/ws/one/src";
        let expected = ["/h/u/reg/a", own, "/h/u/ws/target/deps", "/usr/lib"];
        assert_eq!(paths, expected);
        // The root, the folder with the numbers and the sources of the package itself.
        let new = two.keys().filter(|b| !one.contains_key(b));
        assert_eq!(new.count(), 3);
    }
    #[test]
    fn a_digest_depends_on_content_mode_and_absence_but_not_on_the_order() {
        let root = |files: &[(&str, &[u8], bool)]| {
            let mut i = Inputs::default();
            for (p, bytes, run) in files {
                i.put(Path::new(p), Blob::bytes(bytes), *run).unwrap();
            }
            i.encode(&mut BTreeMap::new())
        };
        let (a, b) = (("/a", &b"a"[..], false), ("/d/b", &b"b"[..], false));
        let base = root(&[a, b]);
        assert_eq!(base, root(&[b, a]));
        for other in [
            &[a][..],
            &[a, ("/d/b", b"b", true)],
            &[a, ("/d/b", b"c", false)],
        ] {
            assert_ne!(base, root(other));
        }
    }
}
