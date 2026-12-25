//! `string_stats`.

use std::collections::BTreeMap;

use ruskdb_common::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{or_null, put};
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::Options;
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, decimal};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Format, Key, NumberMap};

pub(crate) struct StringStats {
    source: Source,
    format: Option<String>,
    distribution: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Strings {
    count: u64,
    length: u64,
    shortest: u64,
    longest: u64,
    chars: BTreeMap<char, u64>,
}

impl StringStats {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let mut source = Source::parse(options)?;
        // It is for the numbers of the answer, not for the strings.
        let format = source.format.take();
        Ok(Self { source, format, distribution: options.flag("show_distribution")?.unwrap_or(false) })
    }
}

impl Strings {
    fn add(&mut self, text: &str, times: u64) {
        let length = text.chars().map(|c| c.len_utf16() as u64).sum();
        self.shortest = if self.count == 0 { length } else { self.shortest.min(length) };
        self.longest = self.longest.max(length);
        self.count += times;
        self.length += length * times;
        text.chars().for_each(|c| *self.chars.entry(c).or_default() += times);
    }

    fn merge(&mut self, other: &Strings) {
        self.shortest = if self.count == 0 { other.shortest } else { self.shortest.min(other.shortest) };
        self.longest = self.longest.max(other.longest);
        self.count += other.count;
        self.length += other.length;
        other.chars.iter().for_each(|(c, count)| *self.chars.entry(*c).or_default() += count);
    }

    /// The share of each character, the most frequent first.
    fn shares(&self) -> Vec<(char, f64)> {
        let mut shares: Vec<(char, f64)> =
            self.chars.iter().map(|(c, count)| (*c, *count as f64 / self.length as f64)).collect();
        shares.sort_by(|a, b| b.1.total_cmp(&a.1));
        shares
    }

    fn numbers(&self) -> [(&'static str, f64); 5] {
        let some = |number: u64| if self.count == 0 { f64::NAN } else { number as f64 };
        let entropy: f64 = self.shares().iter().map(|(_, share)| -share * share.log2()).sum();
        [
            ("count", self.count as f64),
            ("min_length", some(self.shortest)),
            ("max_length", some(self.longest)),
            ("avg_length", some(self.length) / self.count as f64),
            ("entropy", if self.length == 0 { 0.0 } else { entropy }),
        ]
    }
}

impl Aggregation for StringStats {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Words, "string_stats")?;
        let format = self.format.as_deref().map_or(Ok(Format::Plain), decimal)?;
        Ok(Box::new(BoundStrings { values: Values { format, ..values } }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Strings::default();
        parts!(parts, Strings).for_each(|part| all.merge(&part));
        Ok(Partial::Strings(Box::new(all)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let all = if let Partial::Strings(all) = part { *all } else { Strings::default() };
        let format = &finishing.shape(agg).format;
        let numbers = all.numbers();
        let mut json = Map::new();
        json.insert("count".into(), all.count.into());
        json.insert("min_length".into(), Value::Null);
        json.insert("max_length".into(), Value::Null);
        if all.count > 0 {
            json.insert("min_length".into(), all.shortest.into());
            json.insert("max_length".into(), all.longest.into());
        }
        for (name, number) in &numbers[3..] {
            match number.is_finite() {
                true => put(&mut json, name, *number, format),
                false => drop(json.insert(name.to_string(), or_null(*number))),
            }
        }
        if self.distribution {
            let mut shares = Map::new();
            for (c, share) in all.shares() {
                put(&mut shares, &c.to_string(), share, format);
            }
            json.insert("distribution".into(), Value::Object(shares));
        }
        let numbers = numbers.into_iter().map(|(name, number)| (name.to_string(), number)).collect();
        Ok(Answer::metric("string_stats", json, numbers))
    }

    fn numbers(&self) -> Numbers {
        Numbers::Named(Strings::default().numbers().iter().map(|(name, _)| name.to_string()).collect())
    }
}

struct BoundStrings {
    values: Values,
}

impl Bound for BoundStrings {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment.reader)?;
        let (seen, fetched) = Default::default();
        Ok(Box::new(StringsCollector { column, seen, fetched, lease: Lease::new(segment.budget) }))
    }
}

struct StringsCollector {
    column: Column,
    /// How often each word occurs in each bucket.
    seen: NumberMap<(u32, u64), u64>,
    fetched: Fetched,
    lease: Lease,
}

impl Collector for StringsCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        self.column.fetch_distinct(block.docs, &mut self.fetched);
        for (i, &raw) in self.fetched.raws.iter().enumerate() {
            *self.seen.entry((block.owners.of(self.fetched.at(i)), raw)).or_default() += 1;
        }
        self.lease.hold(self.seen.capacity() * 26)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let places: NumberMap<u32, usize> =
            owners.iter().enumerate().map(|(place, owner)| (*owner, place)).collect();
        let wanted = self
            .seen
            .iter()
            .filter_map(|((owner, raw), times)| places.get(owner).map(|place| (*raw, *place, *times)));
        let mut wanted: Vec<(u64, usize, u64)> = wanted.collect();
        wanted.sort_unstable();
        let mut out = vec![Strings::default(); owners.len()];
        for some in wanted.chunks(1024) {
            let mut raws: Vec<u64> = some.iter().map(|(raw, ..)| *raw).collect();
            raws.dedup();
            let keys = self.column.keys(&raws)?;
            for (raw, place, times) in some {
                if let Ok(at) = raws.binary_search(raw)
                    && let Key::Text(text) = &keys[at]
                {
                    out[*place].add(text, *times);
                }
            }
        }
        let part = |all: Strings| match all.count {
            0 => Partial::Nothing,
            _ => Partial::Strings(Box::new(all)),
        };
        Ok(out.into_iter().map(part).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        let number = |part: Partial| {
            let all = if let Partial::Strings(all) = part { *all } else { Strings::default() };
            let numbers = all.numbers();
            numbers.iter().find(|(name, _)| property == Some(*name)).map_or(f64::NAN, |(_, number)| *number)
        };
        Ok(self.finish(owners)?.into_iter().map(number).collect())
    }
}
