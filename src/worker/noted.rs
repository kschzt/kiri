//! The parts of a command's key, each with the name under which it can be looked up again.
//!
//! The key of the whole request must have everything that a key of its commands has. So there is
//! one list and not two: a key takes only `Known` values, and to get one from what was read is to
//! note its name here.
use super::{
    digest::{self, Digests},
    executor::{Request, Text},
    files::Roots,
    kinds::{compile, script_run},
    linker,
    outside::{self, Outside, Vars},
    places::{Bound, Places},
    processor, toolchain,
    why::{Memory, Seen},
};
use crate::Blob;
use anyhow::Result;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    ops::Deref,
    path::{Path, PathBuf},
};

/// A value that a key may have. In the key it looks like the value alone.
#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct Known<T>(T);
impl<T> Known<T> {
    /// What follows from it alone.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Known<U> {
        Known(f(self.0))
    }
}
impl<T> Deref for Known<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
/// What needs no name: it follows from the user's command, the manifests and the configuration, or
/// was made by another command of the build.
pub fn given<T>(value: T) -> Known<T> {
    Known(value)
}
/// What a key can be made of.
pub trait Part: Serialize {}
impl<T: Serialize> Part for Known<T> {}
impl Part for str {}
impl<T: Part + ?Sized> Part for &T {}
impl<T: Part> Part for Vec<T> {}
macro_rules! parts {
    ($($t:ident)+) => {
        impl<$($t: Part),+> Part for ($($t,)+) {}
    };
}
parts!(A B);
parts!(A B C);
parts!(A B C D);
parts!(A B C D E);
parts!(A B C D E F);
parts!(A B C D E F G);
parts!(A B C D E F G H);

pub fn key(parts: &impl Part) -> Result<Known<Blob>> {
    digest::key(parts).map(Known)
}
/// With symbols for the folders.
pub fn key_in(places: &Places, parts: &impl Part) -> Result<Known<Blob>> {
    places.key(parts).map(Known)
}

/// Variables that something reads and nobody reports. The key of the whole request has all of
/// them, so one that is new counts too.
#[derive(Clone, Copy)]
pub enum Group {
    /// rustc itself.
    Compiler,
    Clippy,
    /// What Cargo tells about the package, for macros.
    Package,
    Script,
    /// What leads to the tools, see `outside::Vars`.
    Tools,
}
impl Group {
    pub fn has(self, k: &str) -> bool {
        match self {
            Self::Compiler => compile::read_by_rustc(k.as_ref()),
            Self::Clippy => k.starts_with("CLIPPY_"),
            Self::Package => compile::package_variable(k),
            Self::Script => script_run::relevant(k),
            Self::Tools => toolchain::finds_tools(k),
        }
    }
    pub fn any(k: &str) -> bool {
        use Group::*;
        [Compiler, Clippy, Package, Script, Tools].map(|g| g.has(k)) != [false; 5]
    }
}

