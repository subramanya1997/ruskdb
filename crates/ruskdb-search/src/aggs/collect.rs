//! Runs aggregations over the documents of a split.

use std::sync::Arc;

use ruskdb_common::Result;
use ruskdb_split::read_error;
use tantivy::query::{AllQuery, EnableScoring, Query, Weight};
use tantivy::{DocId, SegmentReader, TERMINATED};

use super::block::{BLOCK, Block, Budget, Lease, Owners, Subs};
use super::doc_counts::DocCounts;
use super::made::Sight;
use super::meter::Meters;
use super::partial::Partial;
use super::source::Shape;
use super::tree::{BoundAgg, Segment, collectors};
use super::zeros::Told;
use crate::aggs::Request;
use crate::leaf::{SplitStats, for_all};
use crate::query::mishap::Mishap;

/// The aggregations of a request on one index.
pub(crate) struct Bound {
    pub request: Arc<Request>,
    pub aggs: Vec<BoundAgg>,
    /// What aggregations that go past the query see, if not all documents.
    pub everything: Option<Box<dyn Query>>,
    /// By number of the aggregation.
    pub shapes: Vec<Shape>,
    pub levels: Vec<Option<usize>>,
    /// Whether no other index takes part.
    pub only_index: bool,
    /// Whether values may have to be made, which takes knowing for which
    /// documents.
    pub makes_values: bool,
    /// Whether scripts make them that look at scores.
    pub scores_values: bool,
    /// What they spend their time on, if anybody wants to know.
    pub meters: Option<Arc<Meters>>,
    /// Whether documents may stand for several.
    pub has_doc_counts: bool,
    pub mishap: Mishap,
}

/// What a split has to say.
pub(crate) struct Collected {
    /// Documents the query matches.
    pub count: u64,
    pub parts: Vec<Partial>,
}

/// A split and its place among the others.
pub(crate) struct Place<'a> {
    pub split: &'a SplitStats,
    /// How many documents the index has before those of this split.
    pub base: u64,
    /// Whether no other split takes part in the request.
    pub only_split: bool,
}

impl Bound {
    pub fn run(
        &self,
        &Place { split, base, only_split }: &Place<'_>,
        query: &dyn Query,
        pool: &rayon::ThreadPool,
    ) -> Result<Collected> {
        let searcher = split.searcher();
        let mut segments: Vec<(u32, u64, &SegmentReader)> = Vec::new();
        let mut next = base;
        for (ordinal, reader) in (0..).zip(searcher.segment_readers()) {
            segments.push((ordinal, next, reader));
            next += u64::from(reader.max_doc());
        }
        let scored = self.needs_scores();
        let everything = !scored && query.downcast_ref::<AllQuery>().is_some();
        let weight = match (everything, scored) {
            (true, _) => None,
            (_, true) => {
                let scoring = EnableScoring::enabled_from_statistics_provider(split, searcher);
                Some(query.weight(scoring).map_err(crate::leaf::err)?)
            }
            (_, false) => Some(
                query.weight(EnableScoring::disabled_from_searcher(searcher)).map_err(crate::leaf::err)?,
            ),
        };
        self.aggs.iter().try_for_each(|agg| agg.prepare(split))?;
        let unscored = || EnableScoring::disabled_from_searcher(searcher);
        let beyond = match &self.everything {
            Some(query) if self.aggs.iter().any(|agg| agg.global) => {
                Some(query.weight(unscored()).map_err(crate::leaf::err)?)
            }
            _ => None,
        };
        let alone = only_split && self.only_index && segments.len() == 1 && !self.request.wants_sketches;
        let budget = Budget::new();
        let per_segment = for_all(pool, &segments, |(ordinal, base, reader)| {
            let (ordinal, base, budget) = (*ordinal, *base, &budget);
            let (sight, meters, told) = (&Sight::default(), self.meters.as_ref(), &Told::default());
            let doc_counts = if self.has_doc_counts { DocCounts::open(reader)? } else { None };
            let segment = Segment {
                reader,
                split,
                ordinal,
                base,
                alone,
                budget,
                sight,
                meters,
                doc_counts: doc_counts.as_ref(),
                told,
                documents: None,
                mishap: &self.mishap,
            };
            let (count, mut parts) = self.segment(&segment, weight.as_deref(), scored, beyond.as_deref())?;
            if self.request.needs_all_splits {
                parts.push(Partial::Zeros(told.take()));
            }
            Ok((count, parts))
        })?;
        let count = per_segment.iter().map(|(count, _)| count).sum();
        let sets = per_segment.into_iter().map(|(_, parts)| parts).collect();
        Ok(Collected { count, parts: self.request.merge(sets)? })
    }

