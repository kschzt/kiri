//! What outlives one command. A process that serves many commands keeps one of these;
//! a process started for a single command makes its own.
use super::{backlog::Backlog, digest::Digests, events::Events, limit, store::Stores};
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
    pub backlog: Backlog,
}
impl Services {
    /// As the environment of this process, which Cargo started, asks for them.
    pub fn from_process() -> Self {
        let dir = folder();
        let marks = Marks::Files(dir.clone().zip(cargo()));
        Self {
            digests: Digests::new(remembered()),
            stores: Stores::from_env(dir, marks.clone()),
            events: Events::from_env(marks),
            backlog: Backlog::default(),
        }
    }
    /// For a session: what is slow to set up is kept, and nothing is printed.
    pub fn for_session() -> io::Result<Self> {
        let mut services = Self {
            digests: Digests::new(remembered()),
            stores: Stores::from_env(folder(), Marks::default()),
            events: Events::for_session(),
            // CI waits for the store at the end, so there it is faster to begin early.
            backlog: match ci() {
                true => Backlog::default(),
                false => Backlog::while_building(),
            },
        };
        services.stores.with_own();
        services.stores.keep_open()?;
        Ok(services)
    }
}
/// Whether this machine may be gone when the build has ended.
pub fn ci() -> bool {
    env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false")
}
/// Where digests are kept between builds.
fn remembered() -> Option<PathBuf> {
    let dir = limit::folder().map(|d| d.join("digests"));
    dir.filter(|d| fs::create_dir_all(d).is_ok())
        .or_else(folder)
}
/// What the processes of one user on this machine share.
pub fn folder() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = env::temp_dir().join(format!("kiri-runner-{uid}"));
    fs::create_dir_all(&dir).ok().map(|()| dir)
}
/// The Cargo process that started this one, told apart from a later one of that number.
fn cargo() -> Option<String> {
    let stat = |pid: &str, field: usize| -> Option<String> {
        let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        Some(s.rsplit_once(')')?.1.split_whitespace().nth(field)?.into())
    };
    let parent = unsafe { libc::getppid() }.to_string();
    // Another wrapper may stand between Cargo and this process.
    let exe = env::var_os("CARGO").and_then(|p| fs::canonicalize(p).ok());
    let cargo = std::iter::successors(Some(parent.clone()), |p| stat(p, 1))
        .take_while(|p| p != "0")
        .find(|p| exe.is_some() && fs::read_link(format!("/proc/{p}/exe")).ok() == exe)
        .unwrap_or(parent);
    Some(format!("{cargo}-{}", stat(&cargo, 19)?))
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
