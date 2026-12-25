//! `top_hits` and `top_metrics`: the best documents of each bucket.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use ruskdb_common::{Problem, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::columnar::MonotonicallyMappableToU64;

use crate::aggs::answer::{Answer, Body, Finishing, Hits, object};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, not_yet, refused, token, unparsable};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Format, Held, Key};
use crate::highlight::HighlightSpec;
use crate::request::{Hit, SourceFilter};

/// The most documents of a bucket, as `index.max_inner_result_window` has it.
const MAX_HITS: usize = 100;
const MAX_METRICS_SIZE: usize = 10;
const MAX_SORTS: usize = 32;

/// What to order documents by.
#[derive(Debug, Clone, PartialEq)]
struct Sort {
    by: By,
    descending: bool,
    missing_first: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum By {
    Score,
    /// The order documents were added in.
    Doc,
    Field(String),
}

/// What to show of the documents found.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fetch {
    pub include_source: bool,
    pub source: Option<SourceFilter>,
    pub highlight: Option<HighlightSpec>,
}

pub(crate) struct TopHits {
    from: usize,
    size: usize,
    sorts: Vec<Sort>,
    track_scores: bool,
    fetch: Fetch,
}

pub(crate) struct TopMetrics {
    sorts: Vec<Sort>,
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
    /// What it is ordered by, or `Missing`.
    pub sort: Vec<Key>,
    pub score: Option<f32>,
    pub metrics: Vec<Key>,
    /// Filled in when parts are gathered, as a part can be used again.
    pub index: u32,
    pub split: u32,
    pub segment: u32,
    pub doc: u32,
}

fn parse_sorts(options: &Options<'_>) -> Result<Vec<Sort>> {
    let one = |value: &Value| -> Result<Sort> {
        let (name, order, missing) = match value {
            Value::String(name) => (name.as_str(), None, None),
            Value::Object(sort) if sort.len() == 1 => {
                let (name, how) =
                    sort.iter().next().map(|(name, how)| (name.as_str(), how)).unwrap_or(("", value));
                match how {
                    Value::String(order) => (name, Some(order.clone()), None),
                    Value::Object(how) => {
                        let how = Options::new("field_sort", how);
                        let order = how.text("order")?.map(str::to_owned);
                        let missing = how.get("missing").cloned();
                        how.get("unmapped_type");
                        how.done().map_err(|_| not_yet(format!("an option of the sort on [{name}]")))?;
                        (name, order, missing)
                    }
                    other => {
                        return Err(unparsable(format!(
                            "Unexpected {} in the sort on [{name}]",
                            token(other)
                        )));
                    }
                }
            }
            other => return Err(unparsable(format!("malformed sort format, found {}", token(other)))),
        };
        let descending = match order.as_deref() {
            None => name == "_score",
            Some("asc") => false,
            Some("desc") => true,
            Some(other) => return Err(refused(format!("Unknown SortOrder [{other}]"))),
        };
        let missing_first = match missing.as_ref().map(|missing| missing.as_str()) {
            None | Some(Some("_last")) => false,
            Some(Some("_first")) => true,
            _ => return Err(not_yet(format!("a value for [missing] in the sort on [{name}]"))),
        };
        let by = match name {
            "_score" => By::Score,
            "_doc" => By::Doc,
            name => By::Field(name.to_owned()),
        };
        Ok(Sort { by, descending, missing_first })
    };
    let sorts = match options.get("sort") {
        None => Vec::new(),
        Some(Value::Array(sorts)) => sorts.iter().map(one).collect::<Result<Vec<_>>>()?,
        Some(only) => vec![one(only)?],
    };
    if sorts.len() > MAX_SORTS {
        return Err(refused(format!("[sort] takes up to [{MAX_SORTS}] keys")));
    }
    Ok(sorts)
}

