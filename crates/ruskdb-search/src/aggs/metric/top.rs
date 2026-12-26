//! `top_hits` and `top_metrics`: the best documents of each bucket.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use ruskdb_common::{Error, Problem, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::DocAddress;

use crate::aggs::answer::{Answer, Body, Finishing, Hits, object};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Format, Held, Key, Real};
use crate::query::mishap::Mishap;
use crate::ranking::{self, By, Ranking, SortValue};
use crate::request::parse::{int, unknown_key};
use crate::request::{SearchRequest, SortKey};
use crate::response::{Hit, single};
use crate::top::{AnyRank, Candidate, Lane, Rank};

/// The most documents of a bucket, as `index.max_inner_result_window` has it.
const MAX_HITS: usize = 100;
const MAX_METRICS_SIZE: usize = 10;
const MAX_METRICS: usize = 32;

pub(crate) struct TopHits {
    /// What to show of which documents: a search but for the query.
    section: SearchRequest,
    order: Ranking,
}

pub(crate) struct TopMetrics {
    sort: SortKey,
    order: Ranking,
    metrics: Vec<Source>,
    size: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Top {
    pub total: u64,
    pub max_score: Option<f32>,
    /// The best first.
    pub found: Vec<Found>,
}

/// A document that was found, and where.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Found {
    /// What it is ordered by, if not just its score.
    pub sort: Vec<SortValue>,
    pub score: Option<f32>,
    pub metrics: Vec<Key>,
    pub address: Address,
}

/// Where a document is. Index and split are filled in when parts are
/// gathered, as a part can be used again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Address {
    pub index: u32,
    pub split: u32,
    pub segment: u32,
    pub doc: u32,
}

impl Found {
    /// The index, the split, and what a search calls such a document.
    pub fn candidate(&self) -> (usize, (usize, Candidate)) {
        let Address { index, split, segment, doc } = self.address;
        let candidate = Candidate {
            keys: self.sort.clone(),
            score: self.score,
            doc: DocAddress::new(segment, doc),
            group: None,
            rescored: Vec::new(),
        };
        (index as usize, (split as usize, candidate))
    }
}

/// How to order what several segments have found.
fn order_of(keys: &[SortKey]) -> Ranking {
    Ranking { keys: keys.iter().map(ranking::Key::order_of).collect(), ..Ranking::default() }
}

impl TopHits {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let mut section = SearchRequest { size: 3, ..SearchRequest::default() };
        for (key, value) in options.all() {
            match key.as_str() {
                "from" | "size" => {
                    let count = int(key, value)?;
                    let count = usize::try_from(count).map_err(|_| {
                        refused(format!(
                            "[{key}] must be greater than or equal to 0. Found [{count}] in [{name}]"
                        ))
                    })?;
                    *(if key == "from" { &mut section.from } else { &mut section.size }) = count;
                }
                "_source"
                | "docvalue_fields"
                | "explain"
                | "fields"
                | "highlight"
                | "script_fields"
                | "seq_no_primary_term"
                | "sort"
                | "stored_fields"
                | "track_scores"
                | "version" => {
                    section.read(key, value)?;
                }
                _ => return Err(unknown_key(key, value)),
            }
        }
        let order = order_of(&section.sort);
        Ok(Self { section, order })
    }
}

fn merge(order: &Ranking, keep: usize, parts: Vec<Partial>) -> Partial {
    let mut all = Top::default();
    for part in parts!(parts, Top) {
        all.total += part.total;
        all.max_score = match (all.max_score, part.max_score) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        all.found.extend(part.found);
    }
    all.found.sort_by(|a, b| {
        let of = |found: &Found| found.score.unwrap_or(0.0);
        order.compare((&a.sort, of(a)), (&b.sort, of(b))).then_with(|| a.address.cmp(&b.address))
    });
    all.found.truncate(keep);
    Partial::Top(Box::new(all))
}

