//! Why a command ran: what differs from the last time in the same folder. This is only for
//! people. No key, lookup or stored result has anything of it.
use super::{
    early::MadeOf, executor::Request, pipeline::Action, places::Places, services::ci,
    services::Services,
};
use crate::Blob;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::DLL_EXTENSION,
    fmt,
    path::Path,
};

/// What is in a key, by the names that Cargo has for it. Never the contents or values, only
/// the beginning of their digests: two files can have one name, such as a library and its
/// metadata.
#[derive(Default, Serialize, Deserialize)]
pub struct Seen {
    names: BTreeMap<String, BTreeSet<String>>,
    /// Not for people but for the hint.
    #[serde(skip)]
    pub of: MadeOf,
}
impl Seen {
    pub fn add(&mut self, name: String, what: &impl Serialize) {
        let digest = Blob::of(what).map(|b| b.hash[..16].to_owned());
        self.names.entry(name).or_default().extend(digest);
    }
    pub fn variable(&mut self, name: &str, value: &impl Serialize) {
        self.add(format!("variable {name}"), value);
    }
    pub fn library(&mut self, name: &str, contents: &Blob) {
        self.of.made.insert(contents.clone());
        self.add(format!("library {name}"), contents);
    }
    /// The same for a file with these contents that people edit.
    pub fn source(&mut self, request: &Request, p: &Path, contents: &Blob) {
        self.file(request, p, contents);
        self.of.files.insert(p.into(), contents.clone());
    }
    /// And for one that a command made, or that belongs to the system.
    pub fn linked(&mut self, request: &Request, p: &Path, contents: &Blob) {
        self.file(request, p, contents);
        self.of.made.insert(contents.clone());
    }
    /// A path within the package, if it is there.
    pub fn file(&mut self, request: &Request, p: &Path, what: &impl Serialize) {
        if let Some(name) = library(p) {
            return self.add(format!("library {name}"), what);
        }
        let package = request.var("CARGO_MANIFEST_DIR").map(Path::new);
        let mut folders = package.into_iter().chain([&*request.cwd]);
        let short = folders.find_map(|d| p.strip_prefix(d).ok());
        let short = short.filter(|p| !p.as_os_str().is_empty()).unwrap_or(p);
        self.add(short.display().to_string(), what);
    }
    /// What differs. If something has changed, not what only came or went: an edited file can
    /// name others.
    fn differ(&self, last: &Self) -> Vec<String> {
        let names: BTreeSet<_> = self.names.keys().chain(last.names.keys()).collect();
        let none = BTreeSet::new();
        let both = names.into_iter().map(|n| {
            let [now, then] = [self, last].map(|s| s.names.get(n).unwrap_or(&none));
            (n, now, then)
        });
        let differ: Vec<_> = both.filter(|(_, now, then)| now != then).collect();
        let changed = |(_, now, then): &&(_, &BTreeSet<String>, &BTreeSet<String>)| {
            !now.is_subset(then) && !then.is_subset(now)
        };
        let any = differ.iter().any(|d| changed(&d));
        let named = differ.iter().filter(|d| !any || changed(d));
        named.map(|(n, ..)| n.to_string()).collect()
    }
}
/// The name of a library that rustc made: `low` for `liblow-0123456789abcdef.rlib`.
fn library(p: &Path) -> Option<&str> {
    let ours = ["rlib", "rmeta", DLL_EXTENSION].map(Some);
    ours.contains(&p.extension()?.to_str()).then_some(())?;
    let (name, id) = p.file_stem()?.to_str()?.rsplit_once('-')?;
    let id = id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit());
    name.strip_prefix("lib").filter(|_| id)
}

/// The last inputs of a command in this folder.
#[derive(Serialize, Deserialize)]
pub struct Memory {
    /// Before it is bound to folders, which are the same here.
    pub key: Blob,
    pub seen: Seen,
}
impl Memory {
    /// What this one is kept under. Machines that run CI are thrown away, so they keep none.
    fn place<A: Action>(action: &A) -> Option<(&'static str, Blob)> {
        let places: &Places = action.places();
        let command = action.command().ok().filter(|_| !ci())?;
        Some(("why/2", places.bind(&command, &places.all()).ok()?))
    }
    /// Cargo does not wait for this.
    pub fn keep<A: Action>(&self, services: &Services, action: &A) -> Why {
        let Some(place) = Self::place(action) else {
            return Why::NotKept;
        };
        let last = services.digests.recall::<Self>(&place);
        if last.as_ref().is_none_or(|last| last.key != self.key) {
            services.digests.remember(&place, self);
        }
        let Some(last) = last else { return Why::New };
        if last.key == self.key {
            return Why::Gone;
        }
        Why::Changed(self.seen.differ(&last.seen))
    }
}
/// Why a command ran.
pub enum Why {
    /// These inputs. If none, something that has no name.
    Changed(Vec<String>),
    /// Nothing is known about an earlier run.
    New,
    /// Nothing changed, and no store had the result.
    Gone,
    /// Nobody remembers.
    NotKept,
}
impl Why {
    pub fn note(&self, event: &mut Value) {
        event["why"] = json!(match self {
            Self::Changed(names) if names.is_empty() => "not known",
            Self::Changed(names) => {
                event["changed"] = json!(names[..names.len().min(10)]);
                event["changes"] = json!(names.len());
                "changed"
            }
            Self::New => "new command",
            Self::Gone => "result gone",
            Self::NotKept => "not kept",
        });
    }
}
impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Changed(names) => match &names[..] {
                [] => write!(f, "not known what changed"),
                [name] => write!(f, "{name} changed"),
                [name, more @ ..] => write!(f, "{name} and {} more changed", more.len()),
            },
            Self::New => write!(f, "new command in this folder"),
            Self::Gone => write!(f, "nothing changed, but no store had the result"),
            Self::NotKept => write!(f, "not kept"),
        }
    }
}
