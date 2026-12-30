//! What the actions of one session know together about the workers of a service.
use super::wire as x;
use std::{
    future::pending,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Mutex,
    },
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

/// How long an action may wait for a worker, and an answer may be late.
pub const QUEUE: Duration = Duration::from_secs(60);

pub struct Pool {
    pub queue: Duration,
    /// Which workers the user wants, or why nobody can tell.
    platform: Result<Option<x::Platform>, String>,
    /// Why nobody can use them now.
    lost: watch::Sender<Option<String>>,
    ran: Mutex<Ran>,
    completed: AtomicBool,
}
#[derive(Default)]
struct Ran {
    /// How many actions are on a worker now.
    now: usize,
    /// When the last one started or ended.
    last: Option<Instant>,
    /// Somebody did not wait any longer. That action is still in the queue of the service.
    left: bool,
}
/// An action that is on a worker, until this is dropped.
pub struct Running<'a>(&'a Pool);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.count(|now| now - 1);
    }
}
impl Pool {
    /// `platform`: pairs `name=value` with commas between them.
    pub fn new(queue: Duration, platform: &str) -> Self {
        Self::with(queue, properties(platform))
    }
    fn with(queue: Duration, platform: Result<Option<x::Platform>, String>) -> Self {
        Self {
            queue,
            platform,
            lost: watch::Sender::new(None),
            ran: Mutex::default(),
            completed: AtomicBool::new(false),
        }
    }
    /// The same workers for somebody who asks whether they are back.
    pub fn apart(&self) -> Self {
        Self::with(self.queue, self.platform.clone())
    }
    pub fn platform(&self) -> Result<Option<x::Platform>, String> {
        self.platform.clone()
    }
    /// A worker has done what it was asked to.
    pub fn complete(&self) {
        self.completed.store(true, Relaxed);
    }
    /// Whether one has. Then what goes wrong with an action says nothing about the others.
    pub fn has_completed(&self) -> bool {
        self.completed.load(Relaxed)
    }
    pub fn lose(&self, why: String) {
        self.lost.send_replace(Some(why));
    }
    pub fn regain(&self) {
        self.lost.send_replace(None);
    }
    pub fn why_lost(&self) -> Option<String> {
        self.lost.borrow().clone()
    }
    /// Ends with the reason when somebody finds that there are none.
    pub async fn lost(&self) -> String {
        let mut lost = self.lost.subscribe();
        let why = lost.wait_for(Option::is_some).await;
        let why = why.ok().and_then(|why| why.clone());
        match why {
            Some(why) => why,
            None => pending().await,
        }
    }
    pub fn start(&self) -> Running<'_> {
        self.count(|now| now + 1);
        Running(self)
    }
    fn count(&self, now: impl FnOnce(usize) -> usize) {
        let mut ran = self.ran.lock().unwrap();
        ran.now = now(ran.now);
        ran.last = Some(Instant::now());
    }
    /// Whether every worker can be busy for somebody who has waited since then. One that is busy
    /// says nothing for as long as the action takes. If so, that one waits no longer.
    pub fn is_busy(&self, since: Instant) -> bool {
        let mut ran = self.ran.lock().unwrap();
        // A worker may be at one that was left, which nobody here sees.
        let more = if ran.left { self.queue } else { Duration::ZERO };
        let busy = ran.now > 0 || ran.last.is_some_and(|last| last + more > since);
        ran.left |= busy;
        busy
    }
}
fn properties(text: &str) -> Result<Option<x::Platform>, String> {
    let pairs = text.split(',').map(str::trim).filter(|p| !p.is_empty());
    let property = |pair: &str| match pair.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok(x::Property {
            name: name.into(),
            value: value.into(),
        }),
        _ => Err(format!(
            "KIRI_REMOTE_PLATFORM needs name=value, and has `{pair}`"
        )),
    };
    let mut properties: Vec<_> = pairs.map(property).collect::<Result<_, _>>()?;
    properties.sort();
    Ok((!properties.is_empty()).then_some(x::Platform { properties }))
}
