//! What one run may use up: memory, work and depth.
//!
//! Scripts are written by whoever may call the API, and Rust can neither catch
//! a stack overflow nor a failed allocation. So everything that grows with the
//! input is counted before it happens. The counters live in the thread, not in
//! the interpreter, because values give their memory back when they are
//! dropped and compare themselves where no interpreter is at hand.

use std::cell::Cell;
use std::rc::Rc;

use crate::error::{Result, Thrown, painless_error, throw, throw_bare};
use crate::types;

/// Bounds for one run of a script.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Iterations of all loops together, as many as Elasticsearch allows.
    pub loop_iterations: u64,
    /// Bytes in strings, lists and maps alive at any moment.
    pub memory: usize,
    /// Steps of work: statements, calls, and elements or characters that
    /// built-in methods walk over. A step takes a few nanoseconds.
    pub work: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { loop_iterations: 1_000_000, memory: 64 << 20, work: 100_000_000 }
    }
}

impl Limits {
    /// For runs that somebody can stop. As in Elasticsearch their loops may go
    /// on until that happens, though not for minutes.
    pub(crate) fn stoppable(self) -> Self {
        Self { loop_iterations: u64::MAX, work: self.work.max(2_000_000_000), ..self }
    }
}

/// Tells whether a run is to stop.
pub(crate) type Stop = Rc<dyn Fn() -> bool>;

/// Levels of nested evaluation, across function calls. Each takes up to about
/// 200 bytes of stack when optimised and several times that when not, and
/// threads of the server have 2 MiB.
pub(crate) const MAX_DEPTH: u32 = if cfg!(debug_assertions) { 700 } else { 4_000 };

/// After how many steps the host is asked whether to stop.
const SLICE: i64 = 100_000;

struct Meter {
    live: Cell<usize>,
    live_limit: Cell<usize>,
    /// Counts down; the rest of the budget is in `reserve`.
    slice: Cell<i64>,
    reserve: Cell<u64>,
    loops: Cell<u64>,
    depth: Cell<u32>,
    /// Set once the run went too deep, which ends it. Comparing two values
    /// cannot fail, and would otherwise go down the next branch as far.
    overflown: Cell<bool>,
}

thread_local! {
    static METER: Meter = const {
        Meter {
            live: Cell::new(0),
            live_limit: Cell::new(usize::MAX),
            slice: Cell::new(i64::MAX),
            reserve: Cell::new(0),
            loops: Cell::new(0),
            depth: Cell::new(0),
            overflown: Cell::new(false),
        }
    };
}

/// The counters of an enclosing run, put back when this one ends: a runtime
/// field that a script reads may be a script itself.
pub(crate) struct Saved {
    live_limit: usize,
    slice: i64,
    reserve: u64,
    loops: u64,
    depth: u32,
    overflown: bool,
}

/// Memory that values on this thread take now.
pub(crate) fn live() -> usize {
    METER.with(|m| m.live.get())
}

/// Begins a run. Everything beyond `baseline` counts against its memory.
pub(crate) fn enter(limits: &Limits, baseline: usize) -> Saved {
    METER.with(|m| {
        let first = SLICE.min(limits.work.min(i64::MAX as u64) as i64);
        Saved {
            live_limit: m.live_limit.replace(baseline.saturating_add(limits.memory)),
            slice: m.slice.replace(first),
            reserve: m.reserve.replace(limits.work - first as u64),
            loops: m.loops.replace(limits.loop_iterations),
            depth: m.depth.get(),
            overflown: m.overflown.replace(false),
        }
    })
}

impl Drop for Saved {
    fn drop(&mut self) {
        METER.with(|m| {
            m.live_limit.set(self.live_limit);
            m.slice.set(self.slice);
            m.reserve.set(self.reserve);
            m.loops.set(self.loops);
            m.depth.set(self.depth);
            m.overflown.set(self.overflown);
        });
    }
}

/// Counts memory that now exists. `check` reports when it is too much.
#[inline]
pub(crate) fn alloc(bytes: usize) {
    METER.with(|m| m.live.set(m.live.get() + bytes));
}

#[inline]
pub(crate) fn free(bytes: usize) {
    METER.with(|m| m.live.set(m.live.get().saturating_sub(bytes)));
}

/// Refuses memory before it is allocated.
pub(crate) fn reserve(bytes: usize) -> Result<()> {
    METER.with(|m| match m.live.get().checked_add(bytes) {
        Some(sum) if sum <= m.live_limit.get() => Ok(()),
        _ => Err(out_of_memory()),
    })
}

