//! The splits of an index that are searched together.
//!
//! What a word is worth depends on how common it is, and which words stand
//! in for a mistyped one depends on which there are. Neither may depend on
//! which documents happen to share a split: hits of different splits are
//! ranked against each other, and merging splits must not move them. So
//! where a search needs to know, all its splits are opened first, and each
//! is searched with what they come to together.
//!
//! These are the splits left after pruning by time. Those outside of the
//! range asked for hold no match, and opening them would undo what pruning
//! is for.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use ruskdb_common::Result;
use ruskdb_split::TokenCounts;
use tantivy::query::Bm25StatisticsProvider;
use tantivy::schema::Field;
use tantivy::{Searcher, SegmentReader, Term};

use crate::fetch::SystemColumns;
use crate::query::similarity::documents_with;

/// Term statistics remembered per term.
const MAX_CACHED_TERMS: usize = 100_000;

/// A split's reader together with the statistics read from it so far.
///
/// Scoring a term needs its document frequency, which tantivy looks up in
/// every segment's term dictionary on every query; counting a term's
/// matches is the same lookup again. A split never changes, so each answer
/// is kept: a repeated term costs one dictionary lookup per segment (to
/// find its postings) where it used to cost three.
pub(crate) struct Split {
    pub searcher: Searcher,
    pub has_deletes: bool,
    doc_freqs: RwLock<HashMap<Term, u64>>,
    tokens: RwLock<HashMap<Field, u64>>,
    counts: TokenCounts,
    /// Where documents list the names of their fields.
    names: Option<Field>,
    system: OnceLock<SystemColumns>,
}

impl Split {
    pub fn new(searcher: Searcher) -> Result<Self> {
        Ok(Self {
            has_deletes: searcher.segment_readers().iter().any(SegmentReader::has_deletes),
            counts: TokenCounts::of_index(searcher.index())?,
            names: searcher.schema().get_field("_field_names").ok(),
            searcher,
            doc_freqs: Default::default(),
            tokens: Default::default(),
            system: OnceLock::new(),
        })
    }

    /// Only opened once somebody looks at a hit.
    pub fn system_columns(&self) -> Result<&SystemColumns> {
        if let Some(columns) = self.system.get() {
            return Ok(columns);
        }
        let columns = SystemColumns::open(self.searcher.segment_readers())?;
        Ok(self.system.get_or_init(|| columns))
    }

    /// The field with a column that `term` is the name of. Documents do not
    /// list those, as the column knows.
    fn column_named(&self, term: &Term) -> Option<Field> {
        if self.names != Some(term.field()) {
            return None;
        }
        let schema = self.searcher.schema();
        let field = schema.get_field(term.value().as_str()?).ok()?;
        schema.get_field_entry(field).is_fast().then_some(field)
    }
}

impl Bm25StatisticsProvider for Split {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if let Some(tokens) = self.tokens.read().get(&field) {
            return Ok(*tokens);
        }
        let name = self.searcher.schema().get_field_name(field);
        let mut tokens = 0;
        for segment in self.searcher.segment_readers() {
            tokens += match self.counts.get(segment.segment_id(), name) {
                Some(counted) => counted,
                None => segment.inverted_index(field)?.total_num_tokens(),
            };
        }
        self.tokens.write().insert(field, tokens);
        Ok(tokens)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.searcher.total_num_docs()
    }

    /// For the name of a field, the documents that have the field.
    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if let Some(doc_freq) = self.doc_freqs.read().get(term) {
            return Ok(*doc_freq);
        }
        let doc_freq = match self.column_named(term) {
            Some(field) => documents_with(&self.searcher, field)?,
            None => Bm25StatisticsProvider::doc_freq(&self.searcher, term)?,
        };
        let mut doc_freqs = self.doc_freqs.write();
        if doc_freqs.len() < MAX_CACHED_TERMS {
            doc_freqs.insert(term.clone(), doc_freq);
        }
        Ok(doc_freq)
    }
}

/// What the splits of a search know of each other. Nothing until they are
/// open, and nothing at all if nobody has to know.
#[derive(Default)]
pub(crate) struct Together {
    needed: AtomicBool,
    open: OnceLock<Open>,
}

struct Open {
    splits: Vec<Arc<Split>>,
    /// Those of other indexes whose words count as well.
    others: Vec<Arc<Split>>,
    /// For looking into many segments at a time.
    pool: Arc<rayon::ThreadPool>,
    doc_freqs: RwLock<HashMap<Term, u64>>,
    tokens: RwLock<HashMap<Field, u64>>,
}

impl fmt::Debug for Together {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} splits", self.open.get().map_or(0, |open| open.splits.len()))
    }
}

impl Together {
    /// Says that what a query matches depends on all splits.
    pub fn need(&self) {
        self.needed.store(true, Relaxed);
    }

    pub fn is_needed(&self) -> bool {
        self.needed.load(Relaxed)
    }

    pub fn is_open(&self) -> bool {
        self.open.get().is_some()
    }

    /// Makes the splits known to each other, before any of them is searched.
    pub fn open(&self, splits: Vec<Arc<Split>>, others: Vec<Arc<Split>>, pool: Arc<rayon::ThreadPool>) {
        let (doc_freqs, tokens) = Default::default();
        // Opening them twice comes to the same.
        let _ = self.open.set(Open { splits, others, pool, doc_freqs, tokens });
    }

