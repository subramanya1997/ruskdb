//! Turns at the cores, for searches that may take long.
//!
//! Most searches are over in milliseconds and take one turn. One that runs a
//! script on every document may go on for minutes, and a few of those would
//! keep everybody else waiting. So they let others go first now and then.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::query::mishap::Mishap;

/// How long a turn lasts before others go first.
const TURN: Duration = Duration::from_millis(50);
/// Pieces of work a thread of the pool may have begun and put aside for
/// another. Each takes room on its stack.
const MAX_ASIDE: u32 = 3;

struct Turn {
    cores: Arc<Semaphore>,
    permit: Option<OwnedSemaphorePermit>,
    may_take_long: bool,
}

thread_local! {
    static HELD: RefCell<Option<Turn>> = const { RefCell::new(None) };
    static BEGAN: Cell<Option<Instant>> = const { Cell::new(None) };
    static ASIDE: Cell<u32> = const { Cell::new(0) };
}

/// Does `work` on this thread, which has been given a turn. The turn is over
/// when the work is, also if nobody waits for it any more.
pub(crate) fn during<T>(cores: &Arc<Semaphore>, permit: OwnedSemaphorePermit, work: impl FnOnce() -> T) -> T {
    struct Over;

    impl Drop for Over {
        fn drop(&mut self) {
            HELD.take();
        }
    }

    HELD.set(Some(Turn { cores: cores.clone(), permit: Some(permit), may_take_long: false }));
    BEGAN.set(Some(Instant::now()));
    let _over = Over;
    work()
}

/// Says that what this thread does now may take much longer than most.
pub(crate) fn may_take_long() {
    HELD.with_borrow_mut(|held| held.iter_mut().for_each(|turn| turn.may_take_long = true));
}

/// Does `work`, which has this thread wait for the pool. Where that may take
/// long, somebody else has the turn in the meantime.
pub(crate) fn on_pool<T>(work: impl FnOnce() -> T) -> T {
    match HELD.with_borrow(|held| held.as_ref().is_some_and(|turn| turn.may_take_long)) {
        true => aside(work),
        false => work(),
    }
}

/// Does `work` without a turn, and waits for a new one afterwards.
fn aside<T>(work: impl FnOnce() -> T) -> T {
    let permit = HELD.with_borrow_mut(|held| held.as_mut().and_then(|turn| turn.permit.take()));
    let had_one = permit.is_some();
    drop(permit);
    let done = work();
    if had_one {
        take_turn();
    }
    done
}

fn take_turn() {
    let cores = HELD.with_borrow(|held| held.as_ref().map(|turn| turn.cores.clone()));
    let Some(cores) = cores else { return };
    // The semaphore is never closed. Were it, there would be no turns to wait
    // for either.
    let permit = futures::executor::block_on(cores.acquire_owned()).ok();
    HELD.with_borrow_mut(|held| {
        if let Some(turn) = held {
            turn.permit = permit;
        }
    });
    BEGAN.set(Some(Instant::now()));
}

/// Lets others go first if this thread has been at work for long.
fn give_way(now: Instant) {
    let began = BEGAN.get().unwrap_or(now);
    BEGAN.set(Some(began));
    if now.saturating_duration_since(began) < TURN {
        return;
    }
    if rayon::current_thread_index().is_none() {
        return aside(|| ());
    }
    if ASIDE.get() < MAX_ASIDE {
        ASIDE.set(ASIDE.get() + 1);
        rayon::yield_now();
        ASIDE.set(ASIDE.get() - 1);
    }
    BEGAN.set(Some(Instant::now()));
}

/// Looks at the clock about once a millisecond, however long a step takes.
#[derive(Debug)]
pub(crate) struct Pace {
    left: u32,
    every: u32,
    looked: Instant,
}

impl Pace {
    const MOST: u32 = 1 << 16;

    pub fn new() -> Self {
        Self { left: 0, every: 1, looked: Instant::now() }
    }

    /// To be called before each step of something that may take long.
    #[inline]
    pub fn step(&mut self, mishap: &Mishap) {
        match self.left {
            0 => self.look(mishap),
            _ => self.left -= 1,
        }
    }

    /// The same for many small steps at once.
    #[inline]
    pub fn steps(&mut self, count: u32, mishap: &Mishap) {
        match self.left.checked_sub(count) {
            Some(left) => self.left = left,
            None => self.look(mishap),
        }
    }

    #[cold]
    fn look(&mut self, mishap: &Mishap) {
        let now = Instant::now();
        let took = now.saturating_duration_since(self.looked);
        if took < Duration::from_micros(500) {
            self.every = (self.every * 2).min(Self::MOST);
        } else if took > Duration::from_millis(2) {
            self.every = (self.every / 4).max(1);
        }
        self.left = self.every;
        mishap.look_at(now);
        give_way(now);
        // What others did meanwhile is not counted.
        self.looked = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work_for(time: Duration) {
        let (mut pace, mishap) = (Pace::new(), Mishap::default());
        let until = Instant::now() + time;
        while Instant::now() < until {
            pace.step(&mishap);
        }
    }

    #[test]
    fn long_work_lets_others_go_first() {
        let cores = Arc::new(Semaphore::new(1));
        let turn = || futures::executor::block_on(cores.clone().acquire_owned()).unwrap();
        let first = turn();
        std::thread::scope(|scope| {
            let long = scope.spawn(|| {
                during(&cores, first, || work_for(Duration::from_millis(400)));
                Instant::now()
            });
            let short = scope.spawn(|| {
                during(&cores, turn(), || ());
                Instant::now()
            });
            assert!(short.join().unwrap() < long.join().unwrap());
        });
        assert_eq!(cores.available_permits(), 1);
    }

    #[test]
    fn nobody_has_a_turn_who_waits_for_others() {
        let cores = Arc::new(Semaphore::new(1));
        let permit = cores.clone().try_acquire_owned().unwrap();
        during(&cores, permit, || {
            assert_eq!(cores.available_permits(), 0);
            // Coming back for it is not worth it where the wait is short.
            on_pool(|| assert_eq!(cores.available_permits(), 0));
            may_take_long();
            on_pool(|| assert_eq!(cores.available_permits(), 1));
            assert_eq!(cores.available_permits(), 0);
        });
        assert_eq!(cores.available_permits(), 1);
        assert_eq!(on_pool(|| 5), 5);
    }

    #[test]
    fn work_on_the_pool_lets_other_work_go_first() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let done = std::sync::OnceLock::new();
        pool.scope(|scope| {
            scope.spawn(|_| {
                work_for(Duration::from_millis(400));
                assert!(done.get().is_some(), "the other one is still waiting");
            });
            pool.spawn_fifo(|| ());
            scope.spawn(|_| done.set(()).unwrap());
        });
    }

    #[test]
    fn time_runs_out() {
        let mishap = Mishap::with_deadline(Some(Instant::now() + Duration::from_millis(20)));
        let mut pace = Pace::new();
        let began = Instant::now();
        while !mishap.is_set() {
            pace.step(&mishap);
            assert!(began.elapsed() < Duration::from_secs(20));
        }
    }
}