/// Memory in use for as long as this lives.
pub(crate) struct Room(usize);

/// Makes room for something that is not a value of the script.
pub(crate) fn hold(bytes: usize) -> Result<Room> {
    reserve(bytes)?;
    alloc(bytes);
    Ok(Room(bytes))
}

impl Drop for Room {
    fn drop(&mut self) {
        free(self.0);
    }
}

/// Things copied out of a collection to go through them, while functions of
/// the script may run. They count as memory of the run, or a script could
/// hold any number of copies by calling itself.
pub(crate) struct Charged<T> {
    items: std::vec::IntoIter<T>,
    bytes: usize,
}

impl<T> Charged<T> {
    pub fn new(items: Vec<T>) -> Self {
        let bytes = items.capacity() * size_of::<T>();
        alloc(bytes);
        Self { items: items.into_iter(), bytes }
    }

    pub fn into_vec(mut self) -> Vec<T> {
        std::mem::take(&mut self.items).collect()
    }
}

impl<T> std::ops::Deref for Charged<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.items.as_slice()
    }
}

impl<T> Iterator for Charged<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.items.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

impl<T> DoubleEndedIterator for Charged<T> {
    fn next_back(&mut self) -> Option<T> {
        self.items.next_back()
    }
}

impl<T> Drop for Charged<T> {
    fn drop(&mut self) {
        free(self.bytes);
    }
}

#[cold]
fn out_of_memory() -> Thrown {
    throw(types::CIRCUIT_BREAKING, "the script uses more memory than one run may")
}

#[inline]
pub(crate) fn work(steps: usize) {
    METER.with(|m| m.slice.set(m.slice.get().saturating_sub(steps as i64)));
}

/// Whether the budget of steps is used up for now. Code that cannot fail,
/// such as comparing two values, stops early when it is.
#[inline]
pub(crate) fn exhausted() -> bool {
    METER.with(|m| m.slice.get() < 0 && m.reserve.get() <= m.slice.get().unsigned_abs())
}

/// Fails if the run has used too much, or was cancelled.
#[inline]
pub(crate) fn check(stop: Option<&Stop>) -> Result<()> {
    METER.with(
        |m| {
            if m.slice.get() >= 0 && m.live.get() <= m.live_limit.get() { Ok(()) } else { m.refill(stop) }
        },
    )
}

/// Counts an iteration of a loop.
#[inline]
pub(crate) fn iteration(stop: Option<&Stop>) -> Result<()> {
    METER.with(|m| {
        let left = m.loops.get();
        if left == 0 {
            return Err(painless_error(
                "The maximum number of statements that can be executed in a loop has been reached.",
            ));
        }
        m.loops.set(left - 1);
        m.slice.set(m.slice.get() - 1);
        if m.slice.get() >= 0 && m.live.get() <= m.live_limit.get() { Ok(()) } else { m.refill(stop) }
    })
}

impl Meter {
    #[cold]
    fn refill(&self, stop: Option<&Stop>) -> Result<()> {
        if self.live.get() > self.live_limit.get() {
            return Err(out_of_memory());
        }
        if stop.is_some_and(|is_due| is_due()) {
            return Err(throw(types::TASK_CANCELLED, "the script was cancelled"));
        }
        if self.overflown.get() {
            return Err(throw_bare(types::STACK_OVERFLOW));
        }
        let owed = -self.slice.get();
        let reserve = self.reserve.get();
        if owed > 0 && reserve <= owed as u64 {
            self.reserve.set(0);
            return Err(painless_error("The script does more work than one run may."));
        }
        let next = (reserve - owed as u64).min(SLICE as u64);
        self.reserve.set(reserve - owed as u64 - next);
        self.slice.set(next as i64);
        Ok(())
    }
}

/// Levels of nesting entered, left again when this is dropped.
pub(crate) struct Depth(u32);

pub(crate) fn descend(levels: u32) -> Result<Depth> {
    METER.with(|m| {
        let depth = m.depth.get().saturating_add(levels);
        if depth > MAX_DEPTH {
            m.overflown.set(true);
            m.slice.set(-1);
            m.reserve.set(0);
            return Err(throw_bare(types::STACK_OVERFLOW));
        }
        m.depth.set(depth);
        Ok(Depth(levels))
    })
}

impl Drop for Depth {
    fn drop(&mut self) {
        METER.with(|m| m.depth.set(m.depth.get().saturating_sub(self.0)));
    }
}
