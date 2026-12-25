//! Searching one split. Everything here is synchronous tantivy work and
//! must run on a blocking thread.
//!
//! The work is split so each part can take its cheapest route:
//!
//! - **Counting** uses index statistics where they are exact (everything,
//!   one term, a set of terms on a single-valued field) and only otherwise
//!   visits matching documents.
//! - **Top hits by score** run alone, which lets tantivy skip blocks of
//!   postings that cannot reach the current k-th score.
//! - **Top hits by a numeric or date field** visit segments best-first and
//!   skip any segment whose value range cannot beat the current k-th value.
//!
//! All of it fans out across the split's segments on a shared thread pool.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};

use rayon::prelude::*;
use ruskdb_common::{Error, FieldType, Result};
use ruskdb_split::{TokenCounts, read_error};
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::aggregation::{AggContextParams, AggregationLimitsGuard, DistributedAggregationCollector};
use tantivy::collector::{Count, TopDocs};
use tantivy::columnar::{Column, DynamicColumn, HasAssociatedColumnType};
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query, Weight};
use tantivy::schema::Field;
use tantivy::schema::IndexRecordOption;
use tantivy::tokenizer::TokenizerManager;
use tantivy::{DateTime, DocAddress, DocId, DocSet, Order, Searcher, SegmentReader, TERMINATED, Term};

/// A hit's rank key. All keys in one search are the same variant.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SortValue {
    Score(f32),
    Long(Option<i64>),
    Unsigned(Option<u64>),
    Double(Option<f64>),
    /// Microseconds since the epoch.
    Date(Option<i64>),
    Keyword(Option<String>),
}

impl SortValue {
    /// Ascending order among present values.
    fn cmp_present(&self, other: &Self) -> Ordering {
        fn opt<T: PartialOrd>(a: &Option<T>, b: &Option<T>) -> Option<Ordering> {
            match (a, b) {
                (Some(a), Some(b)) => a.partial_cmp(b),
                _ => None,
            }
        }
        let ordering = match (self, other) {
            (SortValue::Score(a), SortValue::Score(b)) => a.partial_cmp(b),
            (SortValue::Long(a), SortValue::Long(b)) | (SortValue::Date(a), SortValue::Date(b)) => opt(a, b),
            (SortValue::Unsigned(a), SortValue::Unsigned(b)) => opt(a, b),
            (SortValue::Double(a), SortValue::Double(b)) => opt(a, b),
            (SortValue::Keyword(a), SortValue::Keyword(b)) => opt(a, b),
            _ => None,
        };
        ordering.unwrap_or(Ordering::Equal)
    }

    fn is_missing(&self) -> bool {
        matches!(
            self,
            SortValue::Long(None)
                | SortValue::Unsigned(None)
                | SortValue::Double(None)
                | SortValue::Date(None)
                | SortValue::Keyword(None)
        )
    }

    /// Orders so that the best hit comes first. Missing values always sort
    /// last, whichever the direction.
    pub(crate) fn rank(&self, other: &Self, descending: bool) -> Ordering {
        match (self.is_missing(), other.is_missing()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let ordering = self.cmp_present(other);
                if descending { ordering.reverse() } else { ordering }
            }
        }
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        match self {
            SortValue::Score(s) => (*s).into(),
            SortValue::Long(v) => (*v).into(),
            SortValue::Unsigned(v) => (*v).into(),
            SortValue::Double(v) => (*v).into(),
            // Elasticsearch reports date sort values in epoch milliseconds.
            SortValue::Date(v) => v.map(|micros| micros.div_euclid(1000)).into(),
            SortValue::Keyword(v) => v.clone().into(),
        }
    }
}

/// How to rank hits, resolved against the mapping.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ranking {
    Score,
    Field { name: String, field_type: FieldType, descending: bool },
}

impl Ranking {
    pub(crate) fn descending(&self) -> bool {
        match self {
            Ranking::Score => true,
            Ranking::Field { descending, .. } => *descending,
        }
    }
}

