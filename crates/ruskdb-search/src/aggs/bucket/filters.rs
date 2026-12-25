//! `filters`: a bucket for each of several queries, and
//! `adjacency_matrix`: for each pair of them as well.

use ruskdb_common::Result;
use serde_json::Value;

use super::matcher::{Matcher, Matches};
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Subs, check_buckets};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Group, Partial, join_groups};
use crate::aggs::source::Binding;
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::Key;
use crate::leaf::SplitStats;
use crate::query::mishap::Mishap;

/// Filters one aggregation can have.
const MAX_FILTERS: usize = 1024;

/// The same if all pairs are looked at.
const MAX_IN_MATRIX: usize = 100;

pub(crate) struct Filters {
    names: Option<Vec<String>>,
    queries: Vec<Value>,
    /// Whether buckets are listed by name.
    keyed: bool,
    /// Its name, if documents that match nothing have a bucket.
    other: Option<String>,
}

pub(crate) struct Matrix {
    names: Vec<String>,
    queries: Vec<Value>,
    separator: String,
}

fn check_count(count: usize, most: usize, name: &str) -> Result<()> {
    match count > most {
        true => Err(refused(format!(
            "Number of filters is too large, must be less than or equal to: [{most}] but was [{count}] in [{name}]."
        ))),
        false => Ok(()),
    }
}

impl Filters {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let (names, queries): (Option<Vec<String>>, Vec<Value>) = match options.get("filters") {
            Some(Value::Object(filters)) => {
                (Some(filters.keys().cloned().collect()), filters.values().cloned().collect())
            }
            Some(Value::Array(filters)) => (None, filters.clone()),
            _ => (None, Vec::new()),
        };
        if queries.is_empty() {
            return Err(refused("[filters] cannot be empty."));
        }
        check_count(queries.len(), MAX_FILTERS, name)?;
        let key = options.text("other_bucket_key")?;
        let other = options.flag("other_bucket")?.unwrap_or(key.is_some());
        let other = other.then(|| key.unwrap_or("_other_").to_string());
        let keyed = options.flag("keyed")?.unwrap_or(true) && names.is_some();
        Ok(Self { names, queries, keyed, other })
    }
}

impl Matrix {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let Some(Value::Object(filters)) = options.get("filters") else {
            return Err(refused(format!(
                "[filters] is missing in the adjacency_matrix aggregation [{name}]"
            )));
        };
        check_count(filters.len(), MAX_IN_MATRIX, name)?;
        let separator = options.text("separator")?.unwrap_or("&").to_string();
        Ok(Self {
            names: filters.keys().cloned().collect(),
            queries: filters.values().cloned().collect(),
            separator,
        })
    }

    /// The names of the buckets by their place: each filter by itself, then
    /// with those after it.
    fn keys(&self) -> impl Iterator<Item = String> {
        self.names.iter().enumerate().flat_map(move |(at, first)| {
            let pairs =
                self.names[at + 1..].iter().map(move |second| format!("{first}{}{second}", self.separator));
            std::iter::once(first.clone()).chain(pairs)
        })
    }
}

fn bind(queries: &[Value], binding: &Binding<'_>, places: Places) -> Result<Box<dyn Bound>> {
    let queries = queries.iter().map(|dsl| Matcher::bind(dsl, binding)).collect::<Result<_>>()?;
    Ok(Box::new(BoundFilters { queries, places }))
}

impl Aggregation for Filters {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        bind(&self.queries, binding, if self.other.is_some() { Places::WithOther } else { Places::Each })
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_groups(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let mut groups = if let Partial::Groups(groups) = part { groups } else { Vec::new() };
        let count = self.queries.len() + usize::from(self.other.is_some());
        groups.resize_with(count, Group::default);
        finishing.add_buckets(count)?;
        let mut list = Vec::with_capacity(count);
        for (at, group) in groups.into_iter().enumerate() {
            let mut bucket = Bucket::new(Key::Missing, group.count, agg.subs.finish(group.subs, finishing)?);
            if let Some(names) = &self.names {
                let name = names.get(at).or(self.other.as_ref()).cloned().unwrap_or_default();
                if !self.keyed {
                    bucket.json.insert("key".into(), name.clone().into());
                }
                bucket.name = Some(name);
            }
            list.push(bucket);
        }
        Ok(Answer::buckets("filters", list, self.keyed))
    }

    fn has_buckets(&self) -> bool {
        true
    }
}