impl TopHits {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let mut fetch = Fetch { include_source: true, ..Fetch::default() };
        match options.get("_source") {
            None => {}
            Some(Value::Bool(include)) => fetch.include_source = *include,
            Some(filter) => fetch.source = Some(SourceFilter::from_json(filter)?),
        }
        fetch.highlight = options.get("highlight").map(HighlightSpec::from_json).transpose()?;
        const LATER: &[&str] = &[
            "explain",
            "version",
            "seq_no_primary_term",
            "stored_fields",
            "docvalue_fields",
            "fields",
            "script_fields",
        ];
        for later in LATER {
            if options.get(later).is_some_and(|value| *value != Value::Bool(false)) {
                return Err(not_yet(format!("[{later}] in [top_hits]")));
            }
        }
        let positive = |key: &'static str, default: usize| -> Result<usize> {
            match options.whole(key)? {
                None => Ok(default),
                Some(n) => usize::try_from(n)
                    .map_err(|_| refused(format!("[{key}] must be greater than or equal to 0. Found [{n}]"))),
            }
        };
        Ok(Self {
            from: positive("from", 0)?,
            size: positive("size", 3)?,
            sorts: parse_sorts(options)?,
            track_scores: options.flag("track_scores")?.unwrap_or(false),
            fetch,
        })
    }

    fn sorts_by_score(&self) -> bool {
        self.sorts.is_empty()
            || matches!(self.sorts.as_slice(), [Sort { by: By::Score, descending: true, .. }])
    }
}

/// Orders by the sort values, and then by place.
fn compare(sorts: &[Sort], a: &Found, b: &Found) -> Ordering {
    for (sort, (a, b)) in sorts.iter().zip(a.sort.iter().zip(&b.sort)) {
        let ordering = match (a, b) {
            (Key::Missing, Key::Missing) => Ordering::Equal,
            (Key::Missing, _) if sort.missing_first => Ordering::Less,
            (_, Key::Missing) if sort.missing_first => Ordering::Greater,
            (Key::Missing, _) => Ordering::Greater,
            (_, Key::Missing) => Ordering::Less,
            (a, b) if sort.descending => b.cmp(a),
            (a, b) => a.cmp(b),
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
    (a.index, a.split, a.segment, a.doc).cmp(&(b.index, b.split, b.segment, b.doc))
}

/// How documents are ordered if nobody says: best first.
fn by_score() -> Vec<Sort> {
    vec![Sort { by: By::Score, descending: true, missing_first: false }]
}

fn merge(sorts: &[Sort], keep: usize, parts: Vec<Partial>) -> Partial {
    let mut all = Top::default();
    for part in parts!(parts, Top) {
        all.total += part.total;
        all.max_score = match (all.max_score, part.max_score) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        all.found.extend(part.found);
    }
    all.found.sort_by(|a, b| compare(sorts, a, b));
    all.found.truncate(keep);
    Partial::Top(Box::new(all))
}

impl Aggregation for TopHits {
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let keep = self.from + self.size;
        if keep > MAX_HITS {
            return Err(refused(format!(
                "Top hits result window is too large, the top hits aggregator [{}]'s from + size must be less than \
                 or equal to: [{MAX_HITS}] but was [{keep}]. This limit can be set by changing the \
                 [index.max_inner_result_window] index level setting.",
                agg.name
            )));
        }
        let sorts = if self.sorts.is_empty() { by_score() } else { self.sorts.clone() };
        let scores = self.track_scores || self.sorts_by_score();
        BoundTop::bind(binding, sorts, &[], keep, scores, false)
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let sorts = if self.sorts.is_empty() { by_score() } else { self.sorts.clone() };
        Ok(merge(&sorts, self.from + self.size, parts))
    }

    fn finish(&self, part: Partial, agg: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let mut top = if let Partial::Top(top) = part { *top } else { Top::default() };
        for found in &mut top.found {
            if self.sorts_by_score() {
                found.sort.clear();
            }
        }
        let hits = Hits {
            number: agg.number,
            total: top.total,
            max_score: top.max_score,
            list: top.found.into_iter().skip(self.from).take(self.size).map(|found| (found, None)).collect(),
        };
        Ok(Answer { kind: "top_hits", json: Map::new(), body: Body::Hits(Box::new(hits)), kept: None })
    }

    fn fetch(&self) -> Option<&Fetch> {
        Some(&self.fetch)
    }
}

impl TopMetrics {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let source = |value: &Value| -> Result<Source> {
            let inner = Options::of("metrics", value)?;
            let source = Source::parse(&inner)?;
            inner.done()?;
            Ok(source)
        };
        let metrics = match options.get("metrics") {
            None => return Err(options.lacks("metrics")),
            Some(Value::Array(list)) => list.iter().map(source).collect::<Result<Vec<_>>>()?,
            Some(only) => vec![source(only)?],
        };
        let sorts = parse_sorts(options)?;
        if sorts.is_empty() {
            return Err(options.lacks("sort"));
        }
        if sorts.len() > 1 {
            return Err(refused("[top_metrics] only supports sorting on a single field"));
        }
        if metrics.is_empty() || metrics.len() > MAX_SORTS {
            return Err(refused(format!("[top_metrics] takes from one to [{MAX_SORTS}] metrics")));
        }
        let size = options.whole("size")?.unwrap_or(1);
        let size = usize::try_from(size)
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| refused(format!("[size] must be more than [0] but was [{size}]")))?;
        Ok(Self { sorts, metrics, size })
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
        let scores = self.sorts[0].by == By::Score;
        BoundTop::bind(binding, self.sorts.clone(), &self.metrics, self.size, scores, true)
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        Ok(merge(&self.sorts, self.size, parts))
    }

    fn finish(&self, part: Partial, _: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let top = if let Partial::Top(top) = part { *top } else { Top::default() };
        let names = || self.metrics.iter().map(|source| source.field.clone().unwrap_or_default());
        let first = |name: String, at: usize| {
            let number = top.found.first().and_then(|found| found.metrics[at].number());
            (name, number.unwrap_or(f64::NAN))
        };
        let numbers = names().enumerate().map(|(at, name)| first(name, at)).collect();
        let shown = |found: &Found| {
            let metrics = names().zip(&found.metrics).map(|(name, key)| (name, key.to_json()));
            let sort: Value = found.sort.iter().map(Key::to_json).collect();
            Value::Object(object([("sort", sort), ("metrics", Value::Object(metrics.collect()))]))
        };
        let json = object([("top", top.found.iter().map(shown).collect())]);
        Ok(Answer::metric("top_metrics", json, numbers))
    }

    fn numbers(&self) -> Numbers {
        Numbers::Named(self.metrics.iter().filter_map(|source| source.field.clone()).collect())
    }
}