/// Term statistics remembered per term.
const MAX_CACHED_TERMS: usize = 100_000;

/// A split's reader together with the scoring statistics read from it so
/// far.
///
/// Scoring a term needs its document frequency, which tantivy looks up in
/// every segment's term dictionary on every query; counting a term's
/// matches is the same lookup again. A split never changes, so each answer
/// is kept: a repeated term costs one dictionary lookup per segment (to
/// find its postings) where it used to cost three.
pub(crate) struct SplitStats {
    searcher: Searcher,
    doc_freqs: parking_lot::RwLock<HashMap<Term, u64>>,
    tokens: parking_lot::RwLock<HashMap<Field, u64>>,
    counts: TokenCounts,
    has_deletes: bool,
}

impl SplitStats {
    pub(crate) fn new(searcher: Searcher) -> Result<Self> {
        let counts = TokenCounts::of_index(searcher.index())?;
        let has_deletes = searcher.segment_readers().iter().any(SegmentReader::has_deletes);
        Ok(Self { searcher, doc_freqs: Default::default(), tokens: Default::default(), counts, has_deletes })
    }

    pub(crate) fn searcher(&self) -> &Searcher {
        &self.searcher
    }

    fn run<C: tantivy::collector::Collector>(&self, query: &dyn Query, collector: &C) -> Result<C::Fruit> {
        self.searcher.search_with_statistics_provider(query, collector, self).map_err(err)
    }
}

impl Bm25StatisticsProvider for SplitStats {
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
        Bm25StatisticsProvider::total_num_docs(&self.searcher)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if let Some(doc_freq) = self.doc_freqs.read().get(term) {
            return Ok(*doc_freq);
        }
        let doc_freq = Bm25StatisticsProvider::doc_freq(&self.searcher, term)?;
        let mut doc_freqs = self.doc_freqs.write();
        if doc_freqs.len() < MAX_CACHED_TERMS {
            doc_freqs.insert(term.clone(), doc_freq);
        }
        Ok(doc_freq)
    }
}

/// How the number of matching documents can be obtained.
#[derive(Debug, Clone)]
pub(crate) enum CountPlan {
    /// The caller already knows the total; do not compute it.
    Skip,
    /// One term: its document frequency is the count.
    Term(Term),
    /// Distinct terms of one field, any of which matches. On a segment where
    /// the field holds at most one value per document, no document can match
    /// two of them, so the count is the sum of their document frequencies.
    TermSum { field: String, terms: Vec<Term> },
    /// Ask the query, in the same pass as the top hits or in one of its own.
    Query { separate: Separate },
}

/// Whether counting apart from collecting the top hits pays off. Collected
/// alone, the top hits of some queries can skip most matches; collected
/// with a count, every match is visited once. Two full passes are the worst
/// of both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Separate {
    /// The top hits visit every match anyway (an intersection of terms).
    Never,
    /// The top hits skip most postings (a union of terms).
    Always,
    /// The top hits skip most of the work, but an exact count redoes all of
    /// it (a phrase). Worth it only when the count may stop early.
    WhenCapped,
}

pub(crate) struct LeafRequest {
    pub query: Box<dyn Query>,
    /// How many top hits to return; zero skips hit collection.
    pub top_k: usize,
    pub ranking: Ranking,
    pub aggs: Option<Aggregations>,
    pub tokenizers: TokenizerManager,
    pub count: CountPlan,
    /// Stop counting once this many matches are known, where counting is
    /// work of its own. `None` counts everything.
    pub count_limit: Option<u64>,
    /// Matches counted so far towards the limit by every split of the
    /// request, so together they count about `count_limit`, not that many
    /// each.
    pub counted: std::sync::atomic::AtomicU64,
}

/// Ranked hits of one split.
pub(crate) type Hits = Vec<(SortValue, DocAddress)>;

