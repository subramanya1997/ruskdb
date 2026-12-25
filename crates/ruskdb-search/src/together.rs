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

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use ruskdb_common::Result;
use ruskdb_split::TokenCounts;
use tantivy::query::{Bm25StatisticsProvider, Query};
use tantivy::schema::{Field, Schema};
use tantivy::{Searcher, SegmentReader, Term};

use crate::fetch::SystemColumns;
use crate::nested::levels::{Attached, Levels};
use crate::query::mishap::Mishap;
use crate::query::similarity::{FieldStats, documents_with_words, name_of_words};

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
    /// The nested objects in the documents, if these are documents.
    levels: Option<Arc<Levels>>,
    /// What these nested objects are among, if they are such.
    attached: Option<Attached>,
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
            levels: None,
            attached: None,
        })
    }

    /// With the nested objects that are in the documents.
    pub fn with(self, levels: Arc<Levels>) -> Self {
        Self { levels: Some(levels.clone()), ..self.among(&levels) }
    }

    /// For one of these levels of nested objects.
    pub fn among(self, levels: &Levels) -> Self {
        Self { attached: Some(levels.attach(&self.searcher)), ..self }
    }

    /// All nested objects of the split, if it has any.
    pub fn levels(&self) -> Option<Arc<Levels>> {
        self.levels.clone().or_else(|| self.attached.as_ref()?.levels())
    }

    /// The nested objects at a path, as if they were the documents. They are
    /// opened if they have not been yet.
    fn inside(&self, path: &str) -> Result<Option<Arc<Self>>> {
        let Some(levels) = self.levels() else { return Ok(None) };
        Ok(levels.at(path)?.map(|level| level.stats.split().clone()))
    }

    /// Only opened once somebody looks at a hit.
    pub fn system_columns(&self) -> Result<&SystemColumns> {
        if let Some(columns) = self.system.get() {
            return Ok(columns);
        }
        let columns = SystemColumns::open(self.searcher.segment_readers())?;
        Ok(self.system.get_or_init(|| columns))
    }

    /// How many documents have words in a field, as indexes that score
    /// together count them. Some fields of older formats do not know better
    /// than all of them.
    fn documents_with_words(&self, field: Field) -> tantivy::Result<u64> {
        let entry = self.searcher.schema().get_field_entry(field);
        match self.names {
            None if !entry.is_fast() && !entry.has_fieldnorms() => self.total_num_docs(),
            _ => documents_with_words(&self.searcher, field),
        }
    }

    /// Reads what the scores of a query go by, so that it is known.
    pub fn read_statistics(&self, query: &dyn Query) -> tantivy::Result<()> {
        let mut terms = Vec::new();
        query.query_terms(&mut |term, _| terms.push(term));
        let mut fields: Vec<Field> = terms.iter().map(|term| term.field()).collect();
        fields.sort_unstable();
        fields.dedup();
        for field in fields {
            FieldStats::new(&self.searcher, self, field)?;
        }
        terms.into_iter().try_for_each(|term| self.doc_freq(term).map(|_| ()))
    }

    /// How many words one of its segments has in a field.
    pub fn tokens_in(&self, segment: &SegmentReader, field: Field) -> tantivy::Result<u64> {
        let name = self.searcher.schema().get_field_name(field);
        match self.counts.get(segment.segment_id(), name) {
            Some(counted) => Ok(counted),
            None => Ok(segment.inverted_index(field)?.total_num_tokens()),
        }
    }

    /// The field whose documents with words `term` asks for.
    fn asked_for(&self, term: &Term) -> Option<Field> {
        if self.names != Some(term.field()) {
            return None;
        }
        self.searcher.schema().get_field(name_of_words(term.value().as_str()?)?).ok()
    }
}

impl Bm25StatisticsProvider for Split {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if let Some(tokens) = self.tokens.read().get(&field) {
            return Ok(*tokens);
        }
        let mut tokens = 0;
        for segment in self.searcher.segment_readers() {
            tokens += self.tokens_in(segment, field)?;
        }
        self.tokens.write().insert(field, tokens);
        Ok(tokens)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.searcher.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if let Some(doc_freq) = self.doc_freqs.read().get(term) {
            return Ok(*doc_freq);
        }
        let doc_freq = match self.asked_for(term) {
            Some(field) => self.documents_with_words(field)?,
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
    open: Arc<OnceLock<Open>>,
    shared: Arc<Shared>,
}

/// What is the same for the documents and for the nested objects in them.
#[derive(Default)]
struct Shared {
    needed: AtomicBool,
    /// The nested objects somebody asks about, by their paths. What their
    /// words are worth is a matter among them.
    inside: Mutex<BTreeMap<String, Arc<OnceLock<Open>>>>,
}

struct Open {
    /// The splits of the index itself.
    own: Sum,
    /// The same with those of other indexes whose words count as well.
    all: Option<Sum>,
    mishap: Mishap,
}

impl Open {
    fn of(
        splits: Vec<Arc<Split>>,
        others: Vec<Arc<Split>>,
        pool: &Arc<rayon::ThreadPool>,
        mishap: &Mishap,
    ) -> Self {
        let all = (!others.is_empty()).then(|| Sum::of(splits.clone(), others, pool.clone()));
        Self { own: Sum::of(splits, Vec::new(), pool.clone()), all, mishap: mishap.clone() }
    }
}

impl fmt::Debug for Together {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} splits", self.open.get().map_or(0, |open| open.own.splits.len()))
    }
}

