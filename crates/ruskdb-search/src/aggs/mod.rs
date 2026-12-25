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
mod decimal;
mod metric;
mod moving;
mod options;
mod order;
mod partial;
mod pipeline;
mod registry;
mod slots;
mod source;
mod tree;
mod value;

use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;

pub(crate) use answer::Answers;
pub(crate) use block::check_buckets;
pub(crate) use collect::{Bound, Collected};
pub(crate) use metric::top::{Fetch, Found, hit_json};
pub(crate) use partial::Partial;
pub(crate) use source::Binding;

use answer::Finishing;
use options::refused;
use source::Shape;
use tree::Level;
use value::Held;

/// The aggregations of a search.
pub(crate) struct Request {
    level: Level,
    /// How many there are.
    count: usize,
    /// What to show of documents, by number of the aggregation that has
    /// them.
    fetches: Vec<Option<Fetch>>,
    /// Whether documents and splits the query does not match matter.
    pub needs_all_splits: bool,
    /// Whether sketches have to be joined after they are finished.
    wants_sketches: bool,
    /// Whether the answer for the same documents can change with time.
    pub is_fleeting: bool,
}

impl Request {
    pub fn parse(json: &Value) -> Result<Self> {
        let level = tree::parse(json)?;
        let (mut fetches, mut needs_all_splits, mut wants_sketches) = (Vec::new(), false, false);
        level.each(&mut |agg| {
            fetches.push((agg.number, agg.what.fetch().cloned()));
            needs_all_splits |= agg.what.needs_all_splits();
            wants_sketches |= agg.subs.pipelines.iter().any(|sub| sub.kind == "cumulative_cardinality");
        });
        fetches.sort_by_key(|(number, _)| *number);
        let count = fetches.last().map_or(0, |(number, _)| number + 1);
        let mut by_number = vec![None; count];
        for (number, fetch) in fetches {
            by_number[number] = fetch;
        }
        let is_fleeting = crate::query::changes_with_time(json);
        Ok(Self { level, count, fetches: by_number, needs_all_splits, wants_sketches, is_fleeting })
    }

    /// Looks up the fields in an index, `only_index` if it is the only one.
    pub fn bind(self: &Arc<Self>, binding: &Binding<'_>, only_index: bool) -> Result<Bound> {
        let aggs = self.level.bind(binding)?;
        let mut shapes = vec![Shape::default(); self.count];
        fn collect(aggs: &[tree::BoundAgg], shapes: &mut [Shape]) {
            for agg in aggs {
                shapes[agg.number] = agg.what.shape();
                collect(&agg.subs, shapes);
            }
        }
        collect(&aggs, &mut shapes);
        let everything = match binding.filter {
            Some(filter) => Some(binding.builder.build_at(filter, binding.now)?.query),
            None => None,
        };
        Ok(Bound { request: self.clone(), aggs, everything, shapes, only_index })
    }

    /// Joins what splits or indexes have found.
    pub fn merge(&self, sets: Vec<Vec<Partial>>) -> Result<Vec<Partial>> {
        self.level.merge(sets)
    }

    /// Tells of the documents in partial results where they are from.
    pub fn stamp(&self, parts: &mut [Partial], mut with: impl FnMut(&mut Found)) {
        if self.fetches.iter().any(Option::is_some) {
            parts.iter_mut().for_each(|part| part.each_found(&mut with));
        }
    }

    /// The answers. `bound` are all indexes that were searched.
    pub fn finish(&self, parts: Vec<Partial>, bound: &[&Bound]) -> Result<Answers> {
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
        self.level.finish(parts, &Finishing::new(&shapes))
    }

    /// What to show of the documents of an aggregation.
    pub fn fetch(&self, number: usize) -> Option<&Fetch> {
        self.fetches.get(number)?.as_ref()
    }
}

impl Bound {
    /// Tells apart what decides how a split is read, besides the request.
    pub fn reading(&self) -> String {
        self.shapes.iter().map(|shape| format!("{:?},", shape.held)).collect()
    }
}
