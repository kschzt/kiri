//! What outlives one command.
use super::{
    digest::{Digests, Made},
    early::Early,
    events::Events,
    limit,
    queue::Queue,
    space::{is_full, Space},
    state,
    store::{Stores, Tier},
};
use crate::Blob;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

type Sources = Vec<(PathBuf, bool)>;
pub struct Services {
    pub digests: Digests,
    pub stores: Stores,
    pub events: Events,
    pub queue: Queue,
    pub space: Arc<Space>,
    pub used: state::Used,
    pub made: Made,
    /// Paths that the tools of an earlier remote run looked for and that are here, by the
    /// tools. See `Sent::look`.
    pub needed: Mutex<BTreeMap<Blob, BTreeSet<OsString>>>,
    /// The sources of the libraries that workers got, and whether each defines a macro. By the
    /// dep-info and the folder that its paths start from.
    pub sources: Mutex<BTreeMap<(PathBuf, PathBuf), Sources>>,
    /// If Cargo's target folder is new, so that everything is asked for.
    pub early: OnceLock<Early>,
    /// Whether a `kiri` command waits at its end until everything is stored.
    pub waits: bool,
}
impl Services {
    /// As the environment of this process asks for them.
    pub fn new() -> io::Result<Self> {
        let digests = limit::folder().map(|d| d.join("digests"));
        let digests = digests.filter(|d| fs::create_dir_all(d).is_ok());
        let stores = Stores::from_env()?;
        let space = stores.folder().or_else(limit::folder);
        Ok(Self {
            digests: Digests::new(digests.or_else(|| folder().ok())),
            space: Space::new(&space.unwrap_or_else(env::temp_dir))?,
            stores,
            events: Events::from_env(),
            queue: Queue::default(),
            used: Default::default(),
            made: Default::default(),
            needed: Mutex::default(),
            sources: Mutex::default(),
            early: OnceLock::new(),
            waits: false,
        })
    }
    /// A store has an error, and the build goes on without it.
    pub fn problem(&self, tier: &Arc<Tier>, e: &anyhow::Error) {
        self.stores.failed(tier, e);
        if !is_full(e) {
            let text = format!("{} store problem, compiling instead: {e:#}", tier.name);
            self.events.say(text);
        }
    }
}
/// Whether this machine may be gone when the build has ended.
pub fn ci() -> bool {
    env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false")
}
/// What the processes of one user on this machine share.
pub fn folder() -> io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = env::temp_dir().join(format!("kiri-runner-{uid}"));
    fs::create_dir_all(&dir).map_err(|e| at(&dir, e))?;
    Ok(dir)
}
/// The same error, which then names the file.
pub fn at(file: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", file.display()))
}