pub(crate) struct LeafResponse {
    pub total: u64,
    /// Counting stopped at the limit: there are at least `total` matches.
    pub total_capped: bool,
    pub hits: Vec<(SortValue, DocAddress)>,
    pub aggs: Option<IntermediateAggregationResults>,
}

pub(crate) fn agg_limits() -> AggregationLimitsGuard {
    // 500 MB of aggregation state and Elasticsearch's default bucket cap.
    AggregationLimitsGuard::new(Some(500 << 20), Some(65_535))
}

fn err(e: tantivy::TantivyError) -> Error {
    match e {
        tantivy::TantivyError::InvalidArgument(msg) | tantivy::TantivyError::SchemaError(msg) => {
            Error::InvalidRequest(msg)
        }
        tantivy::TantivyError::AggregationError(e) => Error::InvalidRequest(e.to_string()),
        other => read_error(other),
    }
}

/// Fetches what `query` will read for its terms (dictionary entries, posting
/// lists, positions, field norms) for every segment at once.
///
/// Tantivy reads these one after another, and gathers term statistics from
/// each segment in turn before searching any of them. Against a bucket that
/// is one round trip per term per segment. Issuing the same reads here, in
/// parallel, means the query that follows finds them all in the block cache,
/// so cold latency stops growing with the number of terms and segments.
///
/// `is_new` reports whether a term has not been warmed for this split yet;
/// warm queries skip the work. Failures are ignored: the query itself will
/// hit and report any real error.
pub(crate) fn warm_up(
    searcher: &Searcher,
    query: &dyn Query,
    io_pool: &rayon::ThreadPool,
    is_new: &dyn Fn(&Term, bool) -> bool,
) {
    let mut terms: Vec<(&Term, bool)> = Vec::new();
    query.query_terms(&mut |term, positions| {
        if is_new(term, positions) {
            terms.push((term, positions));
        }
    });
    if terms.is_empty() {
        return;
    }
    let mut fields: Vec<_> = terms.iter().map(|(term, _)| term.field()).collect();
    fields.sort();
    fields.dedup();
    let segments = searcher.segment_readers();
    io_pool.install(|| {
        rayon::join(
            || {
                segments.par_iter().for_each(|segment| {
                    terms.par_iter().for_each(|(term, positions)| {
                        let option = match positions {
                            true => IndexRecordOption::WithFreqsAndPositions,
                            false => IndexRecordOption::WithFreqs,
                        };
                        if let Ok(inverted) = segment.inverted_index(term.field()) {
                            let _ = inverted.read_postings(term, option);
                        }
                    });
                });
            },
            || {
                segments.par_iter().for_each(|segment| {
                    fields.par_iter().for_each(|field| {
                        let _ = segment.get_fieldnorms_reader(*field);
                    });
                });
            },
        );
    });
}

/// `single_valued` says the split is known to hold at most one value per
/// document in the field of a [`CountPlan::TermSum`].
pub(crate) fn search(
    split: &SplitStats,
    request: &LeafRequest,
    pool: &rayon::ThreadPool,
    single_valued: bool,
) -> Result<LeafResponse> {
    let single_pass = match request.count {
        CountPlan::Query { separate: Separate::Never } => true,
        CountPlan::Query { separate: Separate::WhenCapped } => request.count_limit.is_none(),
        _ => false,
    };
    let top = TopDocs::with_limit(request.top_k.max(1));

    // Aggregations visit every matching document anyway, so the count rides
    // along with them.
    if let Some(aggs) = &request.aggs {
        let context = AggContextParams::new(agg_limits(), request.tokenizers.clone());
        let collector = (Count, DistributedAggregationCollector::from_aggs(aggs.clone(), context));
        let (count, aggs) = split.run(&*request.query, &collector)?;
        let hits = match request.top_k {
            0 => Vec::new(),
            _ => top_hits(split, request, top, pool, false)?.0,
        };
        return Ok(LeafResponse { total: count as u64, total_capped: false, hits, aggs: Some(aggs) });
    }
    if request.top_k == 0 {
        let (total, total_capped) = count(split, request, pool, single_valued)?;
        return Ok(LeafResponse { total, total_capped, hits: Vec::new(), aggs: None });
    }
    let (hits, counted) = top_hits(split, request, top, pool, single_pass)?;
    let (total, total_capped) = match counted {
        Some(total) => (total, false),
        None => count(split, request, pool, single_valued)?,
    };
    Ok(LeafResponse { total, total_capped, hits, aggs: None })
}

