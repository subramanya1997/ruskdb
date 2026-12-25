//! `time_series`: a bucket for each series of measurements, that is, for
//! each combination of values that the dimensions have in a document.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ruskdb_common::Result;
use ruskdb_split::SERIES_FIELD;
use serde_json::{Map, Value};
use tantivy::DocId;

use super::tally::{Codes, Counted, Tally};
use crate::aggs::answer::{Answer, Bucket, Finishing, object};
use crate::aggs::block::{BLOCK, Block, Collector, Lease, MAX_BUCKETS, NOWHERE, Subs, check_buckets};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Group, Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::Key;

/// Buckets a segment may tell of, for all that this one is in.
const MAX_TOLD: usize = 4 * MAX_BUCKETS;

/// Aggregations that look at some documents only, or decide late which
/// buckets there are. None of them can be inside of this one, or around it.
const UNFIT: &[&str] = &[
    "auto_date_histogram",
    "composite",
    "diversified_sampler",
    "rare_terms",
    "sampler",
    "variable_width_histogram",
];

pub(crate) struct TimeSeries {
    keyed: bool,
    /// How many series, the first by their id. All of them if not given.
    size: Option<usize>,
}

impl TimeSeries {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        Ok(Self { keyed: options.flag("keyed")?.unwrap_or(true), size: options.count(name, "size", 1)? })
    }
}

impl Aggregation for TimeSeries {
    fn has_buckets(&self) -> bool {
        true
    }

