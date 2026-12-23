//! What outlives one command.
use super::{digest::Digests, events::Events, limit, store::Stores};
use std::{env, fs, io, path::PathBuf};

pub struct Services {
    pub digests: Digests,
    pub stores: Stores,
    pub events: Events,
}
impl Services {
    /// As the environment of this process asks for them.
    pub fn new() -> io::Result<Self> {
        let digests = limit::folder().map(|d| d.join("digests"));
        let digests = digests.filter(|d| fs::create_dir_all(d).is_ok());
        Ok(Self {
            digests: Digests::new(digests.or_else(folder)),
            stores: Stores::from_env(folder())?,
            events: Events::from_env(),
        })
    }
}
/// Whether this machine may be gone when the build has ended.
pub fn ci() -> bool {
    env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false")
}
/// What the processes of one user on this machine share.
pub fn folder() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = env::temp_dir().join(format!("kiri-runner-{uid}"));
    fs::create_dir_all(&dir).ok().map(|()| dir)
}
