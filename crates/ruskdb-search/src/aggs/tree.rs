//! The aggregations of a request as a tree, and what each kind of them has
//! to be able to do.

use std::sync::Arc;
use std::time::Instant;

use ruskdb_common::{Problem, Result};
use ruskdb_script::Asked;
use serde_json::{Map, Value};
use tantivy::{DocId, SegmentReader};

use super::answer::{Answer, Answers, Finishing};
use super::block::{Budget, Collector, Lease, Subs};
use super::bucket::significant::Wanted;
use super::doc_counts::DocCounts;
use super::made::{Seen, Sight};
use super::meter::Meters;
use super::options::{Options, closest, refused, token, unparsable};
use super::partial::Partial;
use super::pipeline::Pipeline;
use super::source::{Binding, Shape};
use super::zeros::Told;
use crate::leaf::SplitStats;
use crate::nested::levels::{OpenLevel, Way};
use crate::query::mishap::Mishap;
use crate::request::SearchRequest;
use crate::request::order::members;
use crate::service::QueryContext;

/// Levels of aggregations inside each other.
const MAX_DEPTH: usize = 32;

/// Aggregations of one request.
const MAX_AGGREGATIONS: usize = 1000;

/// The aggregations at one place.
#[derive(Default)]
pub(crate) struct Level {
    pub aggs: Vec<Agg>,
    pub pipelines: Vec<Pipeline>,
}

pub(crate) struct Agg {
    pub name: String,
    pub kind: String,
    /// Its place among all aggregations of the request.
    pub number: usize,
    pub meta: Option<Value>,
    pub what: Box<dyn Aggregation>,
    pub subs: Level,
}

/// A segment that is being searched.
pub(crate) struct Segment<'a> {
    pub reader: &'a SegmentReader,
    pub split: &'a SplitStats,
    /// Its place in the split.
    pub ordinal: u32,
    /// How many documents the index has before it.
    pub base: u64,
    /// Whether no other segment takes part in the request.
    pub alone: bool,
    pub budget: &'a Arc<Budget>,
    pub sight: &'a Sight<'a>,
    pub meters: Option<&'a Arc<Meters>>,
    /// If some of its documents may stand for several. Nested objects never
    /// do.
    pub doc_counts: Option<&'a DocCounts>,
    /// Where to tell of terms without documents.
    pub told: &'a Told,
    /// The one with the documents, if this has nested objects of theirs, and
    /// how to get from there to these.
    pub documents: Option<(&'a Segment<'a>, &'a Way)>,
    pub mishap: &'a Mishap,
}

impl<'a> Segment<'a> {
    pub fn documents<'b>(&'b self) -> &'b Segment<'a>
    where
        'a: 'b,
    {
        self.documents.map_or(self, |(documents, _)| documents)
    }

    /// To be told of the document or object before which the work ended.
    pub fn miss(&self, doc: DocId) {
        let doc = self.documents.map_or(doc, |(_, way)| way.parent(doc));
        self.mishap.miss(self.documents().reader.segment_id(), doc);
    }
}

/// What the aggregations inside of one look at.
pub(crate) enum Inside {
    /// The same as this one.
    Same,
    Documents,
    /// The nested objects of a level, and how to get there from the
    /// documents.
    Objects(Arc<OpenLevel>, Way),
    /// There is nothing.
    Nothing,
}

/// What numbers an answer has.
pub(crate) enum Numbers {
    None,
    /// Just one, called `value`.
    One,
    /// Several, of which one has to be named.
    Named(Vec<String>),
}

/// A kind of aggregation with its options, whatever the index.
pub(crate) trait Aggregation: Send + Sync {
    /// Looks up what it needs from an index.
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>>;

    /// What the aggregations inside of it look their fields up in, if not in
    /// the same.
    fn context(&self, _binding: &Binding<'_>) -> Result<Option<Arc<QueryContext>>> {
        Ok(None)
    }

    /// Joins what several segments, splits or indexes have. None of the
    /// parts is [`Partial::Nothing`].
    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial>;

    /// The answer. `Nothing` if no document was seen, or no index has the
    /// field.
    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer>;

    /// Whether the answer has one bucket, so that paths lead through it.
    fn is_single_bucket(&self) -> bool {
        false
    }

    /// Whether the answer is a list of buckets.
    fn has_buckets(&self) -> bool {
        false
    }

    /// Whether documents the query does not match matter, so that no split
    /// can be left out.
    fn needs_all_splits(&self) -> bool {
        self.is_global()
    }

    /// The numbers of the answer that others can refer to.
    fn numbers(&self) -> Numbers {
        Numbers::None
    }