/// The top hits, plus the total match count when `also_count` is set and
/// the ranking can produce it in the same pass.
fn top_hits(
    split: &SplitStats,
    request: &LeafRequest,
    top: TopDocs,
    pool: &rayon::ThreadPool,
    also_count: bool,
) -> Result<(Hits, Option<u64>)> {
    let searcher = split.searcher();
    let scored = |hits: Vec<(f32, DocAddress)>| {
        hits.into_iter().map(|(score, doc)| (SortValue::Score(score), doc)).collect()
    };
    match &request.ranking {
        Ranking::Score if also_count => {
            let (hits, count) = split.run(&*request.query, &(top.order_by_score(), Count))?;
            Ok((scored(hits), Some(count as u64)))
        }
        // Collected alone, so tantivy can prune with block-max scores.
        Ranking::Score => Ok((scored(split.run(&*request.query, &top.order_by_score())?), None)),
        Ranking::Field { name, field_type, descending } => {
            let kind = match field_type {
                FieldType::Long => KeyKind::Long,
                FieldType::UnsignedLong => KeyKind::Unsigned,
                FieldType::Boolean => KeyKind::Boolean,
                FieldType::Date => KeyKind::Date,
                FieldType::Double => KeyKind::Double,
                FieldType::Keyword => {
                    let order = if *descending { Order::Desc } else { Order::Asc };
                    let hits = split
                        .run(&*request.query, &top.order_by_string_fast_field(name, order))?
                        .into_iter()
                        .map(|(value, doc)| (SortValue::Keyword(value), doc))
                        .collect();
                    return Ok((hits, None));
                }
                _ => {
                    return Err(Error::InvalidRequest(format!(
                        "cannot sort on field [{name}] of type {field_type:?}"
                    )));
                }
            };
            top_by_field(searcher, request, name, kind, *descending, pool, also_count)
        }
    }
}

/// Runs `work` for every item, on the pool when there is more than one.
/// A hop onto the pool costs tens of microseconds, which is most of the
/// time a selective query takes on a single-segment split.
fn for_all<T: Sync, R: Send>(
    pool: &rayon::ThreadPool,
    items: &[T],
    work: impl Fn(&T) -> Result<R> + Sync + Send,
) -> Result<Vec<R>> {
    match items {
        [only] => Ok(vec![work(only)?]),
        _ => pool.install(|| items.par_iter().map(work).collect()),
    }
}

fn weight(searcher: &Searcher, query: &dyn Query) -> Result<Box<dyn Weight>> {
    query.weight(EnableScoring::disabled_from_searcher(searcher)).map_err(err)
}

/// The number of matches, and whether counting stopped at the limit.
fn count(
    split: &SplitStats,
    request: &LeafRequest,
    pool: &rayon::ThreadPool,
    single_valued: bool,
) -> Result<(u64, bool)> {
    let searcher = split.searcher();
    match &request.count {
        CountPlan::Skip => return Ok((0, false)),
        CountPlan::Term(term) if !split.has_deletes => {
            return Ok((split.doc_freq(term).map_err(err)?, false));
        }
        _ => {}
    }
    let weight = weight(searcher, &*request.query)?;
    // Only a count that is work of its own is worth cutting short.
    if let (Some(limit), CountPlan::Query { .. }) = (request.count_limit, &request.count)
        && !split.has_deletes
    {
        return count_up_to(&*weight, searcher.segment_readers(), limit, &request.counted);
    }
    let per_segment = |segment: &SegmentReader| -> Result<u64> {
        if let CountPlan::TermSum { terms, .. } = &request.count
            && single_valued
            && let Some(sum) = term_sum(segment, terms)?
        {
            return Ok(sum);
        }
        Ok(u64::from(weight.count(segment).map_err(err)?))
    };
    Ok((for_all(pool, searcher.segment_readers(), per_segment)?.into_iter().sum(), false))
}