/// A document in an answer, once it is loaded.
pub(crate) fn hit_json(found: &Found, index: &str, hit: Hit) -> Value {
    let mut out = Map::new();
    out.insert("_index".into(), index.into());
    out.insert("_id".into(), hit.id.into());
    out.insert("_score".into(), found.score.into());
    if let Some(source) = &hit.source {
        out.insert("_source".into(), serde_json::to_value(source).unwrap_or_default());
    }
    if !found.sort.is_empty() {
        out.insert("sort".into(), found.sort.iter().map(Key::to_json).collect());
    }
    if let Some(highlight) = hit.highlight {
        out.insert("highlight".into(), highlight);
    }
    Value::Object(out)
}

struct BoundTop {
    sorts: Vec<(Sort, Option<Values>)>,
    metrics: Vec<Values>,
    keep: usize,
    scores: bool,
    /// Whether documents without what they are ordered by are left out.
    strict: bool,
}

impl BoundTop {
    fn bind(
        binding: &Binding<'_>,
        sorts: Vec<Sort>,
        metrics: &[Source],
        keep: usize,
        scores: bool,
        strict: bool,
    ) -> Result<Box<dyn Bound>> {
        let mapper = binding.builder.mapper();
        let sorts = sorts.into_iter().map(|sort| {
            let By::Field(name) = &sort.by else { return Ok((sort, None)) };
            if mapper.field(name).is_none() {
                let reason = format!("No mapping found for [{name}] in order to sort on");
                return Err(Problem::bad("query_shard_exception", reason).into());
            }
            let values = Source::of_field(name).bind(binding, Accepts::Anything, "top_hits")?;
            if strict && matches!(values.held, Held::Word | Held::Address) {
                let kind = values.kind.map_or("keyword", |kind| kind.name());
                return Err(refused(format!(
                    "error building sort for field [{name}] of type [{kind}] in index [{}]: only supported on \
                     numeric fields",
                    binding.index
                )));
            }
            Ok((sort, Some(values)))
        });
        let sorts = sorts.collect::<Result<Vec<_>>>()?;
        let metrics = metrics.iter().map(|source| source.bind(binding, Accepts::Anything, "top_metrics"));
        Ok(Box::new(Self { sorts, metrics: metrics.collect::<Result<_>>()?, keep, scores, strict }))
    }
}

