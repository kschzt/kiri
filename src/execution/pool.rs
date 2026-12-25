//! What the actions of one session know together about the workers of a service.
use std::{future::pending, sync::Mutex, time::Duration};
use tokio::{sync::watch, time::Instant};

/// How long an action may wait for a worker, and an answer may be late.
pub const QUEUE: Duration = Duration::from_secs(60);

pub struct Pool {
    pub queue: Duration,
    /// Why nobody can use them now.
    lost: watch::Sender<Option<String>>,
    ran: Mutex<Ran>,
}
#[derive(Default)]
struct Ran {
    /// How many actions are on a worker now.
    now: usize,
    /// When the last one started or ended.
    last: Option<Instant>,
}
/// An action that is on a worker, until this is dropped.
pub struct Running<'a>(&'a Pool);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.count(|now| now - 1);
    }
}
impl Pool {
    pub fn new(queue: Duration) -> Self {
        Self {
            queue,
            lost: watch::Sender::new(None),
            ran: Mutex::default(),
        }
    }
    pub fn lose(&self, why: String) {
        self.lost.send_replace(Some(why));
    }
    pub fn regain(&self) {
        self.lost.send_replace(None);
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
    /// Whether a worker had an action since then. One that is busy says nothing for as long
    /// as the action takes.
    pub fn ran_since(&self, then: Instant) -> bool {
        let ran = self.ran.lock().unwrap();
        ran.now > 0 || ran.last.is_some_and(|last| last > then)
    }
}