    /// How many fields have values that the answer shows.
    fn fields(&self) -> usize {
        1
    }

    /// Whether documents outside of the query are wanted.
    fn is_global(&self) -> bool {
        false
    }

    /// Whether its buckets follow each other at intervals, as some pipeline
    /// aggregations require.
    fn is_histogram(&self) -> bool {
        false
    }

    /// The least number of documents its buckets have to have.
    fn least(&self) -> u64 {
        0
    }

    /// What to show of documents, if the answer has any.
    fn section(&self) -> Option<&SearchRequest> {
        None
    }

    /// Whether what a split has to say depends on where it is in the index.
    fn is_tied_to_place(&self) -> bool {
        false
    }

    /// The scripts without which its answers cannot be finished.
    fn scripts(&self) -> Vec<&Asked> {
        Vec::new()
    }

    /// Whether the cluster may restrict which scripts it has.
    fn is_scripted_metric(&self) -> bool {
        false
    }

    /// What has to be counted among other documents than those the query
    /// matches, if there is anything. [`want`](Self::want) adds the values.
    fn wanted(&self) -> Option<Wanted> {
        None
    }

    fn want(&self, _part: &Partial, _wanted: &mut Wanted) -> Result<()> {
        Ok(())
    }

    /// Checks that depend on where it stands and what is in it. `above` are
    /// the aggregations it is in, the innermost last.
    fn check(&self, _agg: &Agg, _above: &[&Agg]) -> Result<()> {
        Ok(())
    }
}

/// An aggregation on one index.
pub(crate) trait Bound: Send + Sync {
    fn shape(&self) -> Shape {
        Shape::default()
    }

    fn needs_scores(&self) -> bool {
        false
    }

    /// Whether buckets of a segment may still be put together at the end, so
    /// that what is in them has to be complete.
    fn joins_buckets(&self) -> bool {
        false
    }

    /// Whether it tells of terms without documents.
    fn lists_zeros(&self) -> bool {
        false
    }

    /// Whether it is worth to wait for which buckets of the parent are
    /// wanted before looking at documents.
    fn is_heavy(&self) -> bool {
        true
    }

    fn inside(&self, _segment: &Segment<'_>) -> Result<Inside> {
        Ok(Inside::Same)
    }