/// Counts matches segment by segment, stopping once the request as a whole
/// (`shared`, fed by every split being searched) has counted `limit`.
/// Returns this split's count and whether it stopped early.
fn count_up_to(
    weight: &dyn Weight,
    segments: &[SegmentReader],
    limit: u64,
    shared: &std::sync::atomic::AtomicU64,
) -> Result<(u64, bool)> {
    use std::sync::atomic::Ordering::Relaxed;
    /// Matches counted between looks at the shared total.
    const STEP: u64 = 64;
    let mut total = 0u64;
    let mut unreported = 0u64;
    for segment in segments {
        if shared.load(Relaxed) >= limit {
            return Ok((total, true));
        }
        let mut scorer = weight.scorer(segment, 1.0).map_err(err)?;
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            total += 1;
            unreported += 1;
            if unreported == STEP {
                unreported = 0;
                if shared.fetch_add(STEP, Relaxed) + STEP >= limit {
                    return Ok((total, true));
                }
            }
            doc = scorer.advance();
        }
    }
    // Every match of this split was counted, so its count is exact.
    shared.fetch_add(unreported, Relaxed);
    Ok((total, false))
}

/// The summed document frequency of `terms`, if that equals the number of
/// documents matching any of them in this segment.
fn term_sum(segment: &SegmentReader, terms: &[Term]) -> Result<Option<u64>> {
    if segment.has_deletes() {
        return Ok(None);
    }
    let Some(first) = terms.first() else { return Ok(Some(0)) };
    let inverted = segment.inverted_index(first.field()).map_err(err)?;
    let mut sum = 0u64;
    for term in terms {
        sum += u64::from(inverted.doc_freq(term).map_err(read_error)?);
    }
    Ok(Some(sum))
}

#[derive(Debug, Clone, Copy)]
enum KeyKind {
    Long,
    Unsigned,
    Boolean,
    Date,
    Double,
}

/// Maps a float to an integer with the same ordering (and back).
fn f64_key(value: f64) -> i64 {
    let bits = value.to_bits() as i64;
    bits ^ (((bits >> 63) as u64) >> 1) as i64
}

fn key_f64(key: i64) -> f64 {
    f64::from_bits((key ^ (((key >> 63) as u64) >> 1) as i64) as u64)
}

/// Maps an unsigned number to a signed one with the same ordering (and back).
fn u64_key(value: u64) -> i64 {
    (value ^ (1 << 63)) as i64
}

fn key_u64(key: i64) -> u64 {
    key as u64 ^ (1 << 63)
}

/// A sort column whose values are exposed as order-preserving integers.
enum KeyColumn {
    Long(Column<i64>),
    Unsigned(Column<u64>),
    Boolean(Column<bool>),
    Date(Column<DateTime>),
    Double(Column<f64>),
}

impl KeyColumn {
    fn open(segment: &SegmentReader, name: &str, kind: KeyKind) -> Result<Self> {
        /// Empty if no document of the segment has a value, or none could
        /// when it was written.
        fn column<T>(segment: &SegmentReader, name: &str) -> Result<Column<T>>
        where
            T: PartialOrd + Default + HasAssociatedColumnType,
            DynamicColumn: Into<Option<Column<T>>>,
        {
            let column = segment.fast_fields().column_opt(name).map_err(err)?;
            Ok(column.unwrap_or_else(|| Column::build_empty_column(segment.max_doc())))
        }
        Ok(match kind {
            KeyKind::Long => KeyColumn::Long(column(segment, name)?),
            KeyKind::Unsigned => KeyColumn::Unsigned(column(segment, name)?),
            KeyKind::Boolean => KeyColumn::Boolean(column(segment, name)?),
            KeyKind::Date => KeyColumn::Date(column(segment, name)?),
            KeyKind::Double => KeyColumn::Double(column(segment, name)?),
        })
    }

