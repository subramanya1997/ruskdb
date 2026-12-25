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
//! - **Top hits by anything else** are found in [`crate::top`].
//!
//! All of it fans out across the split's segments on a shared thread pool.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use ruskdb_common::{Error, Result};
use ruskdb_split::{TokenCounts, read_error};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Searcher, SegmentReader, TERMINATED, Term};

use crate::aggs;
use crate::fetch::SystemColumns;
use crate::nested::levels::{Attached, Levels};
use crate::ranking::{Key, Ranking};
use crate::restrict::{Ranges, Restricted, Share};
use crate::top::{Candidate, Top, Wanted, top};
use crate::turn;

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
    system: OnceLock<SystemColumns>,
    attached: Option<Attached>,
    /// The nested objects in the documents, if these are documents.
    levels: Option<Arc<Levels>>,
}

impl SplitStats {
    pub(crate) fn new(searcher: Searcher) -> Result<Self> {
        let counts = TokenCounts::of_index(searcher.index())?;
        let has_deletes = searcher.segment_readers().iter().any(SegmentReader::has_deletes);
        Ok(Self {
            searcher,
            doc_freqs: Default::default(),
            tokens: Default::default(),
            counts,
            has_deletes,
            system: OnceLock::new(),
            attached: None,
            levels: None,
        })
    }

    /// With the nested objects that are in the documents.
    pub fn with(self, levels: Arc<Levels>) -> Self {
        Self { levels: Some(levels.clone()), ..self.within(&levels) }
    }

    /// For one of these levels of nested objects.
    pub fn within(self, levels: &Levels) -> Self {
        Self { attached: Some(levels.attach(&self.searcher)), ..self }
    }

    /// All nested objects of the split, if it has any.
    pub fn levels(&self) -> Option<Arc<Levels>> {
        self.levels.clone().or_else(|| self.attached.as_ref()?.levels())
    }

    pub(crate) fn searcher(&self) -> &Searcher {
        &self.searcher
    }

    /// Only opened once somebody looks at a hit.
    pub(crate) fn system_columns(&self) -> Result<&SystemColumns> {
        if let Some(columns) = self.system.get() {
            return Ok(columns);
        }
        let columns = SystemColumns::open(self.searcher.segment_readers())?;
        Ok(self.system.get_or_init(|| columns))
    }

    pub fn run<C: tantivy::collector::Collector>(
        &self,
        query: &dyn Query,
        collector: &C,
    ) -> Result<C::Fruit> {
        let search = || self.searcher.search_with_statistics_provider(query, collector, self).map_err(err);
        // One segment is searched right here.
        if self.searcher.segment_readers().len() > 1 { turn::on_pool(search) } else { search() }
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
    /// The query with everything hits have to match besides, where that is
    /// more: aggregations do without it.
    pub hits_query: Option<Box<dyn Query>>,
    pub limits: Limits,
    /// How many top hits to return; zero skips hit collection.
    pub top_k: usize,
    pub ranking: Ranking,
    /// Return one hit for each value of this.
    pub collapse: Option<Key>,
    pub aggs: Option<Arc<aggs::Bound>>,
    /// Whether no other split takes part.
    pub only_split: bool,
    pub count: CountPlan,
    /// Stop counting once this many matches are known, where counting is
    /// work of its own. `None` counts everything.
    pub count_limit: Option<u64>,
    /// Matches counted so far towards the limit by every split of the
    /// request, so together they count about `count_limit`, not that many
    /// each.
    pub counted: std::sync::atomic::AtomicU64,
}

/// Which matches do not count.
#[derive(Debug, Clone, Default)]
pub(crate) struct Limits {
    /// Those outside these places in the index.
    pub places: Option<Range<u64>>,
    /// Those in other shares.
    pub share: Option<Share>,
    pub min_score: Option<f32>,
    /// All but the first so many of the index.
    pub first: Option<u64>,
}

/// What is known about a split from the manifest.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Known {
    /// How many documents the index has before those of this split.
    pub base: u64,
    /// It holds at most one value per document in the field of a
    /// [`CountPlan::TermSum`].
    pub single_valued: bool,
    /// How many of its matches count, if not all.
    pub first: Option<u64>,
}

