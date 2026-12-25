//! The best hits by score.
//!
//! For every full block of postings tantivy keeps the frequency and the
//! length that score best in it, and a block whose best cannot get past the
//! k-th hit found so far is skipped. Which pair is best was judged by the
//! average length in the segment, though, over all its documents. Scores go
//! by the average over the documents that have the field, in all splits. By
//! that one another pair may be better than the one that was kept, and hits
//! would be lost if blocks were skipped by the k-th score itself.
//!
//! How far apart the two can be is known: where lengths weigh `r` times as
//! much, no score changes by more than that against another. So blocks are
//! skipped by a score that is lower by the ratio of the averages. For most
//! fields that is a few percent.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use ruskdb_common::Result;
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query, Weight};
use tantivy::schema::Field;
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentReader, Term};

use crate::leaf::{SplitStats, err, for_all};
use crate::phrase::PrunedPhraseQuery;
use crate::query::constant::ConstantQuery;
use crate::query::in_time::InTime;
use crate::query::similarity::{FieldQuery, FieldStats};
use crate::query::{distance, is_positional};
use crate::term::CachedTermQuery;

/// What rounding may add to a sum of scores that are added in another order.
const ROUNDING: Score = 1.0 - 1e-5;

/// A score that as many hits have reached as are wanted, in whatever segment
/// or split they are. No hit below it is among the best.
#[derive(Default)]
pub(crate) struct Floor(AtomicU32);

impl Floor {
    /// What a hit has to exceed. One with the same score as the last of the
    /// best may still come before it.
    fn threshold(&self) -> Score {
        match self.0.load(Relaxed) {
            0 => Score::MIN,
            bits => Score::from_bits(bits).next_down(),
        }
    }

    /// Among positive numbers the greater one has the greater bits.
    fn raise(&self, score: Score) {
        if score > 0.0 {
            self.0.fetch_max(score.to_bits(), Relaxed);
        }
    }
}

/// The best `k` hits of a split, in no order. Those that `floor` rules out
/// may be missing; it is kept up to date if `k` are all that are wanted.
pub(crate) fn best(
    split: &SplitStats,
    query: &dyn Query,
    k: usize,
    pool: &rayon::ThreadPool,
    floor: Option<&Floor>,
) -> Result<Vec<(Score, DocAddress)>> {
    let searcher = split.searcher();
    let is_exact = compares_documents(query, searcher);
    let noting = Noting { split, fields: RefCell::default() };
    let scoring = EnableScoring::enabled_from_statistics_provider(&noting, searcher);
    let weight = query.weight(scoring).map_err(err)?;
    let average = |field: Field| Ok((field, FieldStats::new(searcher, split, field)?.average()));
    let fields = noting.fields.into_inner().into_iter();
    let averages = fields.map(average).collect::<tantivy::Result<Vec<_>>>().map_err(err)?;
    let segments: Vec<(u32, &SegmentReader)> = (0..).zip(searcher.segment_readers()).collect();
    let found = for_all(pool, &segments, |(number, segment)| {
        let slack = if is_exact { 1.0 } else { slack(segment, &averages)? };
        let known = distance::reached(query, segment, k).map_err(err)?;
        let hits = best_of(&*weight, segment, k, slack, known, floor);
        let hits = hits.map_err(err)?.into_iter();
        Ok(hits.map(|hit| (hit.score, DocAddress::new(*number, hit.doc))).collect::<Vec<_>>())
    })?;
    Ok(found.into_iter().flatten().collect())
}

/// Whether the best matches of a query are found by what single documents can
/// score at most, and not by what is known of blocks of them.
fn compares_documents(query: &dyn Query, searcher: &Searcher) -> bool {
    if let Some(query) = query.downcast_ref::<FieldQuery>() {
        return compares_documents(query.inner(), searcher);
    }
    if let Some(query) = query.downcast_ref::<InTime>() {
        return compares_documents(query.inner(), searcher);
    }
    if let Some(query) = query.downcast_ref::<CachedTermQuery>() {
        return !query.skips(searcher);
    }
    query.is::<PrunedPhraseQuery>() || query.is::<ConstantQuery>() || is_positional(query)
}

/// Remembers the fields whose lengths have a part in the scores.
struct Noting<'a> {
    split: &'a SplitStats,
    fields: RefCell<Vec<Field>>,
}

impl Bm25StatisticsProvider for Noting<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let mut fields = self.fields.borrow_mut();
        if !fields.contains(&field) {
            fields.push(field);
        }
        self.split.total_num_tokens(field)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.split.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.split.doc_freq(term)
    }
}

/// What to multiply the k-th score with, so that no block of the segment is
/// skipped that may hold a better one.
fn slack(segment: &SegmentReader, averages: &[(Field, Score)]) -> Result<Score> {
    if averages.is_empty() {
        return Ok(1.0);
    }
    let mut slack: Score = 1.0;
    for (field, average) in averages {
        let tokens = segment.inverted_index(*field).map_err(err)?.total_num_tokens();
        let judged_by = tokens as Score / segment.max_doc().max(1) as Score;
        // Without any words there are no blocks either.
        if judged_by > 0.0 && *average > 0.0 {
            slack = slack.min(judged_by / average).min(average / judged_by);
        }
    }
    Ok(slack * ROUNDING)
}

pub(crate) fn best_of(
    weight: &dyn Weight,
    segment: &SegmentReader,
    k: usize,
    slack: Score,
    known: Option<Score>,
    floor: Option<&Floor>,
) -> tantivy::Result<Vec<Kept>> {
    let alive = segment.alive_bitset();
    let mut heap: BinaryHeap<Kept> = BinaryHeap::with_capacity(k.min(segment.max_doc() as usize) + 1);
    let mut least = floor.map_or(Score::MIN, Floor::threshold);
    // As many documents of the segment are at least as good.
    if let Some(known) = known.filter(|known| *known > 0.0) {
        least = least.max(known.next_down());
        if let Some(floor) = floor {
            floor.raise(known);
        }
    }
    let skip_by = |least: Score| if least > 0.0 { least * slack } else { least };
    weight.for_each_pruning(skip_by(least), segment, &mut |doc, score| {
        if score <= least || alive.is_some_and(|alive| alive.is_deleted(doc)) {
            return skip_by(least);
        }
        let hit = Kept { score, doc };
        if heap.len() < k {
            heap.push(hit);
        } else if let Some(mut last) = heap.peek_mut()
            && hit < *last
        {
            // Finds its place once `last` is let go.
            *last = hit;
        }
        if heap.len() == k {
            // Documents come in order, so one with the same score is behind.
            let last = heap.peek().map_or(Score::MIN, |last| last.score);
            least = least.max(last);
            if let Some(floor) = floor {
                floor.raise(last);
                least = least.max(floor.threshold());
            }
        }
        skip_by(least)
    })?;
    Ok(heap.into_vec())
}

/// A hit in a heap that has the worst on top: the one with the lowest score,
/// and of those the last document.
#[derive(Clone, Copy)]
pub(crate) struct Kept {
    pub score: Score,
    pub doc: DocId,
}

impl Ord for Kept {
    fn cmp(&self, other: &Self) -> Ordering {
        other.score.total_cmp(&self.score).then(self.doc.cmp(&other.doc))
    }
}

impl PartialOrd for Kept {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Kept {}
