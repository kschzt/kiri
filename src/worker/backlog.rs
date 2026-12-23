//! When a result is hashed, packed and sent. A session does that when it takes nothing
//! from the build: while processors are free, and when Cargo has ended. Low priority is
//! not enough, as an idle thread slows the one that shares its processor core.
use super::stage::Stage;
use std::{
    fs,
    sync::{Condvar, Mutex},
    thread::{self, available_parallelism},
    time::{Duration, Instant},
};

/// By default nothing waits.
#[derive(Default)]
pub struct Backlog {
    state: Mutex<State>,
    changed: Condvar,
}
#[derive(Default)]
struct State {
    /// Cargo is at work.
    building: bool,
    /// The size of the files that wait. They may have no name any more.
    held: u64,
    /// How many may start although Cargo is at work.
    free: usize,
}
impl Backlog {
    pub fn while_building() -> Self {
        let backlog = Self::default();
        backlog.state.lock().unwrap().building = true;
        backlog
    }
    pub fn build_ended(&self) {
        self.state.lock().unwrap().building = false;
        self.changed.notify_all();
    }
    /// Wait until the files of `stage` may be read and stored, but at most this long.
    pub fn wait(&self, stage: &Stage, longest: Option<Duration>) {
        let (size, began) = (stage.size(), Instant::now());
        let mut s = self.state.lock().unwrap();
        s.held += size;
        while s.building && s.free == 0 {
            let left = longest.map_or(Duration::MAX, |l| l.saturating_sub(began.elapsed()));
            let full = stage.space().is_some_and(|free| s.held > free / 4);
            if full || left.is_zero() {
                break;
            }
            s = match longest {
                Some(_) => self.changed.wait_timeout(s, left).unwrap().0,
                None => self.changed.wait(s).unwrap(),
            };
        }
        s.free = s.free.saturating_sub(1);
        s.held -= size;
    }
    /// Look for free processors as long as Cargo is at work.
    pub fn watch(&self) {
        let mut before = processors();
        while self.state.lock().unwrap().building {
            thread::sleep(Duration::from_millis(100));
            let now = processors();
            // Two may share a core, and then one slows the other. While more than half of
            // them are idle, there is a core for each.
            let free = free(&before, &now).saturating_sub(now.len() / 2);
            before = now;
            self.state.lock().unwrap().free = free;
            (0..free).for_each(|_| self.changed.notify_one());
        }
    }
}
/// The time that each processor this process may use was idle, and all its time.
type Times = Vec<(u64, u64)>;
#[cfg(target_os = "linux")]
fn processors() -> Times {
    let mut ours: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&ours);
    if unsafe { libc::sched_getaffinity(0, size, &mut ours) } != 0 {
        return vec![];
    }
    let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
    let times = stat.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let cpu: usize = words.next()?.strip_prefix("cpu")?.parse().ok()?;
        // user, nice, system, idle, waiting for a disk, ...
        let times: Vec<u64> = words.take(8).map_while(|w| w.parse().ok()).collect();
        let used = cpu < 8 * size && unsafe { libc::CPU_ISSET(cpu, &ours) };
        used.then(|| Some((times.get(3)? + times.get(4)?, times.iter().sum())))?
    });
    times.collect()
}
#[cfg(not(target_os = "linux"))]
fn processors() -> Times {
    vec![]
}
/// How many processors nobody used between the two.
fn free(before: &Times, now: &Times) -> usize {
    // A container that may use only a part of their time cannot tell from this.
    let all = available_parallelism().map_or(1, usize::from) >= now.len();
    if !all || before.len() != now.len() {
        return 0;
    }
    let shares = before.iter().zip(now).map(|(b, n)| {
        let (idle, all) = (n.0.saturating_sub(b.0), n.1.saturating_sub(b.1));
        idle as f64 / all.max(1) as f64
    });
    shares.sum::<f64>() as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, sync::mpsc::channel};

    #[test]
    fn results_wait_for_a_free_processor_or_the_end_of_the_build() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"result").unwrap();
        let mut stage = Stage::new().unwrap();
        stage.hold("result", file.path()).unwrap();
        let (backlog, (tell, told)) = (Backlog::while_building(), channel());
        thread::scope(|s| {
            for _ in 0..3 {
                let (tell, stage, backlog) = (tell.clone(), &stage, &backlog);
                s.spawn(move || {
                    backlog.wait(stage, None);
                    tell.send(()).unwrap();
                });
            }
            let soon = || told.recv_timeout(Duration::from_millis(200)).is_ok();
            assert!(!soon());
            backlog.state.lock().unwrap().free = 1;
            backlog.changed.notify_one();
            assert!(soon() && !soon());
            backlog.build_ended();
            assert!(soon() && soon());
        });
        assert_eq!(backlog.state.lock().unwrap().held, 0);
        Backlog::while_building().wait(&stage, Some(Duration::from_millis(1)));
        // Without a session nothing waits.
        Backlog::default().wait(&stage, None);
    }
    #[test]
    fn a_processor_is_free_if_it_was_idle_all_the_time() {
        let n = available_parallelism().map_or(1, usize::from);
        let (before, idle) = (vec![(5, 9); n], vec![(15, 19); n]);
        assert_eq!(free(&before, &idle), n);
        assert_eq!(free(&before, &vec![(5, 19); n]), 0);
        assert_eq!(free(&vec![(5, 9); n + 1], &vec![(15, 19); n + 1]), 0);
    }
}
