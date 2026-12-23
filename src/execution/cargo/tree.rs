//! Action input trees, and the placeholders that stand in for outputs left in CAS.
use super::wire as x;
use crate::Blob;
use anyhow::{Context, Result};
use prost::Message;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub fn insert(blobs: &mut BTreeMap<Blob, Vec<u8>>, bytes: Vec<u8>) -> Blob {
    let digest = Blob::bytes(&bytes);
    blobs.insert(digest.clone(), bytes);
    digest
}

const MARK: &str = "kiri-re-output v1 ";
const STUB_LIMIT: u64 = 4096;

/// `launcher` makes the placeholder executable by Cargo: the kernel passes its path to Kiri.
pub fn stub(blob: &Blob, launcher: Option<&Path>) -> Result<String> {
    let line = format!("{MARK}{} {}\n", blob.hash, blob.size);
    let Some(kiri) = launcher else {
        return Ok(line);
    };
    let kiri = kiri.to_str().context("non-UTF-8 Kiri path")?;
    let shebang = format!("#!{kiri} launch\n");
    Ok(shebang + &line)
}

fn parse_stub(text: &str) -> Option<Blob> {
    let line = if text.starts_with("#!") {
        text.split_once('\n')?.1
    } else {
        text
    };
    let (hash, size) = line.strip_prefix(MARK)?.trim_end().split_once(' ')?;
    let blob = Blob {
        hash: hash.into(),
        size: size.parse().ok()?,
    };
    blob.validate().ok()?;
    Some(blob)
}

/// The digest an action should consume, and whether the bytes are on this machine.
pub fn digest(path: &Path) -> Result<(Blob, bool)> {
    if fs::metadata(path)?.len() <= STUB_LIMIT {
        let bytes = fs::read(path)?;
        if let Some(blob) = std::str::from_utf8(&bytes).ok().and_then(parse_stub) {
            return Ok((blob, false));
        }
        return Ok((Blob::bytes(&bytes), true));
    }
    Ok((Blob::read(fs::File::open(path)?)?, true))
}

pub fn write(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let _ = fs::remove_file(path);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if executable { 0o755 } else { 0o644 })
        .open(path)?
        .write_all(bytes)?;
    Ok(())
}

#[derive(Default)]
struct Dir {
    files: BTreeMap<String, (Blob, bool)>,
    dirs: BTreeMap<String, Dir>,
    /// Complete trees already in CAS, named by their root digest.
    stored: BTreeMap<String, Blob>,
}