impl Aggregation for TopHits {
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let keep = self.section.from + self.section.size;
        if keep > MAX_HITS {
            return Err(refused(format!(
                "Top hits result window is too large, the top hits aggregator [{}]'s from + size must be less than \
                 or equal to: [{MAX_HITS}] but was [{keep}]. This limit can be set by changing the \
                 [index.max_inner_result_window] index level setting.",
                agg.name
            )));
        }
        let SearchRequest { sort, track_scores, .. } = &self.section;
        let Binding { ctx, occasion, number, .. } = *binding;
        let mut ranking = Ranking::resolve(sort, None, *track_scores, &ctx.builder, occasion, number)?;
        // Sort values are shown as they are in here.
        ranking.keys.iter_mut().for_each(|key| key.format = None);
        let shows_scores = sort.is_empty() || *track_scores;
        let format = Format::Plain;
        Ok(Box::new(BoundTop { ranking: ranking.into(), format, metrics: Vec::new(), keep, shows_scores }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        Ok(merge(&self.order, self.section.from + self.section.size, parts))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let top = if let Partial::Top(top) = part { *top } else { Top::default() };
        let with_hit = |found: Found| {
            let hit = finishing.loaded(agg, &found);
            (found, hit)
        };
        let list = top.found.into_iter().skip(self.section.from).take(self.section.size);
        let hits = Hits {
            number: agg.number,
            total: top.total,
            max_score: top.max_score,
            list: list.map(with_hit).collect(),
        };
        Ok(Answer { kind: "top_hits", json: Map::new(), body: Body::Hits(Box::new(hits)), kept: None })
    }

    fn section(&self) -> Option<&SearchRequest> {
        Some(&self.section)
    }

    fn is_tied_to_place(&self) -> bool {
        self.section.sort.iter().any(is_by_place)
    }
}

fn is_by_place(key: &SortKey) -> bool {
    matches!(key.field.as_str(), "_doc" | "_shard_doc")
}

impl TopMetrics {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let source = |value: &Value| -> Result<Source> {
            let inner = Options::of("metrics", value)?;
            let source = Source::parse_field(&inner)?.given()?;
            inner.done()?;
            Ok(source)
        };
        let metrics = match options.get("metrics") {
            None => return Err(options.lacks("metrics")),
            Some(Value::Array(list)) => list.iter().map(source).collect::<Result<Vec<_>>>()?,
            Some(only) => vec![source(only)?],
        };
        let Some(sort) = options.get("sort") else { return Err(options.lacks("sort")) };
        let mut section = SearchRequest::default();
        section.read("sort", sort).map_err(|why| options.failed("sort", why))?;
        let sort = match (section.sort.pop(), sort) {
            (Some(key), _) if section.sort.is_empty() => key,
            // The way every search is sorted.
            (None, sort) if !sort.as_array().is_some_and(Vec::is_empty) => SortKey::by("_score", true),
            _ => return Err(options.unfit(refused("[sort] must contain exactly one sort"))),
        };
        if is_by_place(&sort) {
            return Err(refused(format!("sorting by {} is not supported", sort.field)));
        }
        if metrics.is_empty() || metrics.len() > MAX_METRICS {
            return Err(refused(format!("[top_metrics] takes from one to [{MAX_METRICS}] metrics")));
        }
        let size = options.whole("size")?.unwrap_or(1);
        let size = usize::try_from(size)
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| refused(format!("[size] must be more than [0] but was [{size}]")))?;
        let order = order_of(std::slice::from_ref(&sort));
        Ok(Self { sort, order, metrics, size })
    }
}