    /// Does once for a split what would otherwise be done for each of its
    /// segments.
    fn prepare(&self, _: &SplitStats) -> Result<()> {
        Ok(())
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>>;
}

/// The aggregations at one place, on one index.
pub(crate) struct BoundAgg {
    pub number: usize,
    pub global: bool,
    /// The number of the level whose nested objects it looks at.
    pub level: Option<usize>,
    pub what: Box<dyn Bound>,
    pub subs: Vec<BoundAgg>,
}

impl BoundAgg {
    pub fn prepare(&self, split: &SplitStats) -> Result<()> {
        match self.level {
            None => self.what.prepare(split)?,
            Some(number) => {
                if let Some(levels) = split.levels()
                    && let Some(level) = levels.level(number)?
                {
                    self.what.prepare(&level.stats)?;
                }
            }
        }
        self.subs.iter().try_for_each(|sub| sub.prepare(split))
    }
}

/// What the name of a type stands for.
pub(crate) enum What {
    Agg(Box<dyn Aggregation>),
    /// One that cannot have others inside.
    Leaf(Box<dyn Aggregation>),
    Pipeline(super::pipeline::Kind),
}

/// Reads all aggregations of a request.
pub(crate) fn parse(value: &Value) -> Result<Level> {
    let mut numbers = 0;
    let level = parse_level(value, 0, &mut numbers)?;
    level.check(&mut Vec::new())?;
    Ok(level)
}

fn parse_level(value: &Value, depth: usize, numbers: &mut usize) -> Result<Level> {
    let Some(aggs) = value.as_object() else {
        return Err(unparsable(format!("Unknown key for a {} in [aggs].", token(value))));
    };
    if depth >= MAX_DEPTH {
        return Err(refused(format!("Aggregations are nested more than [{MAX_DEPTH}] levels deep")));
    }
    let mut level = Level::default();
    for (name, body) in members(aggs) {
        if name.is_empty() || name.contains(['[', ']', '>']) {
            return Err(unparsable(format!(
                "Invalid aggregation name [{name}]. Aggregation names can contain any character except '[', ']', \
                 and '>'"
            )));
        }
        let Value::Object(body) = body else {
            return Err(unparsable(format!(
                "Aggregation definition for [{name} starts with a [{}], expected a [START_OBJECT].",
                token(body)
            )));
        };
        *numbers += 1;
        if *numbers > MAX_AGGREGATIONS {
            return Err(refused(format!("A request can have up to [{MAX_AGGREGATIONS}] aggregations")));
        }
        parse_one(name, body, depth, numbers, &mut level)?;
    }
    Ok(level)
}

fn parse_one(
    name: &str,
    body: &Map<String, Value>,
    depth: usize,
    numbers: &mut usize,
    level: &mut Level,
) -> Result<()> {
    let number = *numbers - 1;
    let (mut meta, mut subs, mut what) = (None, None, None);
    for (key, value) in body {
        match key.as_str() {
            "meta" if value.is_object() => meta = Some(value.clone()),
            "aggs" | "aggregations" if value.is_object() => {
                if subs.is_some() {
                    return Err(unparsable(format!("Found two sub aggregation definitions under [{name}]")));
                }
                subs = Some(value);
            }
            kind => {
                let Value::Object(options) = value else {
                    return Err(unparsable(format!(
                        "Expected [START_OBJECT] under [{kind}], but got a [{}] in [{name}]",
                        token(value)
                    )));
                };
                if let Some((first, _)) = &what {
                    return Err(unparsable(format!(
                        "Found two aggregation type definitions in [{name}]: [{first}] and [{kind}]"
                    )));
                }
                let options = Options::new(kind, options);
                let parsed = super::registry::parse(kind, name, &options)?.ok_or_else(|| unknown(kind))?;
                options.done()?;
                what = Some((kind, parsed));
            }
        }
    }
    let Some((kind, what)) = what else {
        return Err(unparsable(format!("Missing definition for aggregation [{name}]")));
    };
    let subs = match subs {
        Some(value) => parse_level(value, depth + 1, numbers)?,
        None => Level::default(),
    };
    if !matches!(what, What::Agg(_)) && !subs.is_empty() {
        return Err(refused(match what {
            What::Leaf(_) => format!("Aggregator [{name}] of type [{kind}] cannot accept sub-aggregations"),
            _ => format!("Aggregation [{name}] cannot define sub-aggregations"),
        }));
    }
    match what {
        What::Agg(what) | What::Leaf(what) => {
            level.aggs.push(Agg { name: name.to_string(), kind: kind.to_string(), number, meta, what, subs });
        }
        What::Pipeline(what) => {
            level.pipelines.push(Pipeline { name: name.to_string(), meta, kind: kind.to_string(), what });
        }
    }
    Ok(())
}

fn unknown(kind: &str) -> ruskdb_common::Error {
    let hint = match closest(kind, super::registry::KINDS.iter().map(|(known, _)| *known)) {
        Some(meant) => format!(" did you mean [{meant}]?"),
        None => String::new(),
    };
    let cause = Problem::bad("named_object_not_found_exception", format!("unknown field [{kind}]{hint}"));
    Problem::bad("parsing_exception", format!("Unknown aggregation type [{kind}]{hint}"))
        .because(cause)
        .into()
}

impl Level {
    pub fn is_empty(&self) -> bool {
        self.aggs.is_empty() && self.pipelines.is_empty()
    }

    fn check<'a>(&'a self, above: &mut Vec<&'a Agg>) -> Result<()> {
        for agg in &self.aggs {
            agg.what.check(agg, above)?;
            above.push(agg);
            agg.subs.check(above)?;
            above.pop();
        }
        super::pipeline::check(self, above.last().copied())
    }

    pub fn bind(&self, binding: &Binding<'_>) -> Result<Vec<BoundAgg>> {
        let level = binding.ctx.builder.level();
        self.aggs
            .iter()
            .map(|agg| {
                let bind = || {
                    let context = agg.what.context(binding)?;
                    let inside = Binding { ctx: context.as_ref().unwrap_or(binding.ctx), ..*binding };
                    Ok(BoundAgg {
                        number: agg.number,
                        global: agg.what.is_global(),
                        level,
                        what: agg.what.bind(binding, agg)?,
                        subs: agg.subs.bind(&inside)?,
                    })
                };
                match binding.meters {
                    Some(meters) => meters.binding(agg.number, bind),
                    None => bind(),
                }
            })
            .collect()
    }