impl Bound for BoundTop {
    fn needs_scores(&self) -> bool {
        self.scores || self.sorts.iter().any(|(sort, _)| sort.by == By::Score)
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let sorts = self.sorts.iter().map(|(sort, values)| {
            let column = values.as_ref().map(|values| values.open(segment.reader)).transpose()?;
            Ok(SortColumn { sort: sort.clone(), column, ranks: Vec::new() })
        });
        let metrics =
            self.metrics.iter().map(|values| Ok((values.open(segment.reader)?, values.format.clone())));
        Ok(Box::new(TopCollector {
            sorts: sorts.collect::<Result<_>>()?,
            metrics: metrics.collect::<Result<_>>()?,
            keep: self.keep,
            strict: self.strict,
            show_scores: self.scores,
            segment: segment.ordinal,
            all: Vec::new(),
            fetched: Fetched::default(),
            lease: Lease::new(segment.budget),
        }))
    }
}

struct SortColumn {
    sort: Sort,
    column: Option<Column>,
    /// Of the documents of a block. The less, the better.
    ranks: Vec<Rank>,
}

/// Whether there is no value, and then the value, turned round if the
/// greatest comes first.
type Rank = (u8, u64);

/// Stands in for documents without a value.
const PRESENT: u8 = 1;

impl SortColumn {
    fn read(&mut self, block: &Block<'_>, fetched: &mut Fetched) {
        self.ranks.clear();
        let turn = if self.sort.descending { u64::MAX } else { 0 };
        let docs = block.docs;
        match (&self.column, &self.sort.by) {
            (Some(column), _) => {
                let none = if self.sort.missing_first { (PRESENT - 1, 0) } else { (PRESENT + 1, 0) };
                self.ranks.resize(docs.len(), none);
                column.fetch(docs, fetched);
                for (i, &raw) in fetched.raws.iter().enumerate() {
                    // The best of several counts.
                    let rank = &mut self.ranks[fetched.at(i)];
                    let new = (PRESENT, raw ^ turn);
                    if rank.0 != PRESENT || new < *rank {
                        *rank = new;
                    }
                }
            }
            (None, By::Score) => {
                let scores = block.scores.unwrap_or_default();
                self.ranks.extend(scores.iter().map(|&score| (PRESENT, f64::from(score).to_u64() ^ turn)));
                self.ranks.resize(docs.len(), (PRESENT, 0));
            }
            (None, _) => self.ranks.extend(docs.iter().map(|&doc| (PRESENT, u64::from(doc) ^ turn))),
        }
    }

    /// What ranks stand for.
    fn keys(&self, ranks: &[Rank]) -> Result<Vec<Key>> {
        let turn = if self.sort.descending { u64::MAX } else { 0 };
        let raws = ranks.iter().map(|(present, rank)| (*present == PRESENT).then_some(rank ^ turn));
        let Some(column) = &self.column else {
            return Ok(raws
                .map(|raw| match (raw, &self.sort.by) {
                    (Some(raw), By::Score) => Held::Double.key(raw),
                    (raw, _) => Key::Long(raw.unwrap_or(0) as i64),
                })
                .collect());
        };
        resolve(column, &raws.collect::<Vec<_>>())
    }
}

/// The keys of raw values in any order.
fn resolve(column: &Column, raws: &[Option<u64>]) -> Result<Vec<Key>> {
    let mut sorted: Vec<u64> = raws.iter().flatten().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let keys = column.keys(&sorted)?;
    let key = |raw: &Option<u64>| match raw.map(|raw| sorted.binary_search(&raw)) {
        Some(Ok(at)) => keys[at].clone(),
        _ => Key::Missing,
    };
    Ok(raws.iter().map(key).collect())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    ranks: Vec<Rank>,
    doc: u32,
    /// Bits of the score.
    score: u32,
}

