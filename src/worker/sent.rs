//! The files of this machine that a remote run sees, at the paths they have here.
use super::{
    digest::{settled, stamp, Digests},
    executor::{Request, Text},
    files::{entries, Entry},
};
use crate::Blob;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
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
    /// Files of which the worker has only the names, and nothing in them.
    pub names: BTreeSet<PathBuf>,
    /// Directories of which the worker has all the names.
    pub listed: BTreeSet<PathBuf>,
    /// These files, and those below these folders, belong to the build, also if only the
    /// user can read them.
    own: BTreeSet<PathBuf>,
    /// Files with a secret of the user's, which stay here also if they belong to the build.
    private: BTreeSet<PathBuf>,
    real: BTreeMap<PathBuf, PathBuf>,
    /// How many of all these were added.
    pub count: usize,
}
/// Not files of this machine that a worker could be given: it has its own.
pub fn is_special(p: &Path) -> bool {
    let own = ["/.kiri", "/proc", "/dev", "/sys"];
    own.iter().any(|d| p.starts_with(d))
}
/// Whether nobody but the user can use it.
fn closed(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
}
impl Sent {
    /// `own`: the folders and files of the build. `private`: the real places of what never goes.
    pub fn new(own: impl IntoIterator<Item = PathBuf>, private: BTreeSet<PathBuf>) -> Self {
        let mut paths = Self::default();
        let own = own.into_iter().map(|p| paths.real(&p)).collect();
        Self {
            own,
            private,
            ..Self::default()
        }
    }
    /// These and all folders on the way to them.
    pub fn all(&self) -> BTreeSet<&Path> {
        let all = self.files.iter().chain(self.links.keys());
        let all = all.chain(&self.names).chain(&self.folders);
        all.flat_map(|p| p.ancestors()).collect()
    }
    /// Have there what is here at a path that a tool looked for; a slash at the end means
    /// that it listed the directory. False if nothing is new. An error if a worker cannot
    /// have it.
    pub fn look(&mut self, path: impl AsRef<OsStr>) -> Result<bool> {
        let (path, before) = (path.as_ref(), self.count);
        let at = self.real(Path::new(path));
        let Some(kind) = fs::metadata(&at).ok().filter(|_| !is_special(&at)) else {
            return Ok(self.count > before);
        };
        if kind.is_file() {
            // In a folder such as `~/.ssh`, which nothing in it needs to say.
            let above = at.parent().into_iter().flat_map(Path::ancestors);
            match !self.is_own(&at) && { above }.any(closed) {
                true => self.name(at),
                false => self.file(at),
            }
        } else if !kind.is_dir() {
            bail!("no worker can have what is at {}", at.display());
        } else if path.as_bytes().ends_with(b"/") && path != "/" {
            self.listing(&at)?;
        } else {
            self.folder(at);
        }
        Ok(self.count > before)
    }
    /// What the command needs for sure. Its folder can be in one that is closed to others.
    pub fn give(&mut self, path: &Path) {
        let at = self.real(path);
        if at.is_file() {
            self.file(at);
        }
    }
    /// A folder of the build with the files in it: whoever opens it mostly reads those next.
    pub fn open(&mut self, dir: &Path) -> Result<()> {
        let at = self.real(dir);
        if at.is_dir() && self.is_own(&at) {
            self.listing(&at)?;
            for p in entries(&at)?.into_keys().filter(|p| p.is_file()) {
                self.look(p)?;
            }
        }
        Ok(())
    }
    fn is_own(&self, at: &Path) -> bool {
        at.ancestors().any(|p| self.own.contains(p))
    }
    /// Everything below `root` that a command might open, hidden files too.
    pub fn tree(&mut self, root: &Path) -> Result<()> {
        let (mut seen, mut todo) = (BTreeSet::new(), vec![root.to_owned()]);
        while let Some(dir) = todo.pop() {
            self.look(&dir)?;
            let at = self.real(&dir);
            // Not what another build made, nor the history.
            let other = at.ends_with(".git") || at.join("CACHEDIR.TAG").exists();
            if other || !seen.insert(at.clone()) {
                continue;
            }
            self.listed.insert(at.clone());
            for (p, entry) in entries(&at)? {
                match entry {
                    Entry::Special => {}
                    _ if p.is_dir() => todo.push(p),
                    _ => drop(self.look(p)?),
                }
            }
        }
        Ok(())
    }
    fn file(&mut self, at: PathBuf) {
        // `.git/config` can hold the token of a checkout. The last is such as `~/.netrc`.
        let git = at.components().any(|c| c.as_os_str() == ".git");
        if git || self.private.contains(&at) || closed(&at) && !self.is_own(&at) {
            self.name(at);
        } else {
            self.names.remove(&at);
            self.count += usize::from(self.files.insert(at));
        }
    }
    fn name(&mut self, at: PathBuf) {
        if !self.files.contains(&at) {
            self.count += usize::from(self.names.insert(at));
        }
    }
    /// Whether the worker has what is in this file, if it is one.
    pub fn whole(&mut self, p: &Path) -> bool {
        let at = self.real(p);
        self.files.contains(&at) || is_special(&at) || !at.is_file()
    }
    /// Nothing if the directory is known to be there. Its contents are not sent.
    fn folder(&mut self, at: PathBuf) {
        fn below(at: &Path, next: Option<&PathBuf>) -> bool {
            next.is_some_and(|q| q.starts_with(at))
        }
        let there = below(&at, self.files.range(at.clone()..).next())
            || below(&at, self.folders.range(at.clone()..).next())
            || below(&at, self.names.range(at.clone()..).next())
            || below(&at, self.links.range(at.clone()..).next().map(|l| l.0));
        if !there {
            self.count += usize::from(self.folders.insert(at));
        }
    }
    /// The worker lists this directory, and sees all the names that are here.
    fn listing(&mut self, at: &Path) -> Result<()> {
        // The worker has some of its own there.
        ensure!(at != Path::new("/"), "it lists /");
        self.folder(at.into());
        self.listed.insert(at.into());
        for (p, entry) in entries(at)? {
            match entry {
                Entry::Folder => self.folder(p),
                Entry::File => self.name(p),
                Entry::Link(to) => self.link(p, to),
                Entry::Special => bail!("no worker can have what is at {}", p.display()),
            }
        }
        Ok(())
    }
    fn link(&mut self, at: PathBuf, to: PathBuf) {
        self.count += usize::from(self.links.insert(at, to).is_none());
    }
    /// Where a path really leads, whether or not something is there. The links on the way
    /// are sent.
    pub fn real(&mut self, p: &Path) -> PathBuf {
        self.follow(p, 0)
    }
    fn follow(&mut self, p: &Path, links: u32) -> PathBuf {
        if let Some(known) = self.real.get(p) {
            return known.clone();
        }
        let real = match (p.parent(), p.components().next_back()) {
            (Some(up), Some(Component::Normal(name))) => {
                let up = self.follow(up, links);
                let at = up.join(name);
                match fs::read_link(&at).ok().filter(|_| !is_special(&at)) {
                    // The kernel gives up there too.
                    Some(to) if links < 40 => {
                        let next = up.join(&to);
                        self.link(at, to);
                        self.follow(&next, links + 1)
                    }
                    _ => at,
                }
            }
            (Some(up), Some(Component::ParentDir)) => {
                let up = self.follow(up, links);
                // The kernel goes through it.
                if up.is_dir() && !is_special(&up) {
                    self.folder(up.clone());
                }
                up.parent().unwrap_or(&up).to_owned()
            }
            _ => PathBuf::from("/"),
        };
        self.real.insert(p.into(), real.clone());
        real
    }
}
/// The shared libraries that these programs or libraries load.
pub fn shared<'a>(
    digests: &Digests,
    request: &Request,
    files: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<BTreeSet<PathBuf>> {
    let search = request.var("LD_LIBRARY_PATH").map(Text::from);
    let (mut loaded, mut new) = (BTreeSet::new(), Vec::new());
    // What `ldd` says about a file that it gets twice would count for one of them only.
    let files: BTreeSet<_> = files.into_iter().collect();
    for f in files {
        let m = fs::metadata(f)?;
        let name = Blob::of(&("ldd/1", f, stamp(&m), &search))?;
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
        let mut sent = Sent::new([top.clone()], BTreeSet::new());
        assert!(sent.look(top.join("lib/x.so")).unwrap());
        assert!(!sent.look(top.join("usr/lib/x.so.1")).unwrap());
        assert!(!sent.look(top.join("lib/gone")).unwrap());
        assert_eq!(sent.files, [top.join("usr/lib/x.so.1")].into());
        let links = [
            (top.join("lib"), "usr/lib".into()),
            (top.join("usr/lib/x.so"), "../lib/x.so.1".into()),
        ];
        assert_eq!(sent.links, links.into());
    }
    #[test]
    fn a_folder_on_the_way_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        fs::create_dir(top.join("side")).unwrap();
        fs::write(top.join("x"), "").unwrap();
        let mut sent = Sent::new([top.clone()], BTreeSet::new());
        assert!(sent.look(top.join("side/../x")).unwrap());
        assert!(!sent.look(top.join("gone/../x")).unwrap());
        assert_eq!(sent.files, [top.join("x")].into());
        assert_eq!(sent.folders, [top.join("side")].into());
    }
    #[test]
    fn a_listed_folder_has_everything_that_is_here() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(top.join("d/empty")).unwrap();
        fs::write(top.join("d/x"), "x").unwrap();
        fs::write(top.join("e"), "e").unwrap();
        symlink("gone", top.join("d/broken")).unwrap();
        let mut sent = Sent::new([top.clone()], BTreeSet::new());
        let list = |d: &str| top.join(d).join("");
        assert!(sent.look(&top).unwrap() && !sent.look(&top).unwrap());
        assert!(sent.look(list("d")).unwrap() && !sent.look(list("d")).unwrap());
        assert!(!sent.look(top.join("d/empty")).unwrap());
        assert_eq!(sent.names, [top.join("d/x")].into());
        assert_eq!(sent.links, [(top.join("d/broken"), "gone".into())].into());
        assert!(!sent.whole(&top.join("d/x")));
        assert!(sent.look(top.join("d/x")).unwrap() && sent.names.is_empty());
        assert!(sent.whole(&top.join("d/x")) && !sent.look(list("d")).unwrap());
        sent.open(&top).unwrap();
        assert!(sent.whole(&top.join("e")));
        assert!(!sent.look("/").unwrap() && sent.look("//").is_err());
        let _socket = std::os::unix::net::UnixListener::bind(top.join("d/socket")).unwrap();
        assert!(sent.look(list("d")).is_err());
    }
    #[test]
    fn what_only_the_user_can_read_stays_here() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        for (p, closed) in [
            ("package/key", "package/key"),
            ("token", "token"),
            ("built", "built"),
            ("closed/in/x", "closed"),
        ] {
            fs::create_dir_all(top.join(p).parent().unwrap()).unwrap();
            fs::write(top.join(p), "x").unwrap();
            let mode = PermissionsExt::from_mode(if p == closed { 0o600 } else { 0o700 });
            fs::set_permissions(top.join(closed), mode).unwrap();
        }
        // The folder that the test itself has is closed too.
        fs::set_permissions(&top, PermissionsExt::from_mode(0o755)).unwrap();
        symlink("../token", top.join("package/link")).unwrap();
        fs::write(top.join("package/known"), "x").unwrap();
        let known = top.join("package/known");
        let mut sent = Sent::new(
            [top.join("package"), top.join("built")],
            [known.clone()].into(),
        );
        sent.tree(&top.join("package")).unwrap();
        assert_eq!(sent.files, [top.join("package/key")].into());
        assert_eq!(sent.names, [known, top.join("token")].into());
        assert!(!sent.whole(&top.join("package/link")));
        let hidden = top.join("closed/in/x");
        assert!(sent.look(&hidden).unwrap() && !sent.whole(&hidden));
        sent.give(&hidden);
        sent.give(&top.join("token"));
        assert!(sent.whole(&hidden) && !sent.whole(&top.join("token")));
        // A file that the command names itself.
        sent.give(&top.join("built"));
        assert!(sent.whole(&top.join("built")));
    }
}