    /// Smallest and largest key in the segment.
    fn bounds(&self) -> (i64, i64) {
        match self {
            KeyColumn::Long(c) => (c.min_value(), c.max_value()),
            KeyColumn::Unsigned(c) => (u64_key(c.min_value()), u64_key(c.max_value())),
            KeyColumn::Boolean(c) => (c.min_value().into(), c.max_value().into()),
            KeyColumn::Date(c) => {
                (c.min_value().into_timestamp_micros(), c.max_value().into_timestamp_micros())
            }
            KeyColumn::Double(c) => (f64_key(c.min_value()), f64_key(c.max_value())),
        }
    }

    fn key(&self, doc: DocId) -> Option<i64> {
        match self {
            KeyColumn::Long(c) => c.first(doc),
            KeyColumn::Unsigned(c) => c.first(doc).map(u64_key),
            KeyColumn::Boolean(c) => c.first(doc).map(i64::from),
            KeyColumn::Date(c) => c.first(doc).map(DateTime::into_timestamp_micros),
            KeyColumn::Double(c) => c.first(doc).map(f64_key),
        }
    }
}

/// What one segment contributes to a sorted top-k.
struct SegmentTop {
    /// `(rank, doc)`, where a larger rank is a better hit.
    valued: Vec<(i64, DocId)>,
    /// Matching documents without a value, in doc order, at most k.
    missing: Vec<DocId>,
    /// Every matching document in the segment, whether kept or not.
    matched: u64,
}

fn scan_segment(
    weight: &dyn Weight,
    segment: &SegmentReader,
    column: &KeyColumn,
    descending: bool,
    k: usize,
    threshold: Option<i64>,
    want_missing: bool,
) -> Result<SegmentTop> {
    // Min-heap on (rank, earlier doc wins), holding the best k so far.
    let mut heap: BinaryHeap<Reverse<(i64, Reverse<DocId>)>> = BinaryHeap::with_capacity(k + 1);
    let mut missing = Vec::new();
    let mut matched = 0u64;
    let alive = segment.alive_bitset();
    weight
        .for_each_no_score(segment, &mut |docs: &[DocId]| {
            for &doc in docs {
                if alive.is_some_and(|alive| alive.is_deleted(doc)) {
                    continue;
                }
                matched += 1;
                let Some(key) = column.key(doc) else {
                    if want_missing && missing.len() < k {
                        missing.push(doc);
                    }
                    continue;
                };
                let rank = if descending { key } else { !key };
                if threshold.is_some_and(|t| rank < t) {
                    continue;
                }
                if heap.len() < k {
                    heap.push(Reverse((rank, Reverse(doc))));
                } else if heap.peek().is_some_and(|Reverse((worst, _))| rank > *worst) {
                    // Docs arrive in increasing order, so on equal rank the
                    // one already held is the earlier doc and stays.
                    heap.pop();
                    heap.push(Reverse((rank, Reverse(doc))));
                }
            }
        })
        .map_err(err)?;
    let valued = heap.into_iter().map(|Reverse((rank, Reverse(doc)))| (rank, doc)).collect();
    Ok(SegmentTop { valued, missing, matched })
}