    /// Joins several sets of partial results of these aggregations. An
    /// empty set stands for one of nothing.
    pub fn merge(&self, sets: Vec<Vec<Partial>>) -> Result<Vec<Partial>> {
        let mut sets: Vec<Vec<Partial>> = sets.into_iter().filter(|set| !set.is_empty()).collect();
        if sets.len() <= 1 {
            return Ok(sets.pop().unwrap_or_else(|| self.nothing()));
        }
        let mut by_agg: Vec<Vec<Partial>> =
            self.aggs.iter().map(|_| Vec::with_capacity(sets.len())).collect();
        for set in sets {
            for (all, part) in by_agg.iter_mut().zip(set) {
                if !matches!(part, Partial::Nothing) {
                    all.push(part);
                }
            }
        }
        self.aggs
            .iter()
            .zip(by_agg)
            .map(|(agg, mut parts)| match parts.len() {
                0 => Ok(Partial::Nothing),
                1 => Ok(parts.remove(0)),
                _ => agg.what.merge(parts, &agg.subs),
            })
            .collect()
    }

    pub fn nothing(&self) -> Vec<Partial> {
        self.aggs.iter().map(|_| Partial::Nothing).collect()
    }

    pub fn finish(&self, parts: Vec<Partial>, finishing: &Finishing<'_>) -> Result<Answers> {
        let parts = if parts.is_empty() { self.nothing() } else { parts };
        let mut answers = Answers::with_capacity(self.aggs.len() + self.pipelines.len());
        for (agg, part) in self.aggs.iter().zip(parts) {
            let mut answer = agg.what.finish(part, agg, finishing)?;
            if !agg.subs.pipelines.is_empty() {
                super::pipeline::run_inside(&agg.subs, &agg.name, &mut answer, finishing)?;
            }
            answers.push(&agg.name, agg.meta.as_ref(), answer);
        }
        if !self.pipelines.is_empty() {
            super::pipeline::run_beside(self, &mut answers)?;
        }
        Ok(answers)
    }

    /// Calls `with` for every partial result of these aggregations and of
    /// those in their buckets.
    pub fn each_part(
        &self,
        parts: &[Partial],
        with: &mut dyn FnMut(&Agg, &Partial) -> Result<()>,
    ) -> Result<()> {
        for (agg, part) in self.aggs.iter().zip(parts) {
            with(agg, part)?;
            if !agg.subs.aggs.is_empty() {
                part.each_group(&mut |group| agg.subs.each_part(&group.subs, with))?;
            }
        }
        Ok(())
    }

    /// Calls `with` for every aggregation, outer ones first.
    pub fn each<'a>(&'a self, with: &mut dyn FnMut(&'a Agg)) {
        for agg in &self.aggs {
            with(agg);
            agg.subs.each(with);
        }
    }
}

/// Collectors for these aggregations on a segment.
pub(crate) fn collectors<'a>(
    aggs: impl Iterator<Item = &'a BoundAgg>,
    segment: &Segment<'_>,
) -> Result<Subs> {
    let (mut list, mut heavy, mut lists_zeros) = (Vec::new(), false, false);
    for agg in aggs {
        let meters = segment.meters.map(|meters| (meters, Instant::now()));
        let alone = segment.alone && !agg.what.joins_buckets();
        let here = Segment { alone, ..*segment };
        let subs = match agg.what.inside(segment)? {
            Inside::Same => collectors_of(&agg.subs, &here)?,
            Inside::Documents => collectors_of(&agg.subs, &Segment { alone, ..*segment.documents() })?,
            Inside::Objects(level, way) => {
                let (split, documents) = (&*level.stats, segment.documents());
                let (reader, ordinal) = (level.segment(&way), way.segment);
                let mut lease = Lease::new(segment.budget);
                let seen = documents.sight.inside(&way, &mut lease)?;
                let sight = &seen.as_ref().map_or_else(Sight::default, Seen::sight);
                let documents = Some((documents, &way));
                let objects = Segment { reader, split, ordinal, documents, sight, doc_counts: None, ..here };
                collectors_of(&agg.subs, &objects)?
            }
            Inside::Nothing => Subs::new(Vec::new(), false),
        };
        lists_zeros |= subs.lists_zeros || agg.what.lists_zeros();
        let collector = agg.what.collector(segment, subs)?;
        list.push(match meters {
            Some((meters, since)) => meters.on(agg.number, collector, since),
            None => collector,
        });
        heavy |= agg.what.is_heavy();
    }
    let mut subs = Subs::new(list, heavy);
    subs.lists_zeros = lists_zeros;
    Ok(subs)
}

fn collectors_of(aggs: &[BoundAgg], segment: &Segment<'_>) -> Result<Subs> {
    collectors(aggs.iter(), segment)
}

pub(crate) fn any_needs_scores(aggs: &[BoundAgg]) -> bool {
    aggs.iter().any(|agg| agg.what.needs_scores() || any_needs_scores(&agg.subs))
}
