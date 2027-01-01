//! What is known of a command from its last runs. It is for that command alone, on this machine:
//! the names of a project's files are nobody else's.
use super::SWITCH;
use crate::{
    worker::{
        executor::{Request, Run},
        pipeline::Action,
        services::Services,
    },
    Blob,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, ffi::OsString, fs, os::unix::ffi::OsStrExt, time::Duration};

/// Trying workers in vain may take one part in so many of the time that the command takes here.
const PART: u32 = 10;

#[derive(Default, Serialize, Deserialize)]
pub struct Past {
    #[serde(skip)]
    name: Option<Blob>,
    /// What it lacked on a worker: paths, one with a slash at the end if it listed the folder,
    /// and the names of variables after a `$`.
    pub needs: BTreeSet<OsString>,
    /// How long it took last on this machine. What a worker takes says nothing about that.
    took: Option<Duration>,
    /// Why no worker could run it, if none has since.
    why: Option<String>,
    /// The variables that stayed here then. With others it is worth a try.
    stay: BTreeSet<String>,
    /// How long those tries took, and how long it ran here since the first of them.
    lost: Duration,
    here: Duration,
}
impl Past {
    pub fn of<A: Action>(services: &Services, action: &A) -> Self {
        // In another folder it needs other files.
        let command = (action.command().ok(), &action.request().cwd);
        let name = Blob::of(&("remote-command/1", command)).ok();
        let known = name.as_ref().and_then(|n| services.digests.recall(n));
        let known = known.unwrap_or_default();
        Self { name, ..known }
    }
    pub fn keep(&self, services: &Services) {
        if let Some(name) = &self.name {
            services.digests.remember(name, self);
        }
    }
    /// An error if workers could not run it, and another try is not worth its time yet. `stay`:
    /// the variables that stay here now.
    pub fn is_worth(&self, stay: &BTreeSet<String>) -> Result<()> {
        match &self.why {
            Some(why) if self.stay == *stay && self.lost * PART > self.here => {
                bail!("not tried again yet: {why}")
            }
            _ => Ok(()),
        }
    }
    /// Whether this machine would have been quicker than what took so long.
    pub fn is_quicker(&self, than: Duration) -> bool {
        self.took.is_some_and(|t| t < than)
    }
    pub fn worked(&mut self) {
        // Not only what this run asked for: the next can ask for something else again.
        let there = |p: &OsString| fs::symlink_metadata(p).is_ok();
        self.needs
            .retain(|p| p.as_bytes().starts_with(b"$") || there(p));
        *self = Self {
            name: self.name.take(),
            needs: std::mem::take(&mut self.needs),
            took: self.took,
            ..Self::default()
        };
    }
    pub fn failed(&mut self, why: String, lost: Duration, stay: BTreeSet<String>) {
        (self.why, self.stay) = (Some(why), stay);
        self.lost += lost;
    }
}
pub fn is_on(request: &Request) -> bool {
    request.var(SWITCH).is_some_and(|v| v == "on")
}
/// It has run here, although workers are wanted.
pub fn ran_here<A: Action>(services: &Services, action: &A, run: &Run) {
    let Some(cost) = run.cost.as_ref().filter(|_| is_on(action.request())) else {
        return;
    };
    let mut past = Past::of(services, action);
    if run.status.success() {
        if past.why.is_some() {
            action.only_failed_there();
        }
        past.took = Some(cost.elapsed);
        past.here += cost.elapsed;
    } else {
        // Then it is no fault of the workers that it failed there.
        (past.why, past.lost, past.here) = Default::default();
    }
    past.keep(services);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vain_try_is_repeated_when_it_costs_little() {
        let s = Duration::from_secs;
        let (none, one) = (BTreeSet::new(), BTreeSet::from(["TOKEN".to_owned()]));
        let mut past = Past::default();
        assert!(past.is_worth(&none).is_ok());
        past.failed("why".into(), s(1), one.clone());
        assert!(past.is_worth(&one).unwrap_err().to_string().contains("why"));
        assert!(past.is_worth(&none).is_ok());
        past.here = s(10);
        assert!(past.is_worth(&one).is_ok());
        past.failed("why".into(), s(1), one.clone());
        assert!(past.is_worth(&one).is_err());
        past.needs = ["/", "/gone", "/usr/", "$V"].map(OsString::from).into();
        past.took = Some(s(3));
        past.worked();
        assert!(past.is_worth(&one).is_ok());
        assert_eq!(past.needs, ["/", "/usr/", "$V"].map(OsString::from).into());
        assert!(past.is_quicker(s(4)) && !past.is_quicker(s(2)));
    }
}
