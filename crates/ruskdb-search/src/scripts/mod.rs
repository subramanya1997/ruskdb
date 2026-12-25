//! Scripts in searches: compiled once for a request and an index, and run in
//! an environment for each segment.

mod host;

use std::cell::RefCell;
use std::fmt;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use ruskdb_common::Problem;
use ruskdb_script::{Asked, Context, Env, Lang, Script, ScriptError};
use tantivy::{DocId, SegmentReader};

use self::host::Documents;
pub(crate) use self::host::Fields;
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// A script with its parameters, ready to be run on the documents of an
/// index.
#[derive(Clone)]
pub(crate) struct Ready(Arc<Inner>);

struct Inner {
    asked: Asked,
    script: Script,
    fields: Arc<Fields>,
    mishap: Mishap,
}

impl fmt::Display for Ready {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.asked.fmt(f)
    }
}

impl fmt::Debug for Ready {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Ready {
    /// Compiles a script, which may take a moment.
    pub fn new(
        asked: Asked,
        context: Context,
        fields: &Arc<Fields>,
        occasion: &Occasion,
    ) -> Result<Self, Problem> {
        let script = asked.compile(&occasion.scripts, context)?;
        let (fields, mishap) = (fields.clone(), occasion.mishap.clone());
        mishap.expect_scripts();
        let ready = Self(Arc::new(Inner { asked, script, fields, mishap }));
        if ready.script().lang() == Lang::Expression {
            // Names that mean nothing are found before any document is.
            ready.env(None).link()?;
        }
        Ok(ready)
    }

    pub fn script(&self) -> &Script {
        &self.0.script
    }

    pub fn mishap(&self) -> &Mishap {
        &self.0.mishap
    }

    fn env(&self, segment: Option<SegmentReader>) -> Env {
        let Inner { asked, script, fields, mishap } = &*self.0;
        // Filters are the only ones that are not given it.
        let has_source = script.context() != Context::Filter;
        let host = Documents::new(fields.clone(), segment, has_source, mishap.clone());
        let mut env = script.env(&asked.params).cancelled_by(mishap.flag());
        env.bind(Rc::new(host));
        env
    }

    /// The script on the documents of a segment.
    pub fn on(&self, segment: &SegmentReader) -> Run {
        let (ready, segment) = (self.clone(), segment.clone());
        Run { ready, segment, pace: Pace::new(), id: Arc::new(()), place: 0 }
    }
}

/// An environment and whom it is for. Left alone if the thread ends first:
/// what it would give its memory back to may be gone by then.
struct Seat {
    of: Weak<()>,
    env: Option<ManuallyDrop<Box<Env>>>,
}

thread_local! {
    /// Environments stay on the thread they were made on, while what runs a
    /// script has to be able to change it.
    static SEATS: RefCell<Vec<Seat>> = const { RefCell::new(Vec::new()) };
}

/// A script that runs on one document of a segment after the other.
pub(crate) struct Run {
    ready: Ready,
    segment: SegmentReader,
    pace: Pace,
    id: Arc<()>,
    place: usize,
}

impl Run {
    /// Runs the script on a document. None once the work on the request is
    /// over, be it because of this script.
    #[inline]
    pub fn on<T>(
        &mut self,
        doc: DocId,
        run: impl FnOnce(&mut Env) -> Result<T, Box<ScriptError>>,
    ) -> Option<T> {
        self.pace.step(self.ready.mishap());
        if self.is_over() {
            return None;
        }
        // Taken out while it runs: a script may lead to another one.
        let mut env = match self.take() {
            Some(env) => env,
            None => Box::new(self.ready.env(Some(self.segment.clone()))),
        };
        env.set_doc(doc);
        let result = run(&mut env);
        self.put(env);
        result.map_err(|error| self.ready.mishap().set(Problem::from(error))).ok()
    }

    /// Whether the work on the request has come to an end.
    pub fn is_over(&self) -> bool {
        self.ready.mishap().is_set()
    }

    fn is_mine(&self, seat: &Seat) -> bool {
        seat.of.as_ptr() == Arc::as_ptr(&self.id)
    }

    fn take(&self) -> Option<Box<Env>> {
        let env = SEATS.with_borrow_mut(|seats| {
            seats.get_mut(self.place).filter(|seat| self.is_mine(seat)).and_then(|seat| seat.env.take())
        });
        env.map(ManuallyDrop::into_inner)
    }

    fn put(&mut self, env: Box<Env>) {
        let env = Some(ManuallyDrop::new(env));
        let left_behind = SEATS.with_borrow_mut(|seats| {
            if let Some(seat) = seats.get_mut(self.place)
                && self.is_mine(seat)
            {
                seat.env = env;
                return None;
            }
            let seat = Seat { of: Arc::downgrade(&self.id), env };
            match seats.iter().position(|seat| seat.of.strong_count() == 0) {
                Some(free) => {
                    self.place = free;
                    std::mem::replace(&mut seats[free], seat).env
                }
                None => {
                    self.place = seats.len();
                    seats.push(seat);
                    None
                }
            }
        });
        // Not while the seats are in use: it may hold runs of its own.
        drop(left_behind.map(ManuallyDrop::into_inner));
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let mine = SEATS.try_with(|seats| {
            let mut seats = seats.try_borrow_mut().ok()?;
            seats.get_mut(self.place).filter(|seat| self.is_mine(seat))?.env.take()
        });
        drop(mine.ok().flatten().map(ManuallyDrop::into_inner));
    }
}
