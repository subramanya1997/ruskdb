//! Scripts in searches: compiled once for a request and an index, and run in
//! an environment for each segment.

mod computed;
mod given;
mod host;
mod metric;
mod numbers;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result as OrError};
use ruskdb_script::{Asked, Context, Env, Lang, Limits, Script, ScriptError};
use ruskdb_split::{FieldScript, SourceVectors, read_error};
use tantivy::index::SegmentId;
use tantivy::{DocId, Searcher, SegmentReader};

use self::computed::Chain;
pub(crate) use self::computed::{Computed, Reader, number_text};
use self::host::Documents;
pub(crate) use self::host::{Copies, Fields};
pub(crate) use self::metric::MetricReady;
pub(crate) use self::numbers::{Numbered, OneOfThem, SEQ_NO, VERSION};
use crate::nested::given::Given;
use crate::nested::levels::{Levels, levels_of};
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// The splits a request has opened, by the segments in them: a segment does
/// not say where the files next to it are.
#[derive(Clone, Default)]
pub(crate) struct Splits(Arc<Mutex<HashMap<SegmentId, Searcher>>>);

impl Splits {
    pub fn add(&self, searcher: &Searcher) {
        let segments = searcher.segment_readers().iter().map(SegmentReader::segment_id);
        self.0.lock().extend(segments.map(|id| (id, searcher.clone())));
    }

    fn with(&self, segment: SegmentId) -> OrError<Searcher> {
        let found = self.0.lock().get(&segment).cloned();
        found.ok_or_else(Self::unknown)
    }

    /// The nested objects in a segment of a level.
    fn given(&self, level: usize, segment: SegmentId) -> OrError<Given> {
        Given::open(self.levels(level, segment)?, level, segment)
    }

    /// The vectors of a segment of documents, which are opened once.
    fn vectors(
        &self,
        segment: SegmentId,
        known: &mut Option<Arc<SourceVectors>>,
    ) -> OrError<Arc<SourceVectors>> {
        if let Some(known) = known {
            return Ok(known.clone());
        }
        let searcher = self.with(segment)?;
        let vectors = SourceVectors::open(searcher.index().directory(), &segment.uuid_string())?;
        Ok(known.insert(Arc::new(vectors)).clone())
    }

    /// The searcher that has a segment of a level.
    fn of_level(&self, level: usize, segment: SegmentId) -> OrError<Searcher> {
        let levels = self.levels(level, segment)?;
        levels.level(level)?.map(|level| level.stats.searcher().clone()).ok_or_else(Self::unknown)
    }

    fn levels(&self, level: usize, segment: SegmentId) -> OrError<Arc<Levels>> {
        let mut found = None;
        for searcher in self.0.lock().values() {
            let levels = levels_of(searcher).map_err(read_error)?;
            found = levels.filter(|levels| levels.ordinal(level, segment).is_some());
            if found.is_some() {
                break;
            }
        }
        found.ok_or_else(Self::unknown)
    }

    fn unknown() -> Error {
        Error::internal("a script runs on a split that has not been opened for it")
    }
}

impl fmt::Debug for Splits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} segments", self.0.lock().len())
    }
}

/// A script with its parameters, ready to be run on the documents of an
/// index.
#[derive(Clone)]
pub(crate) struct Ready(Arc<Inner>);

struct Inner {
    asked: Asked,
    script: Script,
    /// The runtime field it is for.
    field: Option<Box<str>>,
    /// Whether its loops may only go on for so long.
    is_bounded: bool,
    fields: Arc<Fields>,
    splits: Splits,
    mishap: Mishap,
}

impl PartialEq for Ready {
    /// Whether they are one and the same.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Ready {}

impl Hash for Ready {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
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
        Self::make(asked, context, false, fields, occasion)
    }

    /// The same to be tried out, with all the limits there are.
    pub fn to_try(
        asked: Asked,
        context: Context,
        fields: &Arc<Fields>,
        occasion: &Occasion,
    ) -> Result<Self, Problem> {
        Self::make(asked, context, true, fields, occasion)
    }

    fn make(
        asked: Asked,
        context: Context,
        is_bounded: bool,
        fields: &Arc<Fields>,
        occasion: &Occasion,
    ) -> Result<Self, Problem> {
        let script = asked.compile(&occasion.scripts, context)?;
        let (fields, splits, mishap) = (fields.clone(), occasion.splits.clone(), occasion.mishap.clone());
        fields.announce(&script, &mishap);
        let field = context.name().ends_with("_field").then(|| context.name().into());
        let inner = Inner { asked, script, field, is_bounded, fields, splits, mishap };
        let ready = Self(Arc::new(inner));
        if ready.script().lang() == Lang::Expression {
            // Names that mean nothing are found before any document is.
            ready.env(None, Chain::default()).link()?;
        }
        Ok(ready)
    }