/// Top `k` matching documents ordered by a numeric or date field.
///
/// Segments are visited best-first in waves. Once k hits are held, a segment
/// whose best possible value is worse than the k-th is never opened. On
/// data that arrives in time order this turns "newest N" from a scan of
/// everything into a scan of the newest segment.
fn top_by_field(
    searcher: &Searcher,
    request: &LeafRequest,
    name: &str,
    kind: KeyKind,
    descending: bool,
    pool: &rayon::ThreadPool,
    also_count: bool,
) -> Result<(Hits, Option<u64>)> {
    let k = request.top_k;
    let weight = weight(searcher, &*request.query)?;
    let rank_of = |key: i64| if descending { key } else { !key };

    let mut segments = Vec::with_capacity(searcher.segment_readers().len());
    for (ord, segment) in searcher.segment_readers().iter().enumerate() {
        let column = KeyColumn::open(segment, name, kind)?;
        let (min, max) = column.bounds();
        let best = rank_of(if descending { max } else { min });
        segments.push((best, ord as u32, segment, column));
    }
    segments.sort_by_key(|(best, ord, ..)| (Reverse(*best), *ord));

    let mut top: Vec<(i64, u32, DocId)> = Vec::new();
    let mut missing: Vec<(u32, DocId)> = Vec::new();
    let mut matched = 0u64;
    // Segments never scanned, which still have to be counted.
    let mut skipped: Vec<&SegmentReader> = Vec::new();
    let wave = pool.current_num_threads().max(1);
    let mut done = false;
    for chunk in segments.chunks(wave) {
        let threshold = (top.len() >= k).then(|| top[k - 1].0);
        // Strictly worse only: an equal value could still win its tie-break.
        let (candidates, passed): (Vec<_>, Vec<_>) =
            chunk.iter().partition(|(best, ..)| !done && threshold.is_none_or(|t| *best >= t));
        skipped.extend(passed.into_iter().map(|(_, _, segment, _)| *segment));
        if candidates.is_empty() {
            // Segments are sorted best-first, so none after this qualifies.
            done = true;
            continue;
        }
        let want_missing = top.len() < k;
        let scanned = for_all(pool, &candidates, |(_, ord, segment, column)| {
            scan_segment(&*weight, segment, column, descending, k, threshold, want_missing)
                .map(|found| (*ord, found))
        })?;
        for (ord, found) in scanned {
            matched += found.matched;
            top.extend(found.valued.into_iter().map(|(rank, doc)| (rank, ord, doc)));
            missing.extend(found.missing.into_iter().map(|doc| (ord, doc)));
        }
        top.sort_by_key(|&(rank, ord, doc)| (Reverse(rank), ord, doc));
        top.truncate(k);
    }
    // The scan saw every match in the segments it visited; the rest are
    // counted without reading their values.
    let total = match also_count {
        true => {
            let counts =
                for_all(pool, &skipped, |segment| Ok(u64::from(weight.count(segment).map_err(err)?)))?;
            Some(matched + counts.into_iter().sum::<u64>())
        }
        false => None,
    };

    let value = |rank: i64| {
        let key = if descending { rank } else { !rank };
        match kind {
            KeyKind::Long | KeyKind::Boolean => SortValue::Long(Some(key)),
            KeyKind::Unsigned => SortValue::Unsigned(Some(key_u64(key))),
            KeyKind::Date => SortValue::Date(Some(key)),
            KeyKind::Double => SortValue::Double(Some(key_f64(key))),
        }
    };
    let absent = match kind {
        KeyKind::Long | KeyKind::Boolean => SortValue::Long(None),
        KeyKind::Unsigned => SortValue::Unsigned(None),
        KeyKind::Date => SortValue::Date(None),
        KeyKind::Double => SortValue::Double(None),
    };
    let mut hits: Vec<(SortValue, DocAddress)> =
        top.into_iter().map(|(rank, ord, doc)| (value(rank), DocAddress::new(ord, doc))).collect();
    if hits.len() < k {
        missing.sort();
        let room = k - hits.len();
        hits.extend(
            missing.into_iter().take(room).map(|(ord, doc)| (absent.clone(), DocAddress::new(ord, doc))),
        );
    }
    Ok((hits, total))
}