impl Aggregation for Matrix {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        bind(&self.queries, binding, Places::Pairs)
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_groups(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let groups = if let Partial::Groups(groups) = part { groups } else { Vec::new() };
        let mut list = Vec::new();
        for (key, group) in self.keys().zip(groups).filter(|(_, group)| group.count > 0) {
            finishing.add_buckets(1)?;
            let mut bucket = Bucket::new(Key::Missing, group.count, agg.subs.finish(group.subs, finishing)?);
            bucket.json.insert("key".into(), key.clone().into());
            bucket.name = Some(key);
            list.push(bucket);
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Answer::buckets("adjacency_matrix", list, false))
    }

    fn has_buckets(&self) -> bool {
        true
    }
}

/// Which buckets there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Places {
    Each,
    /// And one for what is in none of these.
    WithOther,
    /// Each, followed by it together with those after it.
    Pairs,
}

struct BoundFilters {
    queries: Vec<Matcher>,
    places: Places,
}

impl Bound for BoundFilters {
    fn prepare(&self, split: &SplitStats) -> Result<()> {
        self.queries.iter().try_for_each(|query| query.prepare(split))
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let count = self.queries.len();
        Ok(Box::new(FiltersCollector {
            matches: self.queries.iter().map(|query| query.open(segment)).collect::<Result<_>>()?,
            places: self.places,
            width: match self.places {
                Places::Each => count,
                Places::WithOther => count + 1,
                Places::Pairs => count * (count + 1) / 2,
            },
            subs,
            counts: Vec::new(),
            marks: Vec::new(),
            at: Vec::new(),
            buckets: Vec::new(),
            lease: Lease::new(segment.budget),
            mishap: segment.mishap.clone(),
        }))
    }
}

struct FiltersCollector {
    matches: Vec<Matches>,
    places: Places,
    /// Buckets for each of the parent's.
    width: usize,
    subs: Subs,
    counts: Vec<u64>,
    /// Which queries the documents of a block match.
    marks: Vec<(u32, u32)>,
    at: Vec<u32>,
    buckets: Vec<u32>,
    lease: Lease,
    mishap: Mishap,
}

impl Collector for FiltersCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let count = block.buckets as usize * self.width;
        if self.counts.len() < count {
            // Every one of them is part of the answer, or could be.
            if self.places != Places::Pairs {
                check_buckets(count)?;
            }
            self.counts.resize(count, 0);
            self.lease.hold(8 * self.counts.capacity())?;
        }
        self.marks.clear();
        for (query, matches) in self.matches.iter_mut().enumerate() {
            matches.mark(block.docs, |at, matched| {
                if matched {
                    self.marks.push((at as u32, query as u32));
                }
            });
        }
        // A query that ran out of time knows of no more matches, but there may
        // be some.
        let has_other = self.places == Places::WithOther && !self.mishap.is_set();
        // By document, and then by query.
        if self.matches.len() > 1 {
            self.marks.sort_unstable();
        }
        self.at.clear();
        self.buckets.clear();
        let (width, all) = (self.width as u32, self.matches.len() as u32);
        let mut put = |at: u32, place: u32| {
            self.at.push(at);
            self.buckets.push(block.owners.of(at as usize) * width + place);
        };
        let mut from = 0;
        for at in 0..block.docs.len() as u32 {
            let own = self.marks[from..].iter().take_while(|mark| mark.0 == at).count();
            let marks = &self.marks[from..from + own];
            from += own;
            match self.places {
                Places::Pairs => {
                    for (n, (_, first)) in marks.iter().enumerate() {
                        // What comes before it in the triangle.
                        let start = first * all - first * first.saturating_sub(1) / 2;
                        marks[n..].iter().for_each(|(_, second)| put(at, start + second - first));
                    }
                }
                _ => marks.iter().for_each(|(_, query)| put(at, *query)),
            }
            if marks.is_empty() && has_other {
                put(at, all);
            }
        }
        for (at, bucket) in self.at.iter().zip(&self.buckets) {
            self.counts[*bucket as usize] += block.weight(*at as usize);
        }
        self.subs.pass(block, Some(&self.at), &self.buckets, count as u32)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let width = self.width as u32;
        let numbers: Vec<u32> = owners.iter().flat_map(|owner| owner * width..(owner + 1) * width).collect();
        let mut subs = self.subs.finish(&numbers)?.into_iter();
        let mut groups = numbers.iter().map(|number| Group {
            count: self.counts.get(*number as usize).copied().unwrap_or(0),
            subs: subs.next().unwrap_or_default(),
        });
        Ok(owners.iter().map(|_| Partial::Groups(groups.by_ref().take(self.width).collect())).collect())
    }
}
