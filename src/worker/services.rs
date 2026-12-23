//! What outlives one command. A process that serves many commands keeps one of these;
//! a process started for a single command makes its own.
use super::{digest::Digests, events::Events, limit, store::Stores};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub struct Services {
    pub digests: Digests,
    pub stores: Stores,
    pub events: Events,
}
impl Services {
    /// As the environment of this process, which Cargo started, asks for them.
    pub fn from_process() -> Self {
        let uid = unsafe { libc::geteuid() };
        let dir = env::temp_dir().join(format!("kiri-runner-{uid}"));
        let dir = fs::create_dir_all(&dir).ok().map(|()| dir);
        let marks = Marks::Files(dir.clone().zip(cargo()));
        let digests = limit::folder().map(|d| d.join("digests"));
        let digests = digests.filter(|d| fs::create_dir_all(d).is_ok());
        Self {
            digests: Digests::new(digests.or(dir)),
            stores: Stores::from_env(marks.clone()),
            events: Events::from_env(marks),
        }
    }
    /// For a session: what is slow to set up is kept, and nothing is printed.
    pub fn for_session() -> io::Result<Self> {
        let mut services = Self::from_process();
        let marks = Marks::default();
        services.digests.keep_compilers();
        services.stores = Stores::from_env(marks.clone());
        services.stores.with_own();
        services.stores.keep_open()?;
        services.events = Events::for_session();
        Ok(services)
    }
}
/// The Cargo process that started this one, told apart from a later one of that number.
fn cargo() -> Option<String> {
    let parent = unsafe { libc::getppid() };
    let stat = fs::read_to_string(format!("/proc/{parent}/stat")).ok()?;
    let started = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
    Some(format!("{parent}-{started}"))
}
/// Facts shared by every command of one Cargo run.
#[derive(Clone)]
pub enum Marks {
    /// Processes that serve one command each find them in files.
    Files(Option<(PathBuf, String)>),
    Memory(Arc<Mutex<BTreeSet<String>>>),
}
impl Default for Marks {
    fn default() -> Self {
        Self::Memory(Arc::default())
    }
}
impl Marks {
    /// True for the first command that sets it.
    pub fn set(&self, what: &str) -> bool {
        match self {
            Self::Files(run) => path(run, what).is_some_and(|p| File::create_new(p).is_ok()),
            Self::Memory(set) => set.lock().unwrap().insert(what.into()),
        }
    }
    pub fn is_set(&self, what: &str) -> bool {
        match self {
            Self::Files(run) => path(run, what).is_some_and(|p| p.exists()),
            Self::Memory(set) => set.lock().unwrap().contains(what),
        }
    }
}
fn path(run: &Option<(PathBuf, String)>, what: &str) -> Option<PathBuf> {
    let (dir, cargo) = run.as_ref()?;
    Some(dir.join(format!("{what}-{cargo}")))
}
