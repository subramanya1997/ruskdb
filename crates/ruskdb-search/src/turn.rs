//! Turns at the cores, for searches that may take long.
//!
//! Most searches are over in milliseconds and take one turn. One that runs a
//! script on every document may go on for minutes, and a few of those would
//! keep everybody else waiting. So they let others go first now and then.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};

use crate::query::mishap::Mishap;

/// How long a turn lasts before others go first.
const TURN: Duration = Duration::from_millis(50);
/// Pieces of work a thread of the pool may have begun and put aside for
/// another. Each takes room on its stack.
const MAX_ASIDE: u32 = 3;

/// The turns there are at a time.
#[derive(Debug)]
pub(crate) struct Cores {
    turns: Arc<Semaphore>,
    number: usize,
    waiting: AtomicUsize,
}

/// How busy the cores are with searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Load {
    /// How many searches may be at work at a time.
    pub most: usize,
    pub active: usize,
    pub waiting: usize,
}

impl Cores {
    pub fn new(number: usize) -> Self {
        Self { turns: Arc::new(Semaphore::new(number)), number, waiting: AtomicUsize::new(0) }
    }

    /// Waits for a turn, behind those who came earlier.
    pub async fn turn(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        struct Waiting<'a>(&'a AtomicUsize);

        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Relaxed);
            }
        }

        if let Ok(turn) = self.turns.clone().try_acquire_owned() {
            return Ok(turn);
        }
        self.waiting.fetch_add(1, Relaxed);
        let _waiting = Waiting(&self.waiting);
        self.turns.clone().acquire_owned().await
    }

    pub fn load(&self) -> Load {
        let active = self.number.saturating_sub(self.turns.available_permits());
        Load { most: self.number, active, waiting: self.waiting.load(Relaxed) }
    }
}

struct Turn {
    cores: Arc<Cores>,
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
pub(crate) fn during<T>(cores: &Arc<Cores>, permit: OwnedSemaphorePermit, work: impl FnOnce() -> T) -> T {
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
    let permit = futures::executor::block_on(cores.turn()).ok();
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
        let cores = Arc::new(Cores::new(1));
        let turn = || futures::executor::block_on(cores.turn()).unwrap();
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
        assert_eq!(cores.load().active, 0);
    }

    #[tokio::test]
    async fn who_waits_is_counted_until_there_is_a_turn_or_no_need() {
        let cores = Cores::new(2);
        let load = |active, waiting| assert_eq!(cores.load(), Load { most: 2, active, waiting });
        let (one, two) = (cores.turn().await.unwrap(), cores.turn().await.unwrap());
        load(2, 0);
        let (mut third, mut fourth) = (Box::pin(cores.turn()), Box::pin(cores.turn()));
        assert!(futures::poll!(&mut third).is_pending() && futures::poll!(&mut fourth).is_pending());
        load(2, 2);
        drop(fourth);
        load(2, 1);
        drop(one);
        let three = third.await.unwrap();
        load(2, 0);
        drop((two, three));
        load(0, 0);
    }

    #[test]
    fn nobody_has_a_turn_who_waits_for_others() {
        let cores = Arc::new(Cores::new(1));
        let permit = futures::executor::block_on(cores.turn()).unwrap();
        during(&cores, permit, || {
            assert_eq!(cores.load().active, 1);
            // Coming back for it is not worth it where the wait is short.
            on_pool(|| assert_eq!(cores.load().active, 1));
            may_take_long();
            on_pool(|| assert_eq!(cores.load().active, 0));
            assert_eq!(cores.load().active, 1);
        });
        assert_eq!(cores.load().active, 0);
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