impl Aggregation for TopMetrics {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        if self.size > MAX_METRICS_SIZE {
            return Err(refused(format!(
                "[top_metrics.size] must not be more than [{MAX_METRICS_SIZE}] but was [{}]. This limit can be set \
                 by changing the [index.top_metrics_max_size] index level setting.",
                self.size
            )));
        }
        let mapper = binding.ctx.builder.mapper();
        let name = &self.sort.field;
        let failed = |why: Error| {
            let cause = match why {
                Error::Problem(problem) => *problem,
                other => Problem::bad("illegal_argument_exception", other.to_string()),
            };
            let kind = mapper.holder(name).map_or("keyword", |(field, _)| field.kind.name());
            Error::from(
                Problem::bad(
                    "illegal_argument_exception",
                    format!(
                        "error building sort for field [{name}] of type [{kind}] in index [{}]: {}",
                        binding.index, cause.reason
                    ),
                )
                .because(cause),
            )
        };
        let keys = std::slice::from_ref(&self.sort);
        let ranking =
            Ranking::resolve(keys, None, false, &binding.ctx.builder, binding.occasion, binding.number)?;
        if ranking.keys.iter().any(|key| !key.held.is_number()) {
            return Err(failed(refused("only supported on numeric fields")));
        }
        let format = match &ranking.keys[0].by {
            By::Column(_) | By::Computed(..) => {
                Source::of_field(name).bind(binding, Accepts::Anything, "top_metrics")?.format
            }
            _ => Format::Plain,
        };
        let metrics =
            self.metrics.iter().map(|source| source.bind(binding, Accepts::Anything, "top_metrics"));
        let metrics = metrics.collect::<Result<Vec<Values>>>()?;
        let is_made = |values: &&Values| values.maker.is_some() && values.codes_words();
        if let Some(Values { column: Some(name), kind: Some(kind), .. }) = metrics.iter().find(is_made) {
            return Err(refused(format!(
                "top_metrics can only collect bytes that have segment ordinals but Field [{name}] of type [{}] \
                 does not",
                kind.name()
            )));
        }
        Ok(Box::new(BoundTop {
            ranking: ranking.into(),
            format,
            metrics,
            keep: self.size,
            shows_scores: false,
        }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        Ok(merge(&self.order, self.size, parts))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let top = if let Partial::Top(top) = part { *top } else { Top::default() };
        let names = || self.metrics.iter().map(|source| source.field.clone().unwrap_or_default());
        let first = |name: String, at: usize| {
            let number = top.found.first().and_then(|found| found.metrics[at].number());
            (name, number.unwrap_or(f64::NAN))
        };
        let numbers = names().enumerate().map(|(at, name)| first(name, at)).collect();
        let shape = finishing.shape(agg);
        let shown = |found: &Found| {
            let metrics = names().zip(&found.metrics).map(|(name, key)| (name, key.to_json()));
            let sort: Value = found.sort.iter().map(|value| sorted_by(value, shape)).collect();
            Value::Object(object([("sort", sort), ("metrics", Value::Object(metrics.collect()))]))
        };
        let json = object([("top", top.found.iter().map(shown).collect())]);
        Ok(Answer::metric("top_metrics", json, numbers))
    }

    fn numbers(&self) -> Numbers {
        Numbers::Named(self.metrics.iter().filter_map(|source| source.field.clone()).collect())
    }
}

/// A sort value the way it is shown beside metrics, where it is written in
/// the format of the field.
fn sorted_by(value: &SortValue, shape: &Shape) -> Value {
    let nanos = shape.ranking.as_ref().is_some_and(|ranking| ranking.keys[0].held == ranking::Held::Nanos);
    let is_date = matches!(shape.format, Format::Date(_));
    let key = match value {
        // No date, but where documents without one are.
        SortValue::Long(i64::MIN | i64::MAX) if is_date => return Value::Null,
        SortValue::Long(n) if nanos => Key::Long(n.div_euclid(1_000_000)),
        SortValue::Long(n) => Key::Long(*n),
        SortValue::Unsigned(n) => Key::Unsigned(*n),
        SortValue::Double(n) => Key::Double(Real::new(*n)),
        SortValue::Score(n) => Key::Double(Real::new(f64::from(*n))),
        _ => Key::Missing,
    };
    as_shown(key, &shape.format).to_json()
}

/// What becomes of a value in an answer that has only one place for it.
fn as_shown(key: Key, format: &Format) -> Key {
    match (format, format.key(&key)) {
        (Format::Plain, _) => key,
        (Format::Unsigned, _) => Key::Text(key.to_json().to_string().into()),
        (_, Some(text)) => Key::Text(text.into()),
        (_, None) => key,
    }
}

/// A document in an answer, once it is loaded.
pub(crate) fn hit_json(hit: &Hit) -> Result<Value> {
    let mut json = serde_json::to_value(hit).map_err(Error::internal)?;
    if let (Some(score), Some(json)) = (hit.score, json.as_object_mut()) {
        json.insert("_score".into(), single(score));
    }
    Ok(json)
}

struct BoundTop {
    ranking: std::sync::Arc<Ranking>,
    /// Of what is sorted by.
    format: Format,
    metrics: Vec<Values>,
    keep: usize,
    shows_scores: bool,
}

impl Bound for BoundTop {
    fn shape(&self) -> Shape {
        Shape { format: self.format.clone(), ranking: Some(self.ranking.clone()), ..Shape::default() }
    }

