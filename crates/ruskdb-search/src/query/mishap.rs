//! What goes wrong while documents are scored, where nothing can be returned
//! but a score.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::Mutex;
use ruskdb_common::{Error, Problem};
use tantivy::index::SegmentId;
use tantivy::{DocId, TERMINATED};

/// Ends the work on a request in one index: because of an error, because its
/// time is up, or because nobody waits for the answer any more. Whoever scores
/// looks here now and then, and finds nothing more once it is set.
#[derive(Debug, Clone, Default)]
pub(crate) struct Mishap(Arc<State>);

#[derive(Debug, Default)]
struct State {
    over: AtomicBool,
    problem: OnceLock<Problem>,
    deadline: Option<Instant>,
    /// Whether the deadline does not count any more.
    is_past_searching: AtomicBool,
    has_scripts: AtomicBool,
    has_shapes: AtomicBool,
    asks_numbers: AtomicBool,
    /// By segment the first document that a script was not done with when the
    /// work ended.
    missed: Mutex<HashMap<SegmentId, DocId>>,
}

impl Mishap {
    pub fn with_deadline(deadline: Option<Instant>) -> Self {
        Self(Arc::new(State { deadline, ..State::default() }))
    }

    pub fn has_deadline(&self) -> bool {
        self.0.deadline.is_some()
    }

    /// Ends the work because of an error. Keeps the first one only: a script
    /// that is told to stop fails too.
    pub fn set(&self, problem: Problem) {
        if !self.0.over.swap(true, Relaxed) {
            let _ = self.0.problem.set(problem);
        }
    }

    /// The same because something could not be read.
    pub fn unreadable(&self, error: Error) {
        self.set(match error {
            Error::Problem(problem) => *problem,
            error => Problem::new(500, "exception", error.to_string()),
        });
    }

    /// Ends the work without an error. What was found counts.
    pub fn end(&self) {
        self.0.over.store(true, Relaxed);
    }

    /// Ends the work if its time is up.
    pub fn look_at(&self, now: Instant) {
        if self.0.deadline.is_some_and(|deadline| now >= deadline) && !self.0.is_past_searching.load(Relaxed)
        {
            self.end();
        }
    }

    /// To be told of documents for which a script did not come to an end.
    pub fn miss(&self, segment: SegmentId, doc: DocId) {
        let mut missed = self.0.missed.lock();
        let first = missed.entry(segment).or_insert(doc);
        *first = doc.min(*first);
    }

    /// To be told of a document once all has been said about it. If the work
    /// ended meanwhile, something may be missing in that.
    pub fn done_with(&self, segment: SegmentId, doc: DocId) {
        if self.is_set() {
            self.miss(segment, doc);
        }
    }

    /// From which document of a segment on what is said is worth nothing, as
    /// the work ended before a script did.
    pub fn first_missed(&self, segment: SegmentId) -> DocId {
        self.0.missed.lock().get(&segment).copied().unwrap_or(TERMINATED)
    }

    /// Lets the work go on with what was found until now, however little
    /// that is: showing it takes no part in the time there is for searching.
    /// Tells whether the time was up.
    pub fn found_what_there_is(&self) -> Result<bool, Problem> {
        self.check()?;
        self.0.is_past_searching.store(true, Relaxed);
        Ok(self.0.over.swap(false, Relaxed))
    }

    /// Fails if something has gone wrong.
    pub fn check(&self) -> Result<(), Problem> {
        self.0.problem.get().map_or(Ok(()), |problem| Err(problem.clone()))
    }

    /// To be told of every script that may run.
    pub fn expect_scripts(&self) {
        self.0.has_scripts.store(true, Relaxed);
    }

    /// Whether the work may take much longer than most.
    pub fn has_scripts(&self) -> bool {
        self.0.has_scripts.load(Relaxed)
    }

    /// To be told of every shape that documents are compared with.
    pub fn expect_shapes(&self) {
        self.0.has_shapes.store(true, Relaxed);
    }

    /// Whether there are clauses that give up once the time is up. It takes
    /// them long to find something.
    pub fn may_give_up(&self) -> bool {
        self.has_scripts() || self.0.has_shapes.load(Relaxed)
    }

    /// To be told of every script that reads the versions or sequence numbers
    /// of documents.
    pub fn expect_numbers(&self) {
        self.0.asks_numbers.store(true, Relaxed);
    }

    pub fn asks_numbers(&self) -> bool {
        self.0.asks_numbers.load(Relaxed)
    }

    pub fn is_set(&self) -> bool {
        self.0.over.load(Relaxed)
    }

    /// The same for what takes long, and may have been busy when the time
    /// was up.
    pub fn is_due(&self) -> bool {
        self.look_at(Instant::now());
        self.is_set()
    }

    /// The same for scripts that work together.
    pub fn as_stop(&self) -> Rc<dyn Fn() -> bool> {
        let mishap = self.clone();
        Rc::new(move || mishap.is_due())
    }
}

/// Ends the work when it is dropped, as happens to a search whose client has
/// gone.
pub(crate) struct Abandoned(pub Mishap);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_counts() {
        let mishap = Mishap::default();
        assert!(!mishap.is_set());
        mishap.clone().set(Problem::bad("a", "first"));
        mishap.set(Problem::bad("b", "second"));
        assert!(mishap.is_set());
        assert_eq!(mishap.check().unwrap_err().reason, "first");
        assert!(mishap.found_what_there_is().is_err() && mishap.is_set());
    }

    #[test]
    fn what_fails_after_the_end_is_no_error() {
        let mishap = Mishap::with_deadline(Some(Instant::now()));
        mishap.look_at(Instant::now());
        mishap.set(Problem::bad("a", "cancelled"));
        assert!(mishap.is_set() && mishap.check().is_ok());
        // Late, but there is something to show.
        assert!(mishap.found_what_there_is().unwrap());
        mishap.look_at(Instant::now());
        assert!(!mishap.is_set());
        let endless = Mishap::default();
        endless.look_at(Instant::now());
        assert!(!endless.is_set());
        drop(Abandoned(endless.clone()));
        assert!(endless.is_set());
    }
}