/// Document counts per term of a text or keyword field, read from the term
/// dictionary. Only deleted documents are looked at, to take them back out.
pub(crate) fn term_counts(
    searcher: &Searcher,
    field: tantivy::schema::Field,
    pool: &rayon::ThreadPool,
) -> Result<Vec<(String, u64)>> {
    let per_segment = for_all(pool, searcher.segment_readers(), |segment| {
        let inverted = segment.inverted_index(field).map_err(err)?;
        let entry = searcher.schema().get_field_entry(field);
        // What each term's count is to be reduced by, or `None` if only its
        // postings can tell.
        let deleted = match segment.alive_bitset() {
            None => Some(HashMap::new()),
            Some(alive) if entry.is_fast() => match segment.fast_fields().str(entry.name()).map_err(err)? {
                Some(values) => Some(terms_of_deleted(&values, alive, segment.max_doc())?),
                None => None,
            },
            Some(_) => None,
        };
        let mut stream = inverted.terms().stream().map_err(read_error)?;
        let mut counts = Vec::new();
        while stream.advance() {
            let Ok(term) = std::str::from_utf8(stream.key()) else { continue };
            let gone = match (&deleted, segment.alive_bitset()) {
                (Some(deleted), _) => deleted.get(term).copied().unwrap_or(0),
                (None, None) => 0,
                (None, Some(alive)) => {
                    let mut docs = inverted
                        .read_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)
                        .map_err(read_error)?;
                    let mut gone = 0;
                    while docs.doc() != TERMINATED {
                        gone += u64::from(alive.is_deleted(docs.doc()));
                        docs.advance();
                    }
                    gone
                }
            };
            let count = u64::from(stream.value().doc_freq).saturating_sub(gone);
            if count > 0 {
                counts.push((term.to_owned(), count));
            }
        }
        Ok(counts)
    })?;
    let mut counts: HashMap<String, u64> = HashMap::new();
    for (term, count) in per_segment.into_iter().flatten() {
        *counts.entry(term).or_default() += count;
    }
    Ok(counts.into_iter().collect())
}

/// How many deleted documents hold each term of a keyword field.
fn terms_of_deleted(
    values: &tantivy::columnar::StrColumn,
    alive: &tantivy::fastfield::AliveBitSet,
    max_doc: DocId,
) -> Result<HashMap<String, u64>> {
    let mut by_ordinal: HashMap<u64, u64> = HashMap::new();
    let mut held = Vec::new();
    for doc in (0..max_doc).filter(|&doc| alive.is_deleted(doc)) {
        held.clear();
        held.extend(values.term_ords(doc));
        // A document counts once however often it repeats a value.
        held.sort_unstable();
        held.dedup();
        for &ordinal in &held {
            *by_ordinal.entry(ordinal).or_default() += 1;
        }
    }
    let mut by_term = HashMap::with_capacity(by_ordinal.len());
    for (ordinal, count) in by_ordinal {
        let mut term = String::new();
        values.ord_to_str(ordinal, &mut term).map_err(read_error)?;
        by_term.insert(term, count);
    }
    Ok(by_term)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_keys_preserve_order_and_round_trip() {
        let values = [
            f64::NEG_INFINITY,
            -1e300,
            -2.5,
            -1.0,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            1e-300,
            1.0,
            2.5,
            f64::INFINITY,
        ];
        for pair in values.windows(2) {
            assert!(f64_key(pair[0]) <= f64_key(pair[1]), "{} vs {}", pair[0], pair[1]);
        }
        for value in values {
            assert_eq!(key_f64(f64_key(value)).to_bits(), value.to_bits());
        }
        assert!(f64_key(-1.0) < f64_key(1.0));
    }

    #[test]
    fn missing_values_rank_last_in_both_directions() {
        let (present, missing) = (SortValue::Long(Some(5)), SortValue::Long(None));
        for descending in [true, false] {
            assert_eq!(present.rank(&missing, descending), Ordering::Less);
            assert_eq!(missing.rank(&present, descending), Ordering::Greater);
        }
        assert_eq!(SortValue::Long(Some(9)).rank(&SortValue::Long(Some(1)), true), Ordering::Less);
        assert_eq!(SortValue::Long(Some(9)).rank(&SortValue::Long(Some(1)), false), Ordering::Greater);
    }
}