    fn needs_scores(&self) -> bool {
        self.ranking.scores() || self.ranking.asks_score()
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let open = |key: &ranking::Key| Lane::open(segment.split, segment.reader, key, segment.base);
        let lanes = match self.ranking.keys.as_slice() {
            [] => vec![open(&ranking::Key::score())?],
            keys => keys.iter().map(open).collect::<Result<_>>()?,
        };
        let metrics = self.metrics.iter().map(|values| {
            Ok(Metric { column: values.open(segment)?, held: values.held, format: values.format.clone() })
        });
        let metrics = metrics.collect::<Result<_>>()?;
        Ok(match self.ranking.keys.iter().any(ranking::Key::is_worded) {
            true => Box::new(self.collecting::<AnyRank>(lanes, metrics, segment)),
            false => Box::new(self.collecting::<i128>(lanes, metrics, segment)),
        })
    }
}

impl BoundTop {
    fn collecting<R: Rank>(
        &self,
        lanes: Vec<Lane>,
        metrics: Vec<Metric>,
        segment: &Segment<'_>,
    ) -> TopCollector<R> {
        TopCollector {
            rest: Vec::with_capacity(lanes.len()),
            lanes,
            shows_sort: !self.ranking.keys.is_empty(),
            shows_scores: self.shows_scores,
            metrics,
            keep: self.keep,
            segment: segment.ordinal,
            all: Vec::new(),
            lease: Lease::new(segment.budget),
            words: 0,
            word_lease: Lease::new(segment.budget),
            mishap: segment.mishap.clone(),
        }
    }
}

/// A document with its ranks, of which the greatest are the best.
#[derive(Debug, PartialEq, Eq)]
struct Entry<R> {
    first: R,
    rest: Vec<R>,
    doc: u32,
    /// Bits of the score.
    score: u32,
}

impl<R: Rank> Entry<R> {
    fn weight(&self) -> usize {
        self.first.weight() + self.rest.iter().map(R::weight).sum::<usize>()
    }
}

impl<R: Rank> Ord for Entry<R> {
    /// The best is the least.
    fn cmp(&self, other: &Self) -> Ordering {
        let ranks = other.first.cmp(&self.first).then_with(|| other.rest.cmp(&self.rest));
        ranks.then_with(|| self.doc.cmp(&other.doc))
    }
}

impl<R: Rank> PartialOrd for Entry<R> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Kept<R> {
    total: u64,
    max_score: f32,
    /// The worst on top.
    best: BinaryHeap<Entry<R>>,
}

struct Metric {
    column: Column,
    held: Held,
    format: Format,
}

impl Metric {
    /// The value for each of these documents: the first word, or the mean of
    /// numbers.
    fn read(&self, docs: &[u32]) -> Result<Vec<Key>> {
        let (mut fetched, mut raws, mut counts) = (Fetched::default(), Vec::new(), Vec::new());
        for doc in docs {
            self.column.fetch_sorted(&[*doc], &mut fetched);
            let own = match self.held {
                Held::Word | Held::Address => &fetched.raws[..fetched.raws.len().min(1)],
                _ => &fetched.raws[..],
            };
            counts.push(own.len());
            raws.extend_from_slice(own);
        }
        let mut sorted = raws.clone();
        sorted.sort_unstable();
        sorted.dedup();
        let keys = self.column.keys(&sorted)?;
        let mut raws = raws.iter();
        let keys = counts.into_iter().map(|count| {
            let mut own = raws.by_ref().take(count);
            let mut next = || own.next().and_then(|raw| Some(keys[sorted.binary_search(raw).ok()?].clone()));
            let key = match next() {
                Some(first) if count > 1 => mean(first, next, count),
                Some(only) => only,
                None => Key::Missing,
            };
            as_shown(key, &self.format)
        });
        Ok(keys.collect())
    }
}

/// The mean of several numbers, whole if they are.
fn mean(first: Key, others: impl FnMut() -> Option<Key>, count: usize) -> Key {
    let others = std::iter::from_fn(others);
    match first {
        Key::Long(n) => {
            let sum = others.fold(i128::from(n), |sum, key| match key {
                Key::Long(n) => sum + i128::from(n),
                _ => sum,
            });
            Key::Long((sum as f64 / count as f64 + 0.5).floor() as i64)
        }
        first => {
            let sum: f64 = std::iter::once(first).chain(others).filter_map(|key| key.number()).sum();
            Key::Double(Real::new(sum / count as f64))
        }
    }
}

struct TopCollector<R> {
    lanes: Vec<Lane>,
    /// The ranks of a document but for the first.
    rest: Vec<R>,
    metrics: Vec<Metric>,
    keep: usize,
    shows_sort: bool,
    shows_scores: bool,
    segment: u32,
    all: Vec<Kept<R>>,
    lease: Lease,
    /// The bytes of the words that are kept, which come and go.
    words: usize,
    word_lease: Lease,
    mishap: Mishap,
}

impl<R: Rank> Collector for TopCollector<R> {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.all.len() < block.buckets as usize {
            self.lease.more((block.buckets as usize - self.all.len()) * size_of::<Kept<R>>())?;
            let kept = || Kept { total: 0, max_score: 0.0, best: BinaryHeap::new() };
            self.all.resize_with(block.buckets as usize, kept);
        }
        let Some((first, others)) = self.lanes.split_first() else { return Ok(()) };
        let mut more = 0;
        for at in 0..block.docs.len() {
            let kept = &mut self.all[block.owners.of(at) as usize];
            let (doc, score) = (block.docs[at], block.scores.map_or(0.0, |scores| scores[at]));
            kept.total += 1;
            kept.max_score = kept.max_score.max(score);
            let rank = R::read(first, doc, score);
            let is_full = kept.best.len() >= self.keep;
            if is_full && kept.best.peek().is_none_or(|worst| rank < worst.first) {
                continue;
            }
            self.rest.clear();
            self.rest.extend(others.iter().map(|lane| R::read(lane, doc, score)));
            // A script may not have come to an end.
            if self.mishap.is_set() {
                continue;
            }
            let mut entry = Entry { first: rank, rest: Vec::new(), doc, score: score.to_bits() };
            if is_full {
                let Some(mut worst) = kept.best.peek_mut() else { continue };
                // Of two alike the first stays.
                if (&entry.first, &self.rest) <= (&worst.first, &worst.rest) {
                    continue;
                }
                self.words -= worst.weight();
                entry.rest = std::mem::take(&mut worst.rest);
                entry.rest.clone_from_slice(&self.rest);
                self.words += entry.weight();
                *worst = entry;
            } else {
                more += size_of::<Entry<R>>() + size_of_val(&self.rest[..]);
                entry.rest = self.rest.clone();
                self.words += entry.weight();
                kept.best.push(entry);
            }
        }
        self.lease.more(more)?;
        self.word_lease.hold(self.words)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut out: Vec<Top> = Vec::with_capacity(owners.len());
        let mut entries: Vec<Entry<R>> = Vec::new();
        for owner in owners {
            let Some(kept) = self.all.get_mut(*owner as usize) else {
                out.push(Top::default());
                continue;
            };
            let best = std::mem::take(&mut kept.best).into_sorted_vec();
            let found = best.iter().map(|entry| Found {
                score: self.shows_scores.then_some(f32::from_bits(entry.score)),
                address: Address { segment: self.segment, doc: entry.doc, ..Address::default() },
                ..Found::default()
            });
            out.push(Top {
                total: kept.total,
                max_score: self.shows_scores.then_some(kept.max_score),
                found: found.collect(),
            });
            entries.extend(best);
        }
        // All at once, column by column.
        self.lanes.iter().for_each(Lane::rest);
        for (at, lane) in self.lanes.iter().enumerate().filter(|_| self.shows_sort) {
            let rank =
                |entry: &Entry<R>| if at == 0 { entry.first.clone() } else { entry.rest[at - 1].clone() };
            let ranks: Vec<R> = entries.iter().map(rank).collect();
            let found = out.iter_mut().flat_map(|top| &mut top.found);
            found.zip(R::values(lane, &ranks)?).for_each(|(found, value)| found.sort.push(value));
        }
        let docs: Vec<u32> = entries.iter().map(|entry| entry.doc).collect();
        for metric in &self.metrics {
            let found = out.iter_mut().flat_map(|top| &mut top.found);
            found.zip(metric.read(&docs)?).for_each(|(found, key)| found.metrics.push(key));
        }
        let part = |top: Top| if top.total == 0 { Partial::Nothing } else { Partial::Top(Box::new(top)) };
        Ok(out.into_iter().map(part).collect())
    }
}

impl Partial {
    /// Calls `with` for every document in here.
    pub fn each_found(&mut self, with: &mut dyn FnMut(&mut Found)) {
        match self {
            Partial::Top(top) => {
                top.found.iter_mut().for_each(with);
            }
            Partial::Group(group) => group.subs.iter_mut().for_each(|part| part.each_found(with)),
            Partial::Groups(groups) => {
                groups.iter_mut().flat_map(|group| &mut group.subs).for_each(|part| part.each_found(with));
            }
            Partial::Keyed(keyed) => {
                let subs = keyed.buckets.iter_mut().flat_map(|(_, group)| &mut group.subs);
                subs.for_each(|part| part.each_found(with));
            }
            Partial::Clusters(clusters) => {
                let subs = clusters.iter_mut().flat_map(|cluster| &mut cluster.group.subs);
                subs.for_each(|part| part.each_found(with));
            }
            _ => {}
        }
    }
}