    /// Aggregations that go past the query see what `beyond` finds.
    fn segment(
        &self,
        segment: &Segment<'_>,
        weight: Option<&dyn Weight>,
        scored: bool,
        beyond: Option<&dyn Weight>,
    ) -> Result<(u64, Vec<Partial>)> {
        let (count, own) = self.pass(segment, weight, scored, false)?;
        if !self.aggs.iter().any(|agg| agg.global) {
            return Ok((count, own));
        }
        let (_, global) = self.pass(segment, beyond, false, true)?;
        let (mut own, mut global) = (own.into_iter(), global.into_iter());
        let next = |agg: &BoundAgg| {
            let part = if agg.global { global.next() } else { own.next() };
            part.unwrap_or(Partial::Nothing)
        };
        Ok((count, self.aggs.iter().map(next).collect()))
    }

    /// Hands what `weight` finds, or everything, to the aggregations that
    /// look at everything, or to the others. Tells how much that was.
    fn pass(
        &self,
        segment: &Segment<'_>,
        weight: Option<&dyn Weight>,
        scored: bool,
        global: bool,
    ) -> Result<(u64, Vec<Partial>)> {
        let aggs = &self.aggs;
        let always = global || self.request.needs_all_splits;
        let (Some(weight), true) = (weight, self.makes_values) else {
            let mut pass =
                Pass { aggs, global, segment, subs: None, end: TERMINATED, count: 0, weights: Vec::new() };
            match weight {
                None => everything(segment.reader, &mut |docs| pass.hand_on(docs, None))?,
                Some(weight) => {
                    matches(weight, segment.reader, scored, &mut |docs, scores| pass.hand_on(docs, scores))?
                }
            }
            return Ok((pass.count, pass.finish(always)?));
        };
        let mut lease = Lease::new(segment.budget);
        let (mut all, mut all_scores) = (Vec::new(), Vec::new());
        matches(weight, segment.reader, scored, &mut |docs, scores| {
            all.extend_from_slice(docs);
            all_scores.extend_from_slice(scores.unwrap_or_default());
            lease.hold(size_of_val(&all[..]) + size_of_val(&all_scores[..]))
        })?;
        let sight = &Sight::of(&all, scored.then_some(&all_scores));
        let segment = &Segment { sight, ..*segment };
        let mut pass =
            Pass { aggs, global, segment, subs: None, end: TERMINATED, count: 0, weights: Vec::new() };
        for (at, docs) in (0..).step_by(BLOCK).zip(all.chunks(BLOCK)) {
            pass.hand_on(docs, scored.then(|| &all_scores[at..at + docs.len()]))?;
        }
        Ok((pass.count, pass.finish(always)?))
    }
}

/// Calls `with` for all documents of a segment, block by block.
fn everything(reader: &SegmentReader, with: &mut dyn FnMut(&[DocId]) -> Result<()>) -> Result<()> {
    let last = reader.max_doc();
    let mut docs = Vec::with_capacity(BLOCK);
    let mut from = 0;
    while from < last {
        let to = last.min(from + BLOCK as u32);
        docs.clear();
        match reader.alive_bitset() {
            None => docs.extend(from..to),
            Some(alive) => docs.extend((from..to).filter(|&doc| alive.is_alive(doc))),
        }
        with(&docs)?;
        from = to;
    }
    Ok(())
}