#[derive(Default)]
pub(crate) struct LeafResponse {
    pub total: u64,
    /// Counting stopped at the limit: there are at least `total` matches.
    pub total_capped: bool,
    pub hits: Vec<Candidate>,
    /// The best score of any match, where that takes no extra work.
    pub max_score: Option<f32>,
    pub aggs: Option<Vec<aggs::Partial>>,
    /// How long the aggregations took.
    pub aggregating: Duration,
    /// How many matches counted where there is a limit, and whether there
    /// were more.
    pub taken: u64,
    pub cut_short: bool,
}

/// The queries to run where some matches do not count.
struct Limited {
    query: Box<dyn Query>,
    hits_query: Option<Box<dyn Query>>,
    taken: u64,
    cut_short: bool,
}

impl Limits {
    pub fn is_none(&self) -> bool {
        self.places.is_none() && self.share.is_none() && self.min_score.is_none() && self.first.is_none()
    }

    fn apply(&self, split: &Arc<SplitStats>, request: &LeafRequest, known: Known) -> Result<Limited> {
        let segments = split.searcher().segment_readers();
        let wrap = |wrapper: &dyn Fn(Box<dyn Query>) -> Box<dyn Query>, limited: &mut Limited| {
            limited.query = wrapper(limited.query.box_clone());
            limited.hits_query = limited.hits_query.take().map(wrapper);
        };
        let mut limited = Limited {
            query: request.query.box_clone(),
            hits_query: request.hits_query.as_ref().map(|query| query.box_clone()),
            taken: 0,
            cut_short: false,
        };
        if let Some(places) = &self.places {
            let mut start = known.base;
            let mut ranges = Ranges::new();
            for segment in segments {
                let within =
                    |place: u64| place.saturating_sub(start).min(u64::from(segment.max_doc())) as DocId;
                ranges.insert(segment.segment_id(), within(places.start)..within(places.end));
                start += u64::from(segment.max_doc());
            }
            wrap(&|query| Box::new(Restricted::to_docs(query, ranges.clone())), &mut limited);
        }
        if let Some(share) = &self.share {
            wrap(&|query| Box::new(Restricted::to_share(query, share.clone())), &mut limited);
        }
        if let Some(least) = self.min_score {
            wrap(&|query| Box::new(Restricted::to_scores(query, least, split.clone())), &mut limited);
        }
        if let Some(first) = known.first {
            let query = limited.hits_query.as_ref().unwrap_or(&limited.query);
            let ranges;
            (ranges, limited.taken, limited.cut_short) = first_matches(split, &**query, first)?;
            wrap(&|query| Box::new(Restricted::to_docs(query, ranges.clone())), &mut limited);
        }
        Ok(limited)
    }
}

/// Where in each segment the first `n` matches of a split end, how many
/// there are up to there, and whether there are more.
fn first_matches(split: &SplitStats, query: &dyn Query, n: u64) -> Result<(Ranges, u64, bool)> {
    let weight = weight(split.searcher(), query)?;
    let mut ranges = Ranges::new();
    let mut left = n;
    for segment in split.searcher().segment_readers() {
        let mut scorer = weight.scorer(segment, 1.0).map_err(err)?;
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            if segment.alive_bitset().is_none_or(|alive| alive.is_alive(doc)) {
                if left == 0 {
                    ranges.insert(segment.segment_id(), 0..doc);
                    return Ok((ranges, n, true));
                }
                left -= 1;
            }
            doc = scorer.advance();
        }
        ranges.insert(segment.segment_id(), 0..segment.max_doc());
    }
    Ok((ranges, n - left, false))
}

