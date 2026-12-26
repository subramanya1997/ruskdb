//! Aggregations: numbers and buckets over the documents a query matches.
//!
//! A [`Request`] is read once, looked up in the mapping of each index
//! ([`Request::bind`]) and run on each split. What the segments of a split
//! find is joined, and so is what splits and indexes find; only the end of
//! it, [`Request::finish`], picks what is shown and computes from it.

mod answer;
mod block;
mod bucket;
mod collect;
mod column;
mod compare;
mod doc_counts;
mod made;
mod meter;
mod metric;
pub(crate) mod options;
mod order;
mod partial;
mod pipeline;
mod registry;
mod script;
mod slots;
mod source;
mod tree;
mod value;
mod valued;
mod zeros;

use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;

pub(crate) use answer::{Answers, Style};
pub(crate) use block::check_buckets;
pub use block::{AggregationRules, MAX_BUCKETS};
pub(crate) use collect::{Bound, Collected, Place};
pub(crate) use compare::{Comparison, Loaded, Lookup};
pub(crate) use meter::Meters;
pub(crate) use metric::top::{Found, hit_json};
pub(crate) use partial::Partial;
pub(crate) use script::deadline;
pub(crate) use source::Binding;
pub(crate) use value::java_double;

/// The aggregations there are, each with the kinds of fields it takes.
pub fn kinds() -> impl Iterator<Item = (&'static str, &'static [&'static str])> {
    registry::KINDS.iter().copied()
}

use answer::Finishing;
use options::refused;
use script::Scripted;
use source::Shape;
use tree::Level;
use value::Held;

use crate::query::Occasion;
use crate::query::in_time::InTime;
use crate::ranking::Ranking;
use crate::request::SearchRequest;

/// The aggregations of a search.
pub(crate) struct Request {
    level: Level,
    /// How many there are.
    count: usize,
    /// Whether any returns documents.
    has_hits: bool,
    /// Whether documents and splits the query does not match matter.
    pub needs_all_splits: bool,
    /// Whether sketches have to be joined after they are finished.
    wants_sketches: bool,
    /// Whether the answer for a split can change although its documents do
    /// not: with time, or with the splits before it.
    pub is_fleeting: bool,
    /// The fields whose values it reads, and maybe others.
    fields: Vec<String>,
    /// Whether anything may go by scores.
    pub may_score: bool,
    /// Whether anything stands in for missing values, so that it matters what
    /// type a field has in other indexes.
    pub fills_in: bool,
    /// Whether scripts finish the answers, and whether any of them is one of
    /// the cluster's.
    pub has_scripts: bool,
    pub calls_scripts: bool,
    /// Whether the cluster may restrict which scripts these are.
    pub has_scripted_metrics: bool,
    /// Whether the answer may have more buckets than were asked for.
    pub has_buckets: bool,
    /// Whether each document counts once, whatever it stands for.
    counts_once: bool,
    /// The aggregations with documents whose sources others compute with.
    read_by_source: Vec<usize>,
}

impl Request {
    pub fn parse(json: &Value) -> Result<Self> {
        let mut fields = Vec::new();
        named_fields(json, &mut fields);
        let (fills_in, may_score) = (fills_in(json), may_score(json));
        Ok(Self {
            fields,
            fills_in,
            may_score,
            ..Self::of(tree::parse(json)?, crate::query::changes_with_time(json))
        })
    }

    fn of(level: Level, mut is_fleeting: bool) -> Self {
        let (mut count, mut has_hits) = (0, false);
        let (mut needs_all_splits, mut wants_sketches) = (false, false);
        let (mut has_scripts, mut calls_scripts) = (false, false);
        let (mut has_scripted_metrics, mut has_buckets) = (false, false);
        level.each(&mut |agg| {
            count = count.max(agg.number + 1);
            has_hits |= agg.what.section().is_some();
            is_fleeting |= agg.what.is_tied_to_place();
            needs_all_splits |= agg.what.needs_all_splits();
            wants_sketches |= agg.subs.pipelines.iter().any(|sub| sub.kind == "cumulative_cardinality");
            has_scripted_metrics |= agg.what.is_scripted_metric();
            has_buckets |= agg.what.has_buckets();
            let of_pipelines = agg.subs.pipelines.iter().filter_map(|sub| sub.what.script());
            for script in of_pipelines.map(Scripted::asked).chain(agg.what.scripts()) {
                has_scripts = true;
                calls_scripts |= script.is_stored();
            }
        });
        let (fields, mut read_by_source) = (Vec::new(), Vec::new());
        level.read_by_source(&mut read_by_source);
        Self {
            level,
            count,
            has_hits,
            needs_all_splits,
            wants_sketches,
            is_fleeting,
            has_scripts,
            calls_scripts,
            fields,
            fills_in: false,
            may_score: true,
            has_scripted_metrics,
            has_buckets,
            counts_once: false,
            read_by_source,
        }
    }

    /// To have every aggregation measured in an index.
    pub fn meters(&self) -> Arc<Meters> {
        Meters::new(self.count)
    }

    /// Looks up the fields in an index, `only_index` if it is the only one.
    pub fn bind(self: &Arc<Self>, binding: &Binding<'_>, only_index: bool) -> Result<Bound> {
        let aggs = self.level.bind(binding)?;
        let (mut shapes, mut levels) = (vec![Shape::default(); self.count], vec![None; self.count]);
        fn collect(aggs: &[tree::BoundAgg], shapes: &mut [Shape], levels: &mut [Option<usize>]) {
            for agg in aggs {
                (shapes[agg.number], levels[agg.number]) = (agg.what.shape(), agg.level);
                collect(&agg.subs, shapes, levels);
            }
        }
        collect(&aggs, &mut shapes, &mut levels);
        let everything = match binding.filter {
            Some(filter) => {
                let query = binding.ctx.builder.build_on(filter, binding.occasion)?.query;
                Some(InTime::around(query, &binding.occasion.mishap))
            }
            None => None,
        };
        let mapper = binding.ctx.builder.mapper();
        let is_runtime = |name: &String| mapper.mapped(name).is_some_and(|field| field.runtime.is_some());
        let needs = binding.needs.get();
        debug_assert!(self.may_score || !(needs.scores || tree::any_needs_scores(&aggs)));
        Ok(Bound {
            request: self.clone(),
            aggs,
            everything,
            shapes,
            levels,
            only_index,
            makes_values: needs.docs || self.fields.iter().any(is_runtime),
            scores_values: needs.scores,
            meters: binding.meters.cloned(),
            has_doc_counts: !self.counts_once && mapper.doc_count().is_some(),
            mishap: binding.occasion.mishap.clone(),
        })
    }

    /// Joins what splits or indexes have found.
    pub fn merge(&self, mut sets: Vec<Vec<Partial>>) -> Result<Vec<Partial>> {
        if !self.needs_all_splits {
            return self.level.merge(sets);
        }
        let zeros = sets.iter_mut().flat_map(zeros::take).collect();
        let mut parts = self.level.merge(sets)?;
        parts.push(Partial::Zeros(zeros::join(zeros, &self.level)?));
        Ok(parts)
    }

    /// Tells partial results of an index which of the indexes it is.
    pub fn stamp_index(&self, parts: &mut [Partial], at: u32) {
        self.stamp(parts, |found| found.address.index = at);
        if self.needs_all_splits && at > 0 {
            zeros::stamp(parts, at);
        }
    }

    /// Tells of the documents in partial results where they are from.
    pub fn stamp(&self, parts: &mut [Partial], mut with: impl FnMut(&mut Found)) {
        if self.has_hits {
            parts.iter_mut().for_each(|part| part.each_found(&mut with));
        }
    }

    /// The answers, with at most so many buckets. `bound` are all indexes
    /// that were searched, and `comparison` is what
    /// [`lookups`](Self::lookups) found.
    pub fn finish(
        &self,
        mut parts: Vec<Partial>,
        bound: &[Arc<Bound>],
        comparison: &Comparison,
        occasion: &Occasion,
        most_buckets: usize,
    ) -> Result<Answers> {
        // Words, addresses and numbers cannot be told in one answer.
        let mut mixed = None;
        self.level.each(&mut |agg| {
            let sort = |shape: &Shape| match shape.held {
                None => 0u8,
                Some(Held::Word) => 1,
                Some(Held::Address) => 2,
                Some(_) => 3,
            };
            let shapes = bound.iter().map(|bound| &bound.shapes[agg.number]);
            let sorts = shapes.map(|shape| match shape.parts.is_empty() {
                true => vec![sort(shape)],
                false => shape.parts.iter().map(sort).collect(),
            });
            let mut known = vec![0; agg.what.fields()];
            for sorts in sorts {
                for (known, sort) in known.iter_mut().zip(sorts).filter(|(_, sort)| *sort != 0) {
                    if *known != 0 && *known != sort {
                        mixed = Some(&agg.name);
                    }
                    *known = sort;
                }
            }
        });
        if let Some(name) = mixed {
            return Err(refused(format!(
                "The field of aggregation [{name}] has types in the indexes that do not go together"
            )));
        }
        let shape = |number: usize| {
            let known = bound.iter().map(|bound| &bound.shapes[number]);
            let mut mapped = known.clone().filter(|shape| shape.held.is_some());
            mapped.next().or(known.clone().next()).cloned().unwrap_or_default()
        };
        let shapes: Vec<Shape> = (0..self.count).map(shape).collect();
        let zeros = zeros::take(&mut parts);
        self.level.finish(parts, &Finishing::new(&shapes, comparison, zeros, occasion, most_buckets))
    }

    /// What to show of documents, by number of the aggregation that returns
    /// them.
    pub fn sections(&self) -> Vec<(usize, &SearchRequest)> {
        let mut sections = Vec::new();
        self.level.each(&mut |agg| sections.extend(agg.what.section().map(|section| (agg.number, section))));
        sections
    }
}

/// What `field` and `fields` say, anywhere in the aggregations.
fn named_fields(json: &Value, out: &mut Vec<String>) {
    match json {
        Value::Array(items) => items.iter().for_each(|item| named_fields(item, out)),
        Value::Object(object) => {
            for (key, value) in object {
                match (key.as_str(), value) {
                    ("field", Value::String(name)) => out.push(name.clone()),
                    ("fields", Value::Array(names)) => {
                        out.extend(names.iter().filter_map(Value::as_str).map(String::from));
                    }
                    _ => named_fields(value, out),
                }
            }
        }
        _ => {}
    }
}

/// Whether there is a `missing` beside a `field` anywhere.
fn fills_in(json: &Value) -> bool {
    match json {
        Value::Array(items) => items.iter().any(fills_in),
        Value::Object(object) => {
            object.contains_key("missing") && object.contains_key("field") || object.values().any(fills_in)
        }
        _ => false,
    }
}

/// Whether anything may go by scores. It says so unless it is sure.
fn may_score(json: &Value) -> bool {
    const KINDS: &[&str] = &["top_hits", "top_metrics", "sampler", "diversified_sampler", "scripted_metric"];
    match json {
        Value::String(text) => text.contains("_score"),
        Value::Array(items) => items.iter().any(may_score),
        Value::Object(object) => object.iter().any(|(key, value)| {
            let is_stored = key == "script" && value.get("id").is_some();
            is_stored || KINDS.contains(&key.as_str()) || may_score(value)
        }),
        _ => false,
    }
}

impl Bound {
    /// Whether the answer for a split can change although its documents do
    /// not. Scripts may look at the clock, and at other fields.
    pub fn is_fleeting(&self) -> bool {
        self.request.is_fleeting || self.makes_values
    }

    pub fn needs_scores(&self) -> bool {
        self.scores_values || tree::any_needs_scores(&self.aggs)
    }

    /// The order of the documents an aggregation returns.
    pub fn ranking(&self, number: usize) -> Option<&Ranking> {
        self.shapes.get(number)?.ranking.as_deref()
    }

    /// The level whose nested objects an aggregation looks at, `None` for
    /// documents.
    pub fn level(&self, number: usize) -> Option<usize> {
        self.levels.get(number).copied().flatten()
    }
}