#[derive(Default)]
struct Kept {
    total: u64,
    max_score: f32,
    /// The worst on top.
    best: BinaryHeap<Entry>,
}

struct TopCollector {
    sorts: Vec<SortColumn>,
    metrics: Vec<(Column, Format)>,
    keep: usize,
    strict: bool,
    show_scores: bool,
    segment: u32,
    all: Vec<Kept>,
    fetched: Fetched,
    lease: Lease,
}

impl Collector for TopCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.all.len() < block.buckets as usize {
            self.all.resize_with(block.buckets as usize, Kept::default);
        }
        self.sorts.iter_mut().for_each(|sort| sort.read(block, &mut self.fetched));
        let mut more = 0;
        for at in 0..block.docs.len() {
            let kept = &mut self.all[block.owners.of(at) as usize];
            kept.total += block.weight(at);
            let score = block.scores.map_or(0.0, |scores| scores[at]);
            kept.max_score = kept.max_score.max(score);
            if self.strict && self.sorts[0].ranks[at].0 != PRESENT {
                continue;
            }
            let doc = block.docs[at];
            if kept.best.len() >= self.keep {
                let Some(worst) = kept.best.peek() else { continue };
                let ranks = self.sorts.iter().map(|sort| sort.ranks[at]);
                if ranks.cmp(worst.ranks.iter().copied()).then(doc.cmp(&worst.doc)).is_ge() {
                    continue;
                }
                kept.best.pop();
            } else {
                more += size_of::<Entry>() + self.sorts.len() * size_of::<Rank>();
            }
            let ranks = self.sorts.iter().map(|sort| sort.ranks[at]).collect();
            kept.best.push(Entry { ranks, doc, score: score.to_bits() });
        }
        self.lease.more(more)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut out: Vec<Top> = Vec::with_capacity(owners.len());
        let mut entries: Vec<Entry> = Vec::new();
        for owner in owners {
            let Some(kept) = self.all.get_mut(*owner as usize) else {
                out.push(Top::default());
                continue;
            };
            let best = std::mem::take(&mut kept.best).into_sorted_vec();
            let found = best.iter().map(|entry| Found {
                score: self.show_scores.then_some(f32::from_bits(entry.score)),
                segment: self.segment,
                doc: entry.doc,
                ..Found::default()
            });
            out.push(Top {
                total: kept.total,
                max_score: self.show_scores.then_some(kept.max_score),
                found: found.collect(),
            });
            entries.extend(best);
        }
        // All at once, column by column.
        for (at, sort) in self.sorts.iter().enumerate() {
            let ranks: Vec<Rank> = entries.iter().map(|entry| entry.ranks[at]).collect();
            let keys = sort.keys(&ranks)?;
            out.iter_mut()
                .flat_map(|top| &mut top.found)
                .zip(keys)
                .for_each(|(found, key)| found.sort.push(key));
        }
        for (column, format) in &self.metrics {
            let mut raws = Vec::with_capacity(entries.len());
            for entry in &entries {
                column.fetch_sorted(&[entry.doc], &mut self.fetched);
                raws.push(self.fetched.raws.first().copied());
            }
            let as_shown = |key: Key| match format {
                Format::Plain => key,
                format => match (format, format.key(&key)) {
                    (Format::Unsigned, _) => Key::Text(key.to_json().to_string().into()),
                    (_, Some(text)) => Key::Text(text.into()),
                    (_, None) => key,
                },
            };
            let keys = resolve(column, &raws)?.into_iter().map(as_shown);
            let found = out.iter_mut().flat_map(|top| &mut top.found);
            found.zip(keys).for_each(|(found, key)| found.metrics.push(key));
        }
        Ok(out
            .into_iter()
            .map(|top| if top.total == 0 { Partial::Nothing } else { Partial::Top(Box::new(top)) })
            .collect())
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
            _ => {}
        }
    }
}
