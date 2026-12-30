//! What a build depends on outside of its target folder: the names, which are stored, and what
//! they stand for now, which is only in the key.
use super::{
    digest::{each, key, stamp, Digests},
    executor::{Request, Text},
    files::{self, newest, Time},
    kinds::script_run::{found, Found, Walk},
    linker, processor,
    toolchain::{compiler, described, executable, finds_tools, tools},
};
use crate::Blob;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    thread,
};

/// The variables with which a command finds its tools, if they are not the user's. They follow from the user's own variables,
/// Cargo's configuration and the target.
type Vars = BTreeMap<String, OsString>;
/// Each names what a command of the build has in its own key.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Outside {
    /// Contents, or that there is no such file.
    pub files: BTreeSet<PathBuf>,
    /// Everything below, for macros. True: only what belongs to the package.
    pub packages: BTreeSet<(PathBuf, bool)>,
    /// The same as a build script declares it, or as Cargo does if that declares nothing.
    pub trees: BTreeSet<(PathBuf, bool)>,
    pub vars: BTreeSet<String>,
    /// By the program that Cargo started.
    pub compilers: BTreeSet<(OsString, Vars)>,
    /// A target, the toolchain and the folder.
    pub targets: BTreeSet<(String, PathBuf, PathBuf, Vars)>,
    /// The options that choose a linker, the toolchain and the folder.
    pub linkers: BTreeSet<(Vec<OsString>, PathBuf, PathBuf, Vars)>,
    /// What linkers read.
    pub linked: BTreeSet<PathBuf>,
    /// Where they looked by name.
    pub searched: BTreeSet<PathBuf>,
    /// A build script ran with these, and could start any C tool.
    pub scripts: BTreeSet<Vars>,
    /// Something was compiled for this machine's processor.
    pub native: bool,
    /// What `programs` was. Machines with other ones have their own lists.
    pub made_with: Option<Blob>,
}
/// Where nothing counts: `target` was empty, so it follows from the rest, and Cargo never looks for changes in the
/// packages that it downloaded.
pub struct Within {
    target: PathBuf,
    immutable: Vec<PathBuf>,
}
impl Within {
    pub fn new(request: &Request, target: &Path) -> Self {
        let home = request.cargo_home();
        let kinds = ["registry", "git"].iter();
        Self {
            target: target.into(),
            immutable: kinds.flat_map(|k| Some(home.as_ref()?.join(k))).collect(),
        }
    }
    pub fn covers(&self, p: &Path) -> bool {
        p.starts_with(&self.target) || self.fixed(p)
    }
    pub fn fixed(&self, p: &Path) -> bool {
        self.immutable.iter().any(|d| p.starts_with(d))
    }
}
/// Of one command.
pub fn vars(request: &Request) -> Vars {
    let all = request.env.iter();
    let all = all.filter_map(|(k, v)| Some((k.to_str().filter(|k| finds_tools(k))?, v)));
    all.map(|(k, v)| (k.into(), v.clone())).collect()
}
/// The manifests that Cargo reads for a package in `dir`. It has them in its hashes, and this keeps
/// apart what does not fit together.
pub fn manifests(dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let all = dir.ancestors();
    all.flat_map(|d| ["Cargo.toml", "Cargo.lock"].map(|n| d.join(n)))
}
/// `request` as a command had it that ran in `cwd` with these arguments and variables.
fn like(request: &Request, args: &[OsString], cwd: &Path, vars: &Vars) -> Request {
    let mut new = Request {
        args: args.to_vec(),
        cwd: cwd.into(),
        ..request.clone()
    };
    let vars = vars.iter().map(|(k, v)| (k.into(), v.clone()));
    new.env.extend(vars);
    new
}
impl Outside {
    pub fn add(&mut self, other: Self) {
        self.files.extend(other.files);
        self.packages.extend(other.packages);
        self.trees.extend(other.trees);
        self.vars.extend(other.vars);
        self.compilers.extend(other.compilers);
        self.targets.extend(other.targets);
        self.linkers.extend(other.linkers);
        self.linked.extend(other.linked);
        self.searched.extend(other.searched);
        self.scripts.extend(other.scripts);
        self.native |= other.native;
    }
    /// What is `within`, and the variables that the user's own command has as well.
    pub fn leave_out(&mut self, within: &Within, request: &Request) {
        let other = |mut vars: Vars| {
            vars.retain(|k, v| request.var(k) != Some(v));
            vars
        };
        let all = std::mem::take(&mut self.compilers).into_iter();
        self.compilers = all.map(|(c, vars)| (c, other(vars))).collect();
        let all = std::mem::take(&mut self.targets).into_iter();
        self.targets = all.map(|(t, s, d, vars)| (t, s, d, other(vars))).collect();
        let all = std::mem::take(&mut self.linkers).into_iter();
        self.linkers = all.map(|(o, s, d, vars)| (o, s, d, other(vars))).collect();
        let all = std::mem::take(&mut self.scripts).into_iter();
        self.scripts = all.map(other).collect();
        let counts = |p: &Path| !within.covers(p);
        self.files.retain(|p| counts(p));
        self.packages.retain(|(p, _)| counts(p));
        self.trees.retain(|(p, _)| counts(p));
        self.linked.retain(|p| counts(p));
        self.searched.retain(|p| counts(p));
    }
    /// What all this is now, for `request`, the command that the user gave, if its programs are
    /// those that it was made with. With `since`: an error if a file may have changed after that.
    pub fn now(
        &self,
        digests: &Digests,
        request: &Request,
        within: &Within,
        since: Option<Time>,
    ) -> Result<Blob> {
        let vars = self.vars.iter();
        let vars: Vec<_> = vars.map(|k| (k, request.var(k).map(Text::from))).collect();
        // Cargo waits for this.
        let (files, trees, versions) = thread::scope(|s| {
            let trees = s.spawn(|| self.trees(digests, within, since));
            let versions = s.spawn(|| self.versions(digests, request));
            let files = self.files(digests, within, since);
            let done = "no panics";
            (
                files,
                trees.join().expect(done),
                versions.join().expect(done),
            )
        });
        let now = key(&(
            "kiri/outside/3",
            files?,
            trees?,
            vars,
            versions?,
            &self.made_with,
        ))?;
        processor::bind(now, self.native.then_some("-Ctarget-cpu=native"))
    }
    /// What each compiler says that it is. So nothing is fetched after a change of toolchain.
    fn versions(&self, digests: &Digests, request: &Request) -> Result<Vec<String>> {
        let version = |(tool, vars): &(OsString, Vars)| {
            let request = like(request, &["-vV".into()], &request.cwd, vars);
            let file = executable(&request, tool)?;
            let stamp = stamp(&fs::metadata(&file)?);
            digests.once(&("version/1", Text::from(tool), &file, stamp), true, || {
                let mut question = request.start(tool);
                Ok(String::from_utf8(
                    question.args(&request.args).output()?.stdout,
                )?)
            })
        };
        self.compilers.iter().map(version).collect()
    }
    /// The contents of each file, where a folder of that name leads, and whether a module has two.
    fn files(
        &self,
        digests: &Digests,
        within: &Within,
        since: Option<Time>,
    ) -> Result<Vec<(PathBuf, File)>> {
        let mut names: BTreeSet<_> = self.files.union(&self.linked).cloned().collect();
        let inside = each(&self.packages, |root| files::below(vec![root.clone()]))?;
        let inside = inside.values().flat_map(|all| all.iter());
        names.extend(inside.filter(|p| !within.covers(p)).cloned());
        let look = |p: &PathBuf| {
            // A link of the same name counts too: it can lead elsewhere since.
            if let Ok(m) = fs::symlink_metadata(p) {
                if !m.is_dir() {
                    old(p, newest(&m), since)?;
                }
            }
            let now = fs::metadata(p).ok();
            // Both x.rs and x/mod.rs are an error.
            let other = p.extension().is_some_and(|e| e == "rs")
                && files::other_module(p).is_some_and(|p| p.exists());
            anyhow::Ok(match now {
                Some(m) if m.is_file() => {
                    old(p, newest(&m), since)?;
                    let known = digests.known(p, &m);
                    (Some(known.map_or_else(|| digests.of(p), Ok)?), None, other)
                }
                Some(_) => (None, Some(p.canonicalize()?), other),
                None => (None, None, other),
            })
        };
        let read = each(&names, look)?;
        if let Some(since) = since {
            unmoved(names.iter().map(|p| &**p), since)?;
        }
        Ok(read.into_iter().map(|(p, f)| (p.clone(), f)).collect())
    }
    fn trees(
        &self,
        digests: &Digests,
        within: &Within,
        since: Option<Time>,
    ) -> Result<Vec<Vec<Found>>> {
        let mut trees = vec![];
        for (root, package) in &self.trees {
            let walk = Walk {
                package: *package,
                read: true,
            };
            let all = found(digests, root, walk, Some(&within.target))?;
            for f in &all {
                f.time.map_or(Ok(()), |t| old(&f.path, t, since))?;
            }
            trees.push(all);
        }
        Ok(trees)
    }
    /// The contents of those of the toolchain and the system. A new machine has to read them all.
    pub fn programs(&self, digests: &Digests, request: &Request) -> Result<Blob> {
        let compilers = self.compilers.iter();
        let compilers = compilers.map(|(c, vars)| {
            let request = like(request, &[], &request.cwd, vars);
            Ok((Text::from(c), compiler(digests, &request, c)?))
        });
        let compilers = compilers.collect::<Result<Vec<_>>>()?;
        let mut targets = vec![];
        for (name, sys, cwd, vars) in &self.targets {
            let request = like(request, &[], cwd, vars);
            targets.push((name, described(digests, &request, sys, name)?));
        }
        let (mut linkers, mut dirs) = (vec![], BTreeSet::new());
        let programs = |(args, sys, cwd, vars): &(Vec<OsString>, PathBuf, PathBuf, Vars)| {
            linker::programs(digests, &like(request, args, cwd, vars), sys)
        };
        for ((_, _, cwd, _), found) in each(&self.linkers, programs)? {
            linkers.push(found.key);
            dirs.extend(found.libraries.iter().map(|d| cwd.join(d)));
        }
        let first = linker::candidates(&Vec::from_iter(dirs), &self.linked);
        let searched = self.searched.iter();
        let searched: Vec<_> = searched
            .map(|d| (d, linker::names(d, &self.linked)))
            .collect();
        let tools = |vars| tools(digests, &like(request, &[], &request.cwd, vars));
        let tools: Vec<_> = self.scripts.iter().map(tools).collect::<Result<_>>()?;
        key(&(compilers, targets, linkers, first, searched, tools))
    }
}
/// The digest of a file, where a folder leads, and whether a module has a second file.
type File = (Option<Blob>, Option<PathBuf>, bool);
fn old(p: &Path, time: Time, since: Option<Time>) -> Result<()> {
    let old = since.is_none_or(|t| time < t);
    ensure!(old, "changed during the build: {}", p.display());
    Ok(())
}
/// An error if a folder around one of these got another name, or another folder its name, since.
/// The files in it keep their times. Whatever comes into a folder or goes moves both its times,
/// and a new name only one.
fn unmoved<'a>(names: impl Iterator<Item = &'a Path>, since: Time) -> Result<()> {
    let mut seen = BTreeSet::new();
    for dir in names.flat_map(|p| p.ancestors().skip(1)) {
        if !seen.insert(dir) {
            continue;
        }
        let Ok(m) = fs::symlink_metadata(dir) else {
            continue;
        };
        let same = newest(&m) < since || (m.is_dir() && newest(&m) == files::modified(&m));
        ensure!(same, "moved during the build: {}", dir.display());
    }
    Ok(())
}