/// Takes a block of documents, with their scores if those are wanted.
type Taker<'a> = dyn FnMut(&[DocId], Option<&[f32]>) -> Result<()> + 'a;

/// The same for the documents that a query finds.
fn matches(weight: &dyn Weight, reader: &SegmentReader, scored: bool, with: &mut Taker<'_>) -> Result<()> {
    let alive = reader.alive_bitset();
    let mut docs: Vec<DocId> = Vec::with_capacity(BLOCK + 64);
    let mut scores: Vec<f32> = Vec::new();
    let mut result = Ok(());
    if scored {
        weight
            .for_each(reader, &mut |doc, score| {
                if result.is_err() || alive.is_some_and(|alive| !alive.is_alive(doc)) {
                    return;
                }
                docs.push(doc);
                scores.push(score);
                if docs.len() == BLOCK {
                    result = with(&docs, Some(&scores));
                    docs.clear();
                    scores.clear();
                }
            })
            .map_err(read_error)?;
        result?;
        return with(&docs, Some(&scores));
    }
    weight
        .for_each_no_score(reader, &mut |found| {
            if result.is_err() {
                return;
            }
            match alive {
                None => docs.extend_from_slice(found),
                Some(alive) => docs.extend(found.iter().copied().filter(|&doc| alive.is_alive(doc))),
            }
            if docs.len() >= BLOCK {
                result = with(&docs, None);
                docs.clear();
            }
        })
        .map_err(read_error)?;
    result?;
    with(&docs, None)
}

/// One walk over the documents of a segment.
struct Pass<'a> {
    aggs: &'a [BoundAgg],
    /// Whether this is for the aggregations that look at everything, or for
    /// the others.
    global: bool,
    segment: &'a Segment<'a>,
    /// Made when the first document is seen, as that opens columns.
    subs: Option<Subs>,
    /// The first document for which there was no time to make values.
    end: DocId,
    count: u64,
    /// Of the documents of a block.
    weights: Vec<u32>,
}

impl Pass<'_> {
    fn subs(&mut self) -> Result<&mut Subs> {
        if self.subs.is_none() {
            let aggs = self.aggs.iter().filter(|agg| agg.global == self.global);
            self.subs = Some(collectors(aggs, self.segment)?);
            self.end = self.segment.mishap.first_missed(self.segment.reader.segment_id());
        }
        Ok(self.subs.get_or_insert_with(|| Subs::new(Vec::new(), false)))
    }

    fn hand_on(&mut self, docs: &[DocId], scores: Option<&[f32]>) -> Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        self.subs()?;
        let docs = &docs[..docs.partition_point(|doc| *doc < self.end)];
        let scores = scores.map(|scores| &scores[..docs.len()]);
        if docs.is_empty() {
            return Ok(());
        }
        self.count += docs.len() as u64;
        let mut weights = std::mem::take(&mut self.weights);
        let counts = self.segment.doc_counts.map(|counts| counts.of(docs, &mut weights));
        let given = counts.map(|()| &weights[..]);
        self.subs()?.collect(&Block { docs, owners: Owners::All(0), buckets: 1, scores, weights: given })?;
        self.weights = weights;
        Ok(())
    }

    /// With `always`, collectors have their say even if no document came.
    fn finish(mut self, always: bool) -> Result<Vec<Partial>> {
        if self.subs.is_none() && !always {
            let own = self.aggs.iter().filter(|agg| agg.global == self.global);
            return Ok(own.map(|_| Partial::Nothing).collect());
        }
        Ok(self.subs()?.finish(&[0])?.pop().unwrap_or_default())
    }
}
