//! Results that are not stored yet. Compression and disk writes slow a build down also at the
//! lowest priority, so they wait until nobody compiles, but not when they take space or files
//! that others need.
use super::{
    services::folder,
    stage::{Stage, Weight},
};
use std::{
    collections::VecDeque,
    fs::File,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::Duration,
};

/// What is left to do for a result. The first step of all of them comes first.
#[derive(Clone, Copy)]
pub enum Step {
    /// Read what it made. Until then nothing may happen to that.
    Read,
    /// Pack it and send it.
    Store,
    /// Store what only saves time.
    State,
}
/// Who may be slowed down by this.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Pace {
    /// Somebody compiles.
    #[default]
    Wait,
    /// That has lasted long enough.
    Slow,
    /// Nobody compiles, or somebody waits for the results.
    Full,
}
struct Job {
    /// What it keeps until it is done.
    stage: Option<Arc<Stage>>,
    weight: Weight,
    /// False: there is no space to wait any longer.
    run: Box<dyn FnOnce(bool) + Send>,
}
#[derive(Default)]
pub struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}
#[derive(Default)]
struct State {
    /// Copies do not wait at all: they take space of their own.
    copies: VecDeque<Job>,
    steps: [VecDeque<Job>; 3],
    running: usize,
    pace: Pace,
    /// What all of them keep.
    held: Weight,
}
const THREADS: usize = 8;
impl State {
    fn left(&self) -> usize {
        self.running + self.copies.len() + self.steps.iter().map(VecDeque::len).sum::<usize>()
    }
    fn next(&mut self) -> Option<Job> {
        if self.running == THREADS {
            return None;
        }
        let most = match self.pace {
            Pace::Full => THREADS,
            // Without files a compile cannot even ask.
            _ if self.held.many() => THREADS,
            Pace::Wait if self.held.bytes <= self.held.free / 4 => 0,
            _ => THREADS / 4,
        };
        let mut steps = self.steps.iter_mut().filter(|_| self.running < most);
        let copy = self.copies.pop_front();
        copy.or_else(|| steps.find_map(VecDeque::pop_front))
    }
    /// Results whose files were deleted meanwhile take space too, so they wait no longer. The
    /// newest ones are given up if that is more than a quarter of what is free, as for copies.
    fn too_much(&mut self) -> Vec<Job> {
        let free = |j: &Job| Some(j.stage.as_ref()?.weight()).filter(|w| w.files > 0);
        let only = |j: &Job| j.stage.as_ref().map_or(0, |s| s.only_here());
        for waiting in &mut self.steps {
            if let Some(now) = waiting.iter().rev().find_map(free) {
                self.held.free = now.free;
            }
            for job in std::mem::take(waiting) {
                match only(&job) {
                    0 => waiting.push_back(job),
                    _ => self.copies.push_back(job),
                }
            }
        }
        let mut all: u64 = self.copies.iter().map(only).sum();
        let mut gone = Vec::new();
        while let Some(last) = self.copies.iter().rposition(|j| only(j) > 0) {
            if all <= free(&self.copies[last]).map_or(0, |w| w.free) / 4 {
                break;
            }
            let job = self.copies.remove(last).unwrap();
            all = all.saturating_sub(only(&job));
            gone.push(job);
        }
        gone
    }
}
impl Weight {
    /// Half of the files that this process may open.
    fn many(&self) -> bool {
        self.files > files().rlim_cur / 2
    }
}
impl Queue {
    /// `run` gets false if there is no space to wait any longer.
    pub fn add(
        &self,
        step: Step,
        stage: Option<Arc<Stage>>,
        run: impl FnOnce(bool) + Send + 'static,
    ) {
        let weight = stage.as_ref().map(|s| s.weight()).unwrap_or_default();
        let copied = stage.as_ref().is_some_and(|s| s.copied());
        let mut s = self.state.lock().unwrap();
        s.held.files += weight.files;
        s.held.bytes += weight.bytes;
        if weight.files > 0 {
            s.held.free = weight.free;
        }
        let to = match copied {
            true => &mut s.copies,
            false => &mut s.steps[step as usize],
        };
        to.push_back(Job {
            stage,
            weight,
            run: Box::new(run),
        });
        self.changed.notify_all();
    }
    pub fn pace(&self, pace: Pace) {
        let mut s = self.state.lock().unwrap();
        if std::mem::replace(&mut s.pace, pace) != pace {
            self.changed.notify_all();
        }
    }
    /// Call this again and again: what waits may not take space that others need.
    pub fn make_room(&self) {
        let mut s = self.state.lock().unwrap();
        let before = s.copies.len();
        let gone = s.too_much();
        if s.copies.len() > before {
            self.changed.notify_all();
        }
        for job in gone {
            s = self.finish(s, job, false);
        }
    }
    /// How many results are not stored yet.
    pub fn left(&self) -> usize {
        self.state.lock().unwrap().left()
    }
    /// Wait until everything is stored, but at most this long.
    pub fn wait(&self, longest: Duration) -> bool {
        let s = self.state.lock().unwrap();
        let busy = |s: &mut State| s.left() > 0;
        let s = self.changed.wait_timeout_while(s, longest, busy).unwrap().0;
        s.left() == 0
    }
    /// Do what waits, a few results at a time.
    pub fn start(&'static self) {
        for _ in 0..THREADS {
            thread::spawn(|| {
                let mut s = self.state.lock().unwrap();
                loop {
                    s = match s.next() {
                        Some(job) => self.finish(s, job, true),
                        None => self.changed.wait(s).unwrap(),
                    };
                }
            });
        }
    }
    fn finish<'a>(
        &'a self,
        mut s: MutexGuard<'a, State>,
        job: Job,
        room: bool,
    ) -> MutexGuard<'a, State> {
        s.running += 1;
        drop(s);
        // Then only this result is not stored.
        let _ = catch_unwind(AssertUnwindSafe(|| (job.run)(room)));
        drop(job.stage);
        let mut s = self.state.lock().unwrap();
        s.running -= 1;
        s.held.files -= job.weight.files;
        s.held.bytes -= job.weight.bytes;
        self.changed.notify_all();
        s
    }
}
/// What waits is open, and the usual limit is low. Call this while the process has one thread:
/// later Linux stops everyone who opens a file for about 10 ms whenever the table of open files
/// grows, at 64 files, 128 and so on.
pub fn many_files() {
    // macOS allows no more than this.
    const MANY: libc::rlim_t = 10240;
    let mut most = files();
    let many = most.rlim_max.min(MANY);
    most.rlim_cur = if cfg!(target_os = "macos") {
        many
    } else {
        most.rlim_max
    };
    unsafe {
        libc::setrlimit(libc::RLIMIT_NOFILE, &most);
        libc::close(libc::fcntl(0, libc::F_DUPFD, many as libc::c_int - 1));
    }
}
fn files() -> libc::rlimit {
    let mut most = unsafe { std::mem::zeroed() };
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut most) };
    most
}
/// Everyone who compiles for this user on this machine holds it, in any session.
fn lock() -> Option<File> {
    File::create(folder().ok()?.join("compiling")).ok()
}
/// Somebody compiles until the file is dropped, also by the end of this process.
pub fn compiling() -> Option<File> {
    lock().filter(|f| f.lock_shared().is_ok())
}
pub fn nobody_compiles() -> bool {
    lock().is_none_or(|f| f.try_lock().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::space::Space;
    use std::sync::mpsc::channel;
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn everything_is_read_before_anything_is_packed() {
        let mut s = State {
            pace: Pace::Full,
            ..State::default()
        };
        let (tell, told) = channel();
        for (step, name) in [(Step::State, 3), (Step::Store, 2), (Step::Read, 1)] {
            let tell = tell.clone();
            s.steps[step as usize].push_back(Job {
                stage: None,
                weight: Weight::default(),
                run: Box::new(move |_| tell.send(name).unwrap()),
            });
        }
        while let Some(job) = s.next() {
            (job.run)(true);
        }
        drop(tell);
        assert_eq!(told.iter().collect::<Vec<_>>(), [1, 2, 3]);
    }
    #[test]
    fn results_wait_until_nobody_compiles() {
        let queue: &'static Queue = Box::leak(Box::default());
        let (tell, told) = channel();
        let add = |name: &'static str, stage| {
            let tell = tell.clone();
            let job = move |_| tell.send(name).unwrap();
            queue.add(Step::Store, stage, job);
        };
        queue.start();
        add("one", None);
        add("two", None);
        assert!(!queue.wait(SECOND / 5));
        assert_eq!((told.try_recv().ok(), queue.left()), (None, 2));
        // A copy takes space, so it does not wait.
        let dir = tempfile::tempdir().unwrap();
        let copy = Stage::new(&Space::new(dir.path()).unwrap()).unwrap();
        copy.take(1).unwrap();
        add("copy", Some(Arc::new(copy)));
        assert_eq!(told.recv_timeout(9 * SECOND).unwrap(), "copy");
        queue.pace(Pace::Full);
        assert!(queue.wait(9 * SECOND));
        queue.pace(Pace::Wait);
        assert_eq!(told.try_iter().count(), 2);
        // A step can add the next one, and nothing is lost if one fails.
        queue.add(Step::Store, None, |_| panic!("on purpose"));
        let next = tell.clone();
        queue.add(Step::Store, None, move |_| {
            queue.add(Step::State, None, move |_| next.send("next").unwrap());
        });
        assert!(!queue.wait(SECOND / 5));
        queue.pace(Pace::Full);
        assert!(queue.wait(9 * SECOND));
        assert_eq!(told.try_iter().collect::<Vec<_>>(), ["next"]);
    }
    #[test]
    fn a_few_go_on_when_it_takes_long_or_holds_much() {
        let mut state = State::default();
        let taken = |s: &mut State| {
            s.running = 0;
            s.steps[0].extend((0..20).map(|_| Job {
                stage: None,
                weight: Weight::default(),
                run: Box::new(|_| ()),
            }));
            while s.next().is_some() {
                s.running += 1;
            }
            s.running
        };
        assert_eq!(taken(&mut state), 0);
        state.pace = Pace::Slow;
        assert_eq!(taken(&mut state), THREADS / 4);
        state.pace = Pace::Wait;
        (state.held.bytes, state.held.free) = (26, 100);
        assert_eq!(taken(&mut state), THREADS / 4);
        state.held.free = 200;
        assert_eq!(taken(&mut state), 0);
        state.held.files = u64::MAX;
        assert_eq!(taken(&mut state), THREADS);
        state.held.files = 0;
        state.pace = Pace::Full;
        assert_eq!(taken(&mut state), THREADS);
    }
}
