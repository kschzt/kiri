//! What outlives one command. A process that serves many commands keeps one of these;
//! a process started for a single command makes its own.
use super::{digest::Digests, events::Events, store::Stores};
use std::{
    env,
    fs::{self, File},
    path::{Path, PathBuf},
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
        let marks = Marks {
            run: dir.clone().zip(cargo()),
        };
        Self {
            digests: Digests::new(dir),
            stores: Stores::from_env(marks.clone()),
            events: Events::from_env(marks),
        }
    }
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
pub struct Marks {
    run: Option<(PathBuf, String)>,
}
impl Marks {
    pub fn dir(&self) -> Option<&Path> {
        self.run.as_ref().map(|(d, _)| d.as_path())
    }
    fn path(&self, what: &str) -> Option<PathBuf> {
        let (dir, cargo) = self.run.as_ref()?;
        Some(dir.join(format!("{what}-{cargo}")))
    }
    /// True for the first command that sets it.
    pub fn set(&self, what: &str) -> bool {
        self.path(what).is_some_and(|p| File::create_new(p).is_ok())
    }
    pub fn is_set(&self, what: &str) -> bool {
        self.path(what).is_some_and(|p| p.exists())
    }
}