pub(crate) fn err(e: tantivy::TantivyError) -> Error {
    match e {
        tantivy::TantivyError::InvalidArgument(msg) | tantivy::TantivyError::SchemaError(msg) => {
            Error::InvalidRequest(msg)
        }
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

pub(crate) fn search(
    split: &Arc<SplitStats>,
    request: &LeafRequest,
    pool: &rayon::ThreadPool,
    known: Known,
) -> Result<LeafResponse> {
    let limited = match request.limits.is_none() {
        true => None,
        false => Some(request.limits.apply(split, request, known)?),
    };
    let (query, hits_query) = match &limited {
        Some(limited) => (&*limited.query, limited.hits_query.as_deref()),
        None => (&*request.query, request.hits_query.as_deref()),
    };
    let work = Work { split, request, query: hits_query.unwrap_or(query), pool, known };
    let single_pass = match request.count {
        CountPlan::Query { separate: Separate::Never } => true,
        CountPlan::Query { separate: Separate::WhenCapped } => request.count_limit.is_none(),
        _ => false,
    };

    // Aggregations visit every matching document anyway, so the count rides
    // along with them.
    let (taken, cut_short) =
        limited.as_ref().map_or((0, false), |limited| (limited.taken, limited.cut_short));
    let mut found = LeafResponse { taken, cut_short, ..LeafResponse::default() };
    let mut counted = None;
    if let Some(aggs) = &request.aggs {
        let started = Instant::now();
        let place = aggs::Place { split, base: known.base, only_split: request.only_split };
        let aggs::Collected { count, parts } = aggs.run(&place, query, pool)?;
        found.aggs = Some(parts);
        found.aggregating = started.elapsed();
        counted = hits_query.is_none().then_some(count);
    }
    if request.top_k > 0 {
        let top = work.top_hits(single_pass && counted.is_none())?;
        found.hits = top.hits;
        found.max_score = top.max_score;
        counted = counted.or(top.matched);
    }
    match counted {
        Some(total) => found.total = total,
        None => (found.total, found.total_capped) = work.count()?,
    }
    Ok(found)
}

/// What to find in a split.
struct Work<'a> {
    split: &'a SplitStats,
    request: &'a LeafRequest,
    query: &'a dyn Query,
    pool: &'a rayon::ThreadPool,
    known: Known,
}

impl Work<'_> {
    /// The top hits, and how many documents matched if `also_count` is set
    /// or it came to light anyway.
    fn top_hits(&self, also_count: bool) -> Result<Top> {
        let request = self.request;
        let ranking = &request.ranking;
        if !ranking.keys.is_empty() || request.collapse.is_some() {
            let wanted = Wanted {
                ranking,
                collapse: request.collapse.as_ref(),
                k: request.top_k,
                base: self.known.base,
            };
            return top(self.split, self.query, &wanted, self.pool, also_count);
        }
        // Room is made for all of them at once.
        let k = request.top_k.min(self.split.searcher().num_docs() as usize).max(1);
        let best = TopDocs::with_limit(k).order_by_score();
        let (hits, matched) = match also_count {
            true => {
                let (hits, count) = self.split.run(self.query, &(best, Count))?;
                (hits, Some(count as u64))
            }
            // Collected alone, so tantivy can prune with block-max scores.
            false => (self.split.run(self.query, &best)?, None),
        };
        let hit = |(score, doc)| Candidate {
            keys: Vec::new(),
            score: Some(score),
            doc,
            group: None,
            rescored: Vec::new(),
        };
        Ok(Top { hits: hits.into_iter().map(hit).collect(), matched, max_score: None })
    }

    /// The number of matches, and whether counting stopped at the limit.
    fn count(&self) -> Result<(u64, bool)> {
        let Self { split, request, .. } = self;
        let searcher = split.searcher();
        match &request.count {
            CountPlan::Skip => return Ok((0, false)),
            CountPlan::Term(term) if !split.has_deletes => {
                return Ok((split.doc_freq(term).map_err(err)?, false));
            }
            _ => {}
        }
        let weight = weight(searcher, self.query)?;
        // Only a count that is work of its own is worth cutting short.
        if let (Some(limit), CountPlan::Query { .. }) = (request.count_limit, &request.count)
            && !split.has_deletes
        {
            return count_up_to(&*weight, searcher.segment_readers(), limit, &request.counted);
        }
        let per_segment = |segment: &SegmentReader| -> Result<u64> {
            if let CountPlan::TermSum { terms, .. } = &request.count
                && self.known.single_valued
                && let Some(sum) = term_sum(segment, terms)?
            {
                return Ok(sum);
            }
            Ok(u64::from(weight.count(segment).map_err(err)?))
        };
        Ok((for_all(self.pool, searcher.segment_readers(), per_segment)?.into_iter().sum(), false))
    }
}

/// Runs `work` for every item, on the pool when there is more than one.
/// A hop onto the pool costs tens of microseconds, which is most of the
/// time a selective query takes on a single-segment split.
pub(crate) fn for_all<T: Sync, R: Send>(
    pool: &rayon::ThreadPool,
    items: &[T],
    work: impl Fn(&T) -> Result<R> + Sync + Send,
) -> Result<Vec<R>> {
    match items {
        [only] => Ok(vec![work(only)?]),
        _ => turn::on_pool(|| pool.install(|| items.par_iter().map(work).collect())),
    }
}

fn weight(searcher: &Searcher, query: &dyn Query) -> Result<Box<dyn Weight>> {
    query.weight(EnableScoring::disabled_from_searcher(searcher)).map_err(err)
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
