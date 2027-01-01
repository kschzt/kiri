//! Whether waiting for contents takes longer than making them here.
use super::{Remote, LOOK, MAX_BATCH};
use crate::Blob;
use anyhow::Result;
use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    pin::pin,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    time::Duration,
};
use tokio::time::{timeout, Instant};

/// The speed is that of the last half to whole second. Less says more about when the server
/// began to answer.
const SPAN: Duration = Duration::from_secs(1);

/// To compile takes less time than to wait. It is no fault of the store.
#[derive(Debug)]
pub enum Slower {
    /// Than to wait for an answer. Nobody knows what it would have been.
    Answer,
    /// Than to fetch something that is there: so many bytes, which take so long.
    Contents(u64, Duration),
}
impl fmt::Display for Slower {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Answer => "the answer takes longer than to make it",
            Self::Contents(..) => "to fetch it would take longer than to make it",
        })
    }
}
impl std::error::Error for Slower {}

/// The only rule: `left` bytes at `speed` bytes a second, or `without` them.
fn is_quicker(left: u64, speed: f64, without: Duration) -> bool {
    left as f64 <= speed * without.as_secs_f64()
}
/// What was asked for on one connection and is not here, and how fast it comes.
#[derive(Default)]
pub struct Pace(Mutex<Line>);
#[derive(Default)]
struct Line {
    next: u64,
    /// The bytes that each fetch still waits for. What two commands get from one fetch is here
    /// once.
    coming: BTreeMap<u64, (Blob, u64)>,
    /// What came in which time, while enough was asked for to fill the line. A line with little
    /// to do says nothing about its speed.
    came: f64,
    took: Duration,
    last: Option<Instant>,
}
impl Line {
    fn is_full(&self) -> bool {
        self.coming.values().map(|c| c.1).sum::<u64>() >= MAX_BATCH
    }
    /// Time counts up to now if the line was full since the last event.
    fn pass(&mut self) {
        let now = Instant::now();
        if let (Some(last), true) = (self.last, self.is_full()) {
            self.took += now - last;
        }
        self.last = Some(now);
        while self.took > SPAN {
            self.took /= 2;
            self.came /= 2.0;
        }
    }
    /// None as long as nobody can know.
    fn speed(&self) -> Option<f64> {
        (self.took >= SPAN / 2).then(|| self.came / self.took.as_secs_f64())
    }
    /// Those who fetch at the same time share the line, so `mine` are here when each of the
    /// others has got as much, or all it wants.
    fn left(&self, mine: &BTreeMap<Blob, u64>) -> u64 {
        let mut mine = mine.clone();
        let mut others = Vec::new();
        for (b, left) in self.coming.values() {
            match mine.get_mut(b) {
                Some(mine) => *mine = (*mine).min(*left),
                None => others.push(*left),
            }
        }
        let mine: u64 = mine.values().sum();
        mine + others.into_iter().map(|o| o.min(mine)).sum::<u64>()
    }
}
/// One fetch. What it still waits for is forgotten with it.
pub struct Coming(Arc<Pace>, u64);
impl Pace {
    pub fn fetch(self: &Arc<Self>, b: &Blob) -> Coming {
        let mut line = self.0.lock().unwrap();
        line.pass();
        line.next += 1;
        let n = line.next;
        line.coming.insert(n, (b.clone(), b.size));
        Coming(Arc::clone(self), n)
    }
    fn check(&self, mine: &BTreeMap<Blob, u64>, without: Duration) -> Result<(), Slower> {
        let mut line = self.0.lock().unwrap();
        line.pass();
        let (left, speed) = (line.left(mine), line.speed());
        if speed.is_none_or(|s| is_quicker(left, s, without)) {
            return Ok(());
        }
        let rest = Duration::try_from_secs_f64(left as f64 / speed.unwrap_or_default());
        Err(Slower::Contents(left, rest.unwrap_or(Duration::MAX)))
    }
}
impl Coming {
    pub fn came(&self, bytes: u64) {
        let mut line = self.0 .0.lock().unwrap();
        line.pass();
        if line.is_full() {
            line.came += bytes as f64;
        }
        if let Some((_, left)) = line.coming.get_mut(&self.1) {
            *left = left.saturating_sub(bytes);
        }
    }
}
impl Drop for Coming {
    fn drop(&mut self) {
        let mut line = self.0 .0.lock().unwrap();
        line.pass();
        line.coming.remove(&self.1);
    }
}
impl Remote {
    /// Do `f`, which fetches `mine`, unless a command that takes `without` is done sooner. Asked
    /// before it begins and while it goes on: others may come, or be done, and what the command
    /// takes can become known. Not while nothing moves on the line: whether the server hangs is
    /// then to be seen first, and for all.
    pub async fn unless_slower<T>(
        &self,
        f: impl Future<Output = Result<T>>,
        mine: impl Fn() -> BTreeMap<Blob, u64>,
        without: impl Fn() -> Option<Duration>,
    ) -> Result<T> {
        let mut f = pin!(f);
        let mut moved = None;
        loop {
            let before = moved.replace(self.moved.load(Relaxed));
            if let (Some(without), true) = (without(), moved != before) {
                self.pace.check(&mine(), without)?;
            }
            if let Ok(done) = timeout(LOOK, &mut f).await {
                return done;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl Pace {
        fn is_worth(&self, mine: &BTreeMap<Blob, u64>, without: Duration) -> bool {
            self.check(mine, without).is_ok()
        }
    }
    const MB: u64 = 1 << 20;
    fn blob(name: &str, size: u64) -> Blob {
        let hash = Blob::bytes(name.as_bytes()).hash;
        Blob { hash, size }
    }
    fn all(some: &[&Blob]) -> BTreeMap<Blob, u64> {
        some.iter().map(|b| ((*b).clone(), b.size)).collect()
    }
    /// A line that brings 10 MiB a second, for `ms`.
    async fn runs(c: &Coming, ms: u64) {
        for _ in 0..ms / 10 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            c.came(MB / 10);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn a_command_waits_only_for_what_comes_sooner_than_it_is_made() {
        let (s, pace) = (Duration::from_secs, Arc::new(Pace::default()));
        let (large, mine) = (blob("large", 100 * MB), blob("mine", 10 * MB));
        let first = pace.fetch(&large);
        // Nobody can know yet.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(pace.is_worth(&all(&[&mine]), s(0)));
        runs(&first, 3000).await;
        // Both get half of the line.
        assert!(!pace.is_worth(&all(&[&mine]), Duration::from_millis(1900)));
        assert!(pace.is_worth(&all(&[&mine]), Duration::from_millis(2100)));
        // One that has little to fetch does not wait for all of the large one.
        let small = blob("small", MB);
        assert!(pace.is_worth(&all(&[&small]), Duration::from_millis(250)));
        // What another command fetches already counts once, and only what is missing of it.
        assert!(!pace.is_worth(&all(&[&large]), Duration::from_millis(6900)));
        assert!(pace.is_worth(&all(&[&large]), Duration::from_millis(7100)));
        // What nobody fetches any more does not count.
        drop(first);
        assert!(pace.is_worth(&all(&[&mine]), Duration::from_millis(1100)));
    }
    #[tokio::test(start_paused = true)]
    async fn a_line_with_little_to_do_has_no_speed() {
        let pace = Arc::new(Pace::default());
        for n in 0..100 {
            let c = pace.fetch(&blob(&n.to_string(), 1000));
            tokio::time::sleep(Duration::from_millis(40)).await;
            c.came(1000);
        }
        let mine = blob("mine", 10 * MB);
        assert!(pace.is_worth(&all(&[&mine]), Duration::from_millis(1)));
    }
    #[tokio::test(start_paused = true)]
    async fn a_line_that_stands_still_gets_slower() {
        let pace = Arc::new(Pace::default());
        let large = pace.fetch(&blob("large", 100 * MB));
        runs(&large, 3000).await;
        let mine = blob("mine", MB);
        assert!(pace.is_worth(&all(&[&mine]), Duration::from_millis(400)));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!pace.is_worth(&all(&[&mine]), Duration::from_millis(400)));
    }
}
