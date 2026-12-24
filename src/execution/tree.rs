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