    /// The script of a runtime field, which has been compiled. As in
    /// Elasticsearch its loops may go on forever only in queries.
    fn of_field(
        script: &FieldScript,
        name: &str,
        is_bounded: bool,
        fields: &Arc<Fields>,
        splits: &Splits,
        mishap: &Mishap,
    ) -> Self {
        let (asked, script, fields) = (script.asked.clone(), script.script.clone(), fields.clone());
        let (field, splits, mishap) = (Some(name.into()), splits.clone(), mishap.clone());
        Self(Arc::new(Inner { asked, script, field, is_bounded, fields, splits, mishap }))
    }

    pub fn script(&self) -> &Script {
        &self.0.script
    }

    pub fn mishap(&self) -> &Mishap {
        &self.0.mishap
    }

    fn env(&self, segment: Option<SegmentReader>, chain: Chain) -> Env {
        let Inner { asked, script, field, is_bounded, fields, splits, mishap } = &*self.0;
        // Filters are the only ones that are not given it.
        let has_source = script.context() != Context::Filter;
        let (fields, splits) = (fields.clone(), splits.clone());
        let host = Documents::new(fields, segment, splits, has_source, mishap.clone(), chain);
        let stop = mishap.clone();
        let mut env = script.env(&asked.params).stopped_when(move || stop.is_due());
        if *is_bounded {
            env = env.with_limits(Limits::default());
        }
        env.bind(Rc::new(host));
        if let Some(name) = field {
            env.name_field(name);
        }
        env
    }

    /// The script on the documents of a segment.
    pub fn on(&self, segment: &SegmentReader) -> Run {
        self.run(Some(segment), Chain::default())
    }

    /// The script for what is in no document.
    pub fn apart(&self) -> Run {
        self.run(None, Chain::default())
    }

    fn run(&self, segment: Option<&SegmentReader>, chain: Chain) -> Run {
        let (ready, segment) = (self.clone(), segment.cloned());
        let of_interest = |id| OF_INTEREST.with_borrow(|docs| docs.as_ref()?.get(&id).cloned());
        let only = segment.as_ref().and_then(|segment| of_interest(segment.segment_id()));
        Run { ready, segment, chain, only, pace: Pace::new(), id: Arc::new(()), place: 0 }
    }
}

/// Documents of some segments, in order.
type Docs = HashMap<SegmentId, Arc<Vec<DocId>>>;

thread_local! {
    static OF_INTEREST: RefCell<Option<Docs>> = const { RefCell::new(None) };
}

/// Does `work` that needs to know something about these documents alone. The
/// scripts it opens are not run on any other, which may well make them fail.
pub(crate) fn only_about<T>(docs: impl Iterator<Item = (SegmentId, DocId)>, work: impl FnOnce() -> T) -> T {
    struct Over;
    impl Drop for Over {
        fn drop(&mut self) {
            OF_INTEREST.set(None);
        }
    }
    let mut by_segment: HashMap<SegmentId, Vec<DocId>> = HashMap::new();
    docs.for_each(|(segment, doc)| by_segment.entry(segment).or_default().push(doc));
    let sorted = by_segment.into_iter().map(|(segment, mut docs)| {
        docs.sort_unstable();
        (segment, Arc::new(docs))
    });
    OF_INTEREST.set(Some(sorted.collect()));
    let _over = Over;
    work()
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
    segment: Option<SegmentReader>,
    chain: Chain,
    /// The documents somebody wants to know about, if not all of them.
    only: Option<Arc<Vec<DocId>>>,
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
        let result = self.attempt(doc, run);
        let result = result.and_then(|ran| ran.map_err(|error| self.mishap().set(Problem::from(error))).ok());
        // The time may as well have been up before it began.
        if let (None, true, Some(segment)) = (&result, self.is_over(), &self.segment) {
            self.mishap().miss(segment.segment_id(), doc);
        }
        result
    }

    /// The same for somebody who does something about an error.
    #[inline]
    pub fn attempt<T>(
        &mut self,
        doc: DocId,
        run: impl FnOnce(&mut Env) -> Result<T, Box<ScriptError>>,
    ) -> Option<Result<T, Box<ScriptError>>> {
        self.pace.step(self.ready.mishap());
        if self.is_over() || self.only.as_ref().is_some_and(|only| only.binary_search(&doc).is_err()) {
            return None;
        }
        // Taken out while it runs: a script may lead to another one.
        let mut env = match self.take() {
            Some(env) => env,
            None => Box::new(self.ready.env(self.segment.clone(), self.chain.clone())),
        };
        env.set_doc(doc);
        let result = run(&mut env);
        self.put(env);
        Some(result)
    }

    /// Whether the work on the request has come to an end.
    pub fn is_over(&self) -> bool {
        self.ready.mishap().is_set()
    }

    pub fn mishap(&self) -> &Mishap {
        self.ready.mishap()
    }

    /// Gives back what this thread holds for it. For a run that is used on
    /// one thread and dropped on another.
    pub fn rest(&self) {
        drop(self.take());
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