    /// What scores in the split of `searcher` go by.
    pub fn statistics<'a>(&'a self, searcher: &'a Searcher) -> &'a dyn Bm25StatisticsProvider {
        match self.open.get() {
            Some(open) => open,
            None => searcher,
        }
    }

    /// The same, where they are known to be open.
    pub fn known(&self) -> Option<&dyn Bm25StatisticsProvider> {
        self.open.get().map(|open| open as &dyn Bm25StatisticsProvider)
    }

    /// Something to be worked out from the words of all splits.
    pub fn choice<T>(self: &Arc<Self>) -> Choice<T> {
        self.need();
        Choice { together: self.clone(), made: Arc::default() }
    }
}

impl Open {
    /// The sum over all splits, of which those of another index are asked
    /// about their field of the same name and kind.
    fn sum(
        &self,
        field: Field,
        count: &dyn Fn(&Split, Field) -> tantivy::Result<u64>,
    ) -> tantivy::Result<u64> {
        let mut sum = 0;
        for split in &self.splits {
            sum += count(split, field)?;
        }
        let Some(first) = self.splits.first() else { return Ok(sum) };
        let entry = first.searcher.schema().get_field_entry(field);
        for split in &self.others {
            let schema = split.searcher.schema();
            if let Ok(field) = schema.get_field(entry.name())
                && let theirs = schema.get_field_entry(field)
                && theirs.is_indexed()
                && theirs.field_type().value_type() == entry.field_type().value_type()
            {
                sum += count(split, field)?;
            }
        }
        Ok(sum)
    }
}

impl Bm25StatisticsProvider for Open {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if let Some(tokens) = self.tokens.read().get(&field) {
            return Ok(*tokens);
        }
        let tokens = self.sum(field, &|split, field| split.total_num_tokens(field))?;
        self.tokens.write().insert(field, tokens);
        Ok(tokens)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.splits.iter().chain(&self.others).map(|split| split.total_num_docs()).sum()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if let Some(doc_freq) = self.doc_freqs.read().get(term) {
            return Ok(*doc_freq);
        }
        let word = term.value();
        let doc_freq =
            self.sum(term.field(), &|split, field| match (field == term.field(), word.as_str()) {
                (true, _) => split.doc_freq(term),
                // The same field has another number there.
                (false, Some(word)) => split.doc_freq(&Term::from_field_text(field, word)),
                (false, None) => Ok(0),
            })?;
        self.doc_freqs.write().insert(term.clone(), doc_freq);
        Ok(doc_freq)
    }
}

/// Something that is worked out from the words of all splits, for example
/// which of them stand in for a mistyped one. It is the same in every split
/// and worked out once.
pub(crate) struct Choice<T> {
    together: Arc<Together>,
    made: Arc<Mutex<Option<Arc<T>>>>,
}

impl<T> Clone for Choice<T> {
    fn clone(&self) -> Self {
        Self { together: self.together.clone(), made: self.made.clone() }
    }
}

impl<T> Default for Choice<T> {
    /// From the words of one split.
    fn default() -> Self {
        Self { together: Arc::default(), made: Arc::default() }
    }
}

impl<T> fmt::Debug for Choice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "among {:?}", self.together)
    }
}

impl<T> Choice<T> {
    /// What it comes to in the split of `searcher`.
    pub fn of(
        &self,
        searcher: &Searcher,
        choose: impl FnOnce(&Segments<'_>) -> tantivy::Result<T>,
    ) -> tantivy::Result<Arc<T>> {
        let Some(open) = self.together.open.get() else {
            let readers = searcher.segment_readers().iter().collect();
            return choose(&Segments { readers, pool: None }).map(Arc::new);
        };
        let readers = open.splits.iter().flat_map(|split| split.searcher.segment_readers()).collect();
        let segments = Segments { readers, pool: Some(&open.pool) };
        // While a thread of the pool waits for others, it takes up other
        // work, which may ask for the same. So it neither keeps nor waits
        // for the lock.
        if rayon::current_thread_index().is_some() {
            let made = self.made.try_lock().and_then(|made| made.clone());
            return made.map_or_else(|| choose(&segments).map(Arc::new), Ok);
        }
        let mut made = self.made.lock();
        if let Some(made) = &*made {
            return Ok(made.clone());
        }
        let chosen = Arc::new(choose(&segments)?);
        *made = Some(chosen.clone());
        Ok(chosen)
    }
}

/// The segments that words are looked for in.
pub(crate) struct Segments<'a> {
    readers: Vec<&'a SegmentReader>,
    pool: Option<&'a rayon::ThreadPool>,
}

impl<'a> Segments<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a SegmentReader> {
        self.readers.iter().copied()
    }

    /// Does `work` in each segment, in several at a time if they are those
    /// of several splits. The thread keeps its turn at the cores, as the
    /// others that have one may be waiting for what this comes to.
    pub fn each<R: Send>(
        &self,
        work: impl Fn(&SegmentReader) -> tantivy::Result<R> + Sync + Send,
    ) -> tantivy::Result<Vec<R>> {
        match self.pool {
            Some(pool) => pool.install(|| self.readers.par_iter().map(|reader| work(reader)).collect()),
            None => self.readers.iter().map(|reader| work(reader)).collect(),
        }
    }
}