impl Together {
    /// The same for the nested objects at a path. To be asked for before the
    /// splits are opened.
    pub fn inside(&self, path: &str) -> Arc<Self> {
        let open = self.shared.inside.lock().entry(path.to_string()).or_default().clone();
        Arc::new(Self { open, shared: self.shared.clone() })
    }

    /// Whether somebody asks about nested objects, which have to be opened
    /// then.
    pub fn looks_inside(&self) -> bool {
        !self.shared.inside.lock().is_empty()
    }

    /// Says that what a query matches depends on all splits.
    pub fn need(&self) {
        self.shared.needed.store(true, Relaxed);
    }

    pub fn is_needed(&self) -> bool {
        self.shared.needed.load(Relaxed)
    }

    pub fn is_open(&self) -> bool {
        self.open.get().is_some()
    }

    /// Makes the splits known to each other, before any of them is searched.
    /// Scores go by those of other indexes too if there are any. Whatever
    /// takes long ends when `mishap` says so. Call from a blocking thread if
    /// it [looks inside](Self::looks_inside).
    pub fn open(
        &self,
        splits: Vec<Arc<Split>>,
        others: Vec<Arc<Split>>,
        pool: Arc<rayon::ThreadPool>,
        mishap: Mishap,
    ) -> Result<()> {
        for (path, open) in &*self.shared.inside.lock() {
            let inside = |splits: &[Arc<Split>]| -> Result<Vec<Arc<Split>>> {
                pool.install(|| {
                    splits.par_iter().filter_map(|split| split.inside(path).transpose()).collect()
                })
            };
            let _ = open.set(Open::of(inside(&splits)?, inside(&others)?, &pool, &mishap));
        }
        // Opening them twice comes to the same.
        let _ = self.open.set(Open::of(splits, others, &pool, &mishap));
        Ok(())
    }

    /// What scores in the split of `searcher` go by.
    pub fn statistics<'a>(&'a self, searcher: &'a Searcher) -> &'a dyn Bm25StatisticsProvider {
        self.known().unwrap_or(searcher)
    }

    /// The same, where they are known to be open.
    pub fn known(&self) -> Option<&dyn Bm25StatisticsProvider> {
        self.open.get().map(|open| open.all.as_ref().unwrap_or(&open.own) as &dyn Bm25StatisticsProvider)
    }

    /// Something to be worked out from the words of all splits.
    pub fn choice<T>(self: &Arc<Self>) -> Choice<T> {
        self.need();
        self.for_scores()
    }

    /// The same for what only has a part in scores, for which the splits are
    /// opened together anyway.
    pub fn for_scores<T>(self: &Arc<Self>) -> Choice<T> {
        Choice { together: self.clone(), made: Arc::default() }
    }
}

/// Statistics of several splits, added up.
struct Sum {
    splits: Vec<Arc<Split>>,
    /// Those of other indexes.
    others: Vec<Arc<Split>>,
    /// For looking into many segments at a time.
    pool: Arc<rayon::ThreadPool>,
    doc_freqs: RwLock<HashMap<Term, u64>>,
    tokens: RwLock<HashMap<Field, u64>>,
}

impl Sum {
    fn of(splits: Vec<Arc<Split>>, others: Vec<Arc<Split>>, pool: Arc<rayon::ThreadPool>) -> Self {
        Self { splits, others, pool, doc_freqs: Default::default(), tokens: Default::default() }
    }

    fn schema(&self) -> Option<Schema> {
        self.splits.first().map(|split| split.searcher.schema().clone())
    }

    /// The field of another index with the same name and the same kind of
    /// words as this one.
    fn like(&self, field: Field, other: &Split) -> Option<Field> {
        let (own, schema) = (self.schema()?, other.searcher.schema());
        let entry = own.get_field_entry(field);
        let field = schema.get_field(entry.name()).ok()?;
        let theirs = schema.get_field_entry(field);
        let same = theirs.field_type().value_type() == entry.field_type().value_type();
        (theirs.is_indexed() && same).then_some(field)
    }