/// The names behind the values in a key.
#[derive(Clone)]
pub struct Noted {
    /// Only for a part of the whole request.
    list: Option<Outside>,
    vars: Vars,
}
impl Noted {
    pub fn new(request: &Request) -> Self {
        Self {
            list: request.part.then(Outside::default),
            vars: outside::vars(request),
        }
    }
    fn note<T>(&mut self, value: T, name: impl FnOnce(&mut Outside, &Vars)) -> Known<T> {
        if let Some(list) = &mut self.list {
            name(list, &self.vars);
        }
        Known(value)
    }
    /// `value`: what is in these files or that there are none, where folders of these names lead,
    /// or whether a module has a second file.
    pub fn files<'a, T>(
        &mut self,
        names: impl IntoIterator<Item = &'a PathBuf>,
        value: T,
    ) -> Known<T> {
        self.note(value, |l, _| l.files.extend(names.into_iter().cloned()))
    }
    /// The same for these files and all that `files::below` finds.
    pub fn around<T>(&mut self, names: &BTreeSet<PathBuf>, roots: &Roots, value: T) -> Known<T> {
        self.note(value, |l, _| {
            l.files.extend(names.iter().cloned());
            l.packages.extend(roots.iter().cloned());
        })
    }
    /// What `script_run::found` finds.
    pub fn trees<T>(&mut self, roots: BTreeSet<(PathBuf, bool)>, value: T) -> Known<T> {
        self.note(value, |l, _| l.trees.extend(roots))
    }
    /// The contents of what the linker read.
    pub fn linked<T>(&mut self, names: &BTreeSet<PathBuf>, value: T) -> Known<T> {
        self.note(value, |l, _| l.linked.extend(names.iter().cloned()))
    }
    /// What `linker::names` finds there.
    pub fn searched<T>(&mut self, dir: &Path, value: T) -> Known<T> {
        self.note(value, |l, _| l.searched.extend([dir.to_owned()]))
    }
    /// The contents of what `files::library_files` finds there.
    pub fn libraries<T>(&mut self, kind: &str, dir: &Path, value: T) -> Known<T> {
        let name = (kind.to_owned(), dir.to_owned());
        self.note(value, |l, _| l.libraries.extend([name]))
    }
    /// The value that each of `names` has.
    pub fn variables<'a>(
        &mut self,
        request: &'a Request,
        names: BTreeSet<String>,
    ) -> Known<Vec<(String, Option<Text<'a>>)>> {
        let value = |k: &String| (k.clone(), request.var(k).map(Text::from));
        let values = names.iter().map(value).collect();
        self.note(values, |l, _| l.vars.extend(names))
    }
    /// All of a group that have a value.
    pub fn group<'a>(
        &self,
        request: &'a Request,
        group: Group,
    ) -> Known<Vec<(Text<'a>, Text<'a>)>> {
        let has = |k: &OsStr| k.to_str().is_none_or(|k| group.has(k));
        Known(request.variables(has))
    }
    /// `id`: what `toolchain` says that `tool` is.
    pub fn compiler(&mut self, request: &Request, tool: &OsStr, id: Blob) -> Known<Blob> {
        self.note(id.clone(), |l, vars| {
            let cwd = outside::from(request, Some(tool), vars);
            l.compilers.insert((tool.into(), cwd, vars.clone()));
            l.then.insert(id);
        })
    }
    /// The files that describe a target.
    pub fn target(
        &mut self,
        digests: &Digests,
        request: &Request,
        sys: &Path,
        name: &str,
    ) -> Result<Known<Vec<Blob>>> {
        let found = toolchain::described(digests, request, sys, name)?;
        let id = digest::key(&found)?;
        Ok(self.note(found, |l, vars| {
            l.then.insert(id);
            let of = (name.into(), sys.into(), request.cwd.clone(), vars.clone());
            l.targets.insert(of);
        }))
    }
    /// The linkers.
    pub fn programs(
        &mut self,
        digests: &Digests,
        request: &Request,
        sys: &Path,
    ) -> Result<(linker::Programs, Known<Blob>)> {
        let found = linker::programs(digests, request, sys)?;
        let key = self.note(found.key.clone(), |l, vars| {
            l.then.insert(found.key.clone());
            let options = linker::options(&request.args);
            // An option can name something from this folder.
            let cwd = match linker::names_files(&options) {
                true => Some(request.cwd.clone()),
                false => outside::from(request, None, vars),
            };
            let mut vars = vars.clone();
            let driver = found.files.first();
            let read = driver.map(|d| linker::variables(request, d));
            let read = read.unwrap_or_default();
            vars.extend(
                read.into_iter()
                    .filter_map(|(k, v)| Some((k.into(), v?.into()))),
            );
            l.linkers.insert((options, sys.into(), cwd, vars));
        });
        Ok((found, key))
    }
    /// What a build script can start.
    pub fn tools(
        &mut self,
        digests: &Digests,
        request: &Request,
    ) -> Result<Known<BTreeMap<PathBuf, Blob>>> {
        let found = toolchain::tools(digests, request)?;
        let id = digest::key(&found)?;
        Ok(self.note(found, |l, vars| {
            l.then.insert(id);
            let cwd = outside::from(request, None, vars);
            l.scripts.insert((cwd, vars.clone()));
        }))
    }
    /// `key`, joined with this machine's processor if the texts ask for it.
    pub fn processor<'a>(
        &mut self,
        key: Known<Blob>,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> Result<Known<Blob>> {
        let bound = processor::bind(key.0.clone(), texts)?;
        let native = bound != key.0;
        Ok(self.note(bound, |l, _| l.native |= native))
    }
    /// How a key begins that has `selector` in it.
    pub fn after(selector: &Selector) -> (Known<Blob>, Self) {
        (Known(selector.key.clone()), selector.noted.clone())
    }
}

/// What is known of a command before it runs.
pub struct Selector {
    pub key: Blob,
    noted: Noted,
}
impl Selector {
    pub fn new(key: Known<Blob>, noted: Noted) -> Self {
        Self { key: key.0, noted }
    }
    /// The one for these folders.
    pub fn bind(self, places: &Places, bound: &Bound) -> Result<Self> {
        let key = places.bind(&self.key, bound)?;
        Ok(Self { key, ..self })
    }
}
/// The key of a result.
pub struct Made {
    pub memory: Memory,
    /// All names behind it, if it is a part of the whole request.
    pub outside: Option<Outside>,
}
impl Made {
    pub fn new(key: Known<Blob>, seen: Seen, noted: Noted) -> Self {
        Self {
            memory: Memory { key: key.0, seen },
            outside: noted.list,
        }
    }
}