    fn check(&self, agg: &Agg, above: &[&Agg]) -> Result<()> {
        if above.iter().any(|agg| agg.kind == "global") {
            return Err(refused("Time series aggregations cannot be used inside global aggregation."));
        }
        above.iter().try_for_each(|agg| check_fit(agg))?;
        check_inside(&agg.subs)
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let bind = |name: &str| Source::of_field(name).bind(binding, Accepts::Anything, "time_series");
        let dimensions = binding.ctx.builder.mapper().dimensions();
        let dimensions = dimensions.map(|name| Ok((bind(&name)?, name))).collect::<Result<_>>()?;
        Ok(Box::new(BoundSeries { series: bind(SERIES_FIELD)?, dimensions, size: self.size }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let mut found = Vec::new();
        if let Partial::Keyed(keyed) = part {
            for (key, group) in keyed.buckets {
                if let Key::Many(mut told) = key
                    && !told.is_empty()
                {
                    found.push((told.remove(0), told, group));
                }
            }
        }
        if let Some(size) = self.size {
            first(&mut found, size, |(series, ..)| place(series));
        }
        found.sort_by(|(_, a, _), (_, b, _)| rank(a).cmp(&rank(b)));
        let mut found = found.into_iter().peekable();
        let mut list = Vec::new();
        while let Some((_, told, group)) = found.next() {
            // What is shown of a dimension may be the same in two series.
            let mut same = vec![group];
            while let Some((.., group)) = found.next_if(|(_, next, _)| *next == told) {
                same.push(group);
            }
            let group = if same.len() == 1 { same.remove(0) } else { Group::join(same, &agg.subs)? };
            finishing.add_buckets(1)?;
            let (json, name) = shown(&told);
            let subs = agg.subs.finish(group.subs, finishing)?;
            let mut bucket = Bucket::new(Key::Text(name.as_str().into()), group.count, subs);
            bucket.json = object([("key", Value::Object(json))]);
            bucket.name = self.keyed.then_some(name);
            list.push(bucket);
        }
        Ok(Answer::buckets("time_series", list, self.keyed))
    }
}

fn check_fit(agg: &Agg) -> Result<()> {
    if !UNFIT.contains(&agg.kind.as_str()) {
        return Ok(());
    }
    let name = if agg.kind == "composite" { &agg.kind } else { &agg.name };
    Err(refused(format!("[{name}] aggregation is incompatible with time series execution mode")))
}

fn check_inside(level: &Level) -> Result<()> {
    level.aggs.iter().try_for_each(|agg| check_fit(agg).and_then(|()| check_inside(&agg.subs)))
}

/// Leaves the first of these in the order of `place`.
fn first<T>(list: &mut Vec<T>, size: usize, place: impl Fn(&T) -> Vec<u8>) {
    if list.len() > size {
        list.sort_by_cached_key(place);
        list.truncate(size);
    }
}

/// What the id of a series stands for. As text, ids have another order.
fn place(series: &Key) -> Vec<u8> {
    match series {
        Key::Text(id) => URL_SAFE_NO_PAD.decode(id.as_bytes()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Series with fewer dimensions are first, then those with shorter names and
/// values.
fn rank(told: &[Key]) -> (usize, Vec<(usize, &Key)>) {
    let length = |key: &Key| if let Key::Text(text) = key { text.len() } else { 0 };
    (told.len(), told.iter().map(|key| (length(key), key)).collect())
}

/// Names and values that take turns, as JSON and as text.
fn shown(told: &[Key]) -> (Map<String, Value>, String) {
    let (mut json, mut text) = (Map::new(), String::from("{"));
    for pair in told.chunks_exact(2) {
        let Key::Text(name) = &pair[0] else { continue };
        let value = pair[1].to_json();
        if text.len() > 1 {
            text.push_str(", ");
        }
        text.push_str(name);
        text.push('=');
        match &value {
            Value::String(value) => text.push_str(value),
            value => text.push_str(&value.to_string()),
        }
        json.insert(name.to_string(), value);
    }
    text.push('}');
    (json, text)
}

struct BoundSeries {
    series: Values,
    dimensions: Vec<(Values, String)>,
    size: Option<usize>,
}

impl Bound for BoundSeries {
    fn shape(&self) -> Shape {
        self.series.shape()
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let series = self.series.open(segment.reader)?;
        let codes = series.codes().unwrap_or(0);
        let mut lease = Lease::new(segment.budget);
        lease.hold(4 * codes as usize)?;
        let mut dimensions = Vec::new();
        for (values, name) in &self.dimensions {
            let column = values.open(segment.reader)?;
            if !column.is_empty() {
                dimensions.push((column, name.clone()));
            }
        }
        Ok(Box::new(SeriesCollector {
            tally: Tally::new(codes.max(1), subs, segment.budget),
            examples: vec![NOWHERE; codes as usize],
            series,
            dimensions,
            size: self.size,
            fetched: Fetched::default(),
            lease,
        }))
    }
}

struct SeriesCollector {
    series: Column,
    dimensions: Vec<(Column, String)>,
    tally: Tally,
    /// A document of each series, by its code: all have the same dimensions.
    examples: Vec<DocId>,
    size: Option<usize>,
    fetched: Fetched,
    lease: Lease,
}

impl Collector for SeriesCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.series.is_empty() {
            return Ok(());
        }
        self.series.fetch(block.docs, &mut self.fetched);
        for (i, &code) in self.fetched.raws.iter().enumerate() {
            self.examples[code as usize] = block.docs[self.fetched.at(i)];
        }
        self.tally.collect(block, &self.fetched, Codes::All, Some)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut wanted = self.tally.counted(owners);
        let mut codes = codes_of(&wanted);
        let mut series = self.series.keys(&codes)?;
        if let Some(size) = self.size {
            for buckets in &mut wanted {
                first(buckets, size, |bucket| {
                    codes.binary_search(&bucket.code).map_or_else(|_| Vec::new(), |at| place(&series[at]))
                });
            }
            codes = codes_of(&wanted);
            series = self.series.keys(&codes)?;
        }
        let told = wanted.iter().map(Vec::len).sum();
        if told > MAX_TOLD {
            check_buckets(told)?;
        }
        let keys = self.keys(&codes, series)?;
        wanted.iter_mut().for_each(|buckets| buckets.sort_unstable_by_key(|bucket| bucket.code));
        let groups = self.tally.groups(&wanted)?;
        let part = |(buckets, groups): (Vec<Counted>, Vec<Group>)| {
            if buckets.is_empty() {
                return Partial::Nothing;
            }
            let keys = buckets
                .iter()
                .map(|bucket| Key::Many(keys[codes.binary_search(&bucket.code).unwrap_or_default()].clone()));
            Partial::Keyed(Box::new(Keyed { buckets: keys.zip(groups).collect(), ..Keyed::default() }))
        };
        Ok(wanted.into_iter().zip(groups).map(part).collect())
    }
}

/// The codes of all these buckets in ascending order.
fn codes_of(buckets: &[Vec<Counted>]) -> Vec<u64> {
    let mut codes: Vec<u64> = buckets.iter().flatten().map(|bucket| bucket.code).collect();
    codes.sort_unstable();
    codes.dedup();
    codes
}

impl SeriesCollector {
    /// The id of each of these series, followed by the names and values of
    /// its dimensions. Of several values it is the least.
    fn keys(&mut self, codes: &[u64], series: Vec<Key>) -> Result<Vec<Vec<Key>>> {
        let mut keys: Vec<Vec<Key>> = series.into_iter().map(|series| vec![series]).collect();
        let mut examples: Vec<(DocId, usize)> =
            codes.iter().enumerate().map(|(at, &code)| (self.examples[code as usize], at)).collect();
        examples.sort_unstable();
        let docs: Vec<DocId> = examples.iter().map(|(doc, _)| *doc).collect();
        for (column, name) in &self.dimensions {
            let mut found = Vec::new();
            for (docs, examples) in docs.chunks(BLOCK).zip(examples.chunks(BLOCK)) {
                column.fetch_sorted(docs, &mut self.fetched);
                let mut last = None;
                for (i, &raw) in self.fetched.raws.iter().enumerate() {
                    let at = Some(self.fetched.at(i));
                    if last != at {
                        found.push((raw, examples[self.fetched.at(i)].1));
                        last = at;
                    }
                }
            }
            found.sort_unstable();
            let raws: Vec<u64> = found.iter().map(|(raw, _)| *raw).collect();
            let mut bytes = 0;
            for (value, (_, at)) in column.keys(&raws)?.into_iter().zip(found) {
                bytes += 2 * size_of::<Key>() + name.len();
                bytes += if let Key::Text(text) = &value { text.len() } else { 0 };
                keys[at].extend([Key::Text(name.as_str().into()), value]);
            }
            self.lease.more(bytes)?;
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Key {
        Key::Text(text.into())
    }

    #[test]
    fn series_are_told_by_their_dimensions() {
        let mut told = [
            vec![text("pod"), text("web"), text("zone"), Key::Long(2)],
            vec![text("pod"), text("db")],
            vec![text("pod"), text("web"), text("zone"), Key::Long(-1)],
            vec![text("pod"), text("api")],
            vec![],
        ];
        told.sort_by(|a, b| rank(a).cmp(&rank(b)));
        let names: Vec<String> = told.iter().map(|told| shown(told).1).collect();
        assert_eq!(names, ["{}", "{pod=db}", "{pod=api}", "{pod=web, zone=-1}", "{pod=web, zone=2}"]);
        assert_eq!(Value::Object(shown(&told[3]).0), serde_json::json!({ "pod": "web", "zone": -1 }));
    }

    #[test]
    fn the_first_series_go_by_what_their_ids_stand_for() {
        let mut ids = ["-A", "0A", "aA", "AA", "_A"].map(text).to_vec();
        first(&mut ids, 4, place);
        assert_eq!(ids, ["AA", "aA", "0A", "-A"].map(text));
    }
}