/// Every absolute client path `/a/b` appears as `a/b` below the action root.
#[derive(Default)]
pub struct Inputs {
    root: Dir,
    seen: BTreeSet<PathBuf>,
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
    pub fn stored(&mut self, path: &Path, root: Blob) -> Result<()> {
        let name = path.file_name().and_then(|n| n.to_str());
        let name = name.context("bad directory name")?.to_owned();
        let parent = path.parent().context("directory without parent")?;
        self.at(parent)?.stored.insert(name, root);
        Ok(())
    }
    pub fn file(&mut self, path: &Path) -> Result<()> {
        if !self.seen.insert(path.into()) {
            return Ok(());
        }
        let mode = fs::metadata(path)
            .with_context(|| format!("read input {}", path.display()))?
            .permissions()
            .mode();
        let (blob, here) = digest(path)?;
        if here {
            self.local.insert(blob.clone(), path.into());
        }
        self.put(path, blob, mode & 0o111 != 0)
    }
    /// Symlinks are followed, so an action sees the bytes Cargo's process would have seen.
    pub fn tree(&mut self, path: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<()> {
        if !self.seen.insert(path.into()) {
            return Ok(());
        }
        self.dir(path)?;
        for entry in fs::read_dir(path)? {
            let child = entry?.path();
            if skip(&child) {
                continue;
            }
            // A dangling link is absent to anything that opens it.
            let Ok(meta) = fs::metadata(&child) else {
                continue;
            };
            if meta.is_dir() {
                self.tree(&child, skip)?;
            } else if meta.is_file() {
                self.file(&child)?;
            }
        }
        Ok(())
    }
    /// The digest of one directory of this tree, as it would appear at the root of its own.
    pub fn encode_at(&mut self, path: &Path, blobs: &mut BTreeMap<Blob, Vec<u8>>) -> Result<Blob> {
        Ok(encode(self.at(path)?, blobs))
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
    let mut children = dir.stored.clone();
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
    fn placeholders_name_the_remote_bytes_and_ordinary_files_name_themselves() {
        let tmp = tempfile::tempdir().unwrap();
        let blob = Blob::bytes(b"remote");
        let plain = tmp.path().join("plain");
        write(&plain, stub(&blob, None).unwrap().as_bytes(), false).unwrap();
        assert_eq!(digest(&plain).unwrap(), (blob.clone(), false));
        let run = tmp.path().join("run");
        let text = stub(&blob, Some(Path::new("/opt/kiri-re"))).unwrap();
        write(&run, text.as_bytes(), true).unwrap();
        assert!(text.starts_with("#!/opt/kiri-re launch\n"));
        assert_eq!(digest(&run).unwrap(), (blob, false));
        for other in ["", "kiri-re-output v1 xyz 3\n", "#!/bin/sh\necho\n"] {
            write(&plain, other.as_bytes(), false).unwrap();
            assert_eq!(
                digest(&plain).unwrap(),
                (Blob::bytes(other.as_bytes()), true)
            );
        }
    }

    #[test]
    fn tree_digest_depends_on_content_mode_and_absence_but_not_insertion_order() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("d/b"));
        fs::create_dir(tmp.path().join("d")).unwrap();
        write(&a, b"a", false).unwrap();
        write(&b, b"b", false).unwrap();
        let root = |paths: &[&Path]| {
            let mut i = Inputs::default();
            paths.iter().for_each(|p| i.file(p).unwrap());
            i.encode(&mut BTreeMap::new())
        };
        let base = root(&[&a, &b]);
        assert_eq!(base, root(&[&b, &a]));
        assert_ne!(base, root(&[&a]));
        write(&b, b"b", true).unwrap();
        assert_ne!(base, root(&[&a, &b]));
        write(&b, b"c", false).unwrap();
        assert_ne!(base, root(&[&a, &b]));
    }

    #[test]
    fn a_stored_directory_is_the_same_input_as_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let tools = tmp.path().join("tools");
        fs::create_dir_all(tools.join("lib")).unwrap();
        write(&tools.join("cc"), b"cc", true).unwrap();
        write(&tools.join("lib/a"), b"a", false).unwrap();
        let mut whole = Inputs::default();
        whole.tree(&tools, &|_| false).unwrap();
        let root = whole.encode_at(&tools, &mut BTreeMap::new()).unwrap();
        let mut named = Inputs::default();
        named.stored(&tools, root).unwrap();
        let digest = |i: &Inputs| i.encode(&mut BTreeMap::new());
        assert_eq!(digest(&whole), digest(&named));
        assert!(named.local.is_empty());
    }

    #[test]
    fn walk_skips_excluded_directories_and_follows_links() {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["src", "target"] {
            fs::create_dir(tmp.path().join(d)).unwrap();
            write(&tmp.path().join(d).join("f"), d.as_bytes(), false).unwrap();
        }
        std::os::unix::fs::symlink("src/f", tmp.path().join("link")).unwrap();
        std::os::unix::fs::symlink("gone", tmp.path().join("dangling")).unwrap();
        let mut i = Inputs::default();
        i.tree(tmp.path(), &|p| p.ends_with("target")).unwrap();
        let dir = i.at(tmp.path()).unwrap();
        assert_eq!(dir.dirs.keys().collect::<Vec<_>>(), ["src"]);
        assert_eq!(dir.files.keys().collect::<Vec<_>>(), ["link"]);
        assert_eq!(dir.files["link"].0, Blob::bytes(b"src"));
    }
}