    /// Adds up what `own` says of each split of the index and `theirs` of
    /// each of another. Mostly they know, but it may have to be read from a
    /// bucket.
    fn add(
        &self,
        own: impl Fn(&Split) -> tantivy::Result<u64> + Sync,
        theirs: impl Fn(&Split) -> tantivy::Result<u64> + Sync,
    ) -> tantivy::Result<u64> {
        if self.others.is_empty() {
            return self.splits.iter().map(|split| own(split)).sum();
        }
        self.pool.install(|| {
            let own = self.splits.par_iter().map(|split| own(split));
            own.chain(self.others.par_iter().map(|split| theirs(split))).try_reduce(|| 0, |a, b| Ok(a + b))
        })
    }
}

impl Bm25StatisticsProvider for Sum {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if let Some(tokens) = self.tokens.read().get(&field) {
            return Ok(*tokens);
        }
        let tokens = self.add(
            |split| split.total_num_tokens(field),
            |other| self.like(field, other).map_or(Ok(0), |field| other.total_num_tokens(field)),
        )?;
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
        let value = term.value();
        let word = value.as_str();
        let asked_for = self.splits.first().and_then(|split| split.asked_for(term));
        // The same field has another number there.
        let theirs = |other: &Split| match (asked_for, word) {
            (Some(field), _) => {
                self.like(field, other).map_or(Ok(0), |field| other.documents_with_words(field))
            }
            (None, Some(word)) => self
                .like(term.field(), other)
                .map_or(Ok(0), |field| other.doc_freq(&Term::from_field_text(field, word))),
            // Of other values only these are weighed by how rare they are.
            (None, None) => match (value.as_bool(), self.like(term.field(), other)) {
                (Some(value), Some(field)) => other.doc_freq(&Term::from_field_bool(field, value)),
                _ => Ok(0),
            },
        };
        let doc_freq = self.add(|split| split.doc_freq(term), theirs)?;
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
            return choose(&Segments { readers, searcher, open: None }).map(Arc::new);
        };
        let splits = &open.own.splits;
        let readers = splits.iter().flat_map(|split| split.searcher.segment_readers()).collect();
        let segments = Segments { readers, searcher, open: Some(open) };
        // While a thread of the pool waits for others, it takes up other
        // work, which may ask for the same. So it does not wait for the
        // lock, nor keep it while it works.
        if rayon::current_thread_index().is_some() {
            if let Some(made) = self.made.try_lock().and_then(|made| made.clone()) {
                return Ok(made);
            }
            let chosen = Arc::new(choose(&segments)?);
            if let Some(mut made) = self.made.try_lock() {
                made.get_or_insert_with(|| chosen.clone());
            }
            return Ok(chosen);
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
    /// Of the split that is searched.
    searcher: &'a Searcher,
    open: Option<&'a Open>,
}

impl<'a> Segments<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a SegmentReader> {
        self.readers.iter().copied()
    }

    /// One of the splits they are of.
    pub fn searcher(&self) -> &'a Searcher {
        self.searcher
    }

    /// The statistics of all these segments and no others.
    pub fn statistics(&self) -> &'a dyn Bm25StatisticsProvider {
        self.open.map_or(self.searcher, |open| &open.own)
    }

    /// What is known of each segment, or else comes out of `work`. Threads
    /// are only woken if there is something to work out.
    pub fn recall<R: Send>(
        &self,
        known: impl Fn(&SegmentReader) -> Option<R> + Sync + Send,
        work: impl Fn(&SegmentReader) -> tantivy::Result<R> + Sync + Send,
    ) -> tantivy::Result<Vec<R>> {
        match self.readers.iter().map(|reader| known(reader)).collect() {
            Some(all) => Ok(all),
            None => self.each(|segment| known(segment).map_or_else(|| work(segment), Ok)),
        }
    }

    /// Does `work` in each segment, in several at a time if they are those
    /// of several splits. Once the time of the search is up, it leaves out
    /// the rest: nothing more will be found with what they say. The thread
    /// keeps its turn at the cores, as the others that have one may be
    /// waiting for what this comes to.
    pub fn each<R: Send>(
        &self,
        work: impl Fn(&SegmentReader) -> tantivy::Result<R> + Sync + Send,
    ) -> tantivy::Result<Vec<R>> {
        let Some(open) = self.open else { return self.readers.iter().map(|reader| work(reader)).collect() };
        let in_time = |reader: &&SegmentReader| {
            open.mishap.look_at(Instant::now());
            (!open.mishap.is_set()).then(|| work(reader))
        };
        match self.readers.len() {
            0 | 1 => self.readers.iter().filter_map(in_time).collect(),
            _ => open.own.pool.install(|| self.readers.par_iter().filter_map(in_time).collect()),
        }
    }
}
