//! `composite`: all combinations of the values of several sources, page by
//! page in the order of their keys.

use std::cmp::Ordering;

use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value};
use tantivy::DocId;

use super::grid::{self, Gridded};
use super::histogram::{Coder, Steps};
use super::multi::none_of;
use super::tuple::{Missing, Part, Tuples, key_json, unify_parts};
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, Lease, NOWHERE, Subs, check_buckets};
use crate::aggs::options::{Options, no_number, not_yet, refused, token, unparsable};
use crate::aggs::partial::{Group, Keyed, Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, value_type};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Format, Held, Key, NumberMap, Real};

pub(crate) struct Composite {
    sources: Vec<Sorted>,
    size: usize,
    /// The key the last page ended with, by source.
    after: Option<Vec<Value>>,
}

/// One of the sources.
struct Sorted {
    name: String,
    source: Source,
    /// `None` for a bucket for each value, or cell.
    steps: Option<Steps>,
    cells: Option<grid::Asked>,
    descending: bool,
    missing: Option<Missing>,
}

impl Sorted {
    fn parse(value: &Value) -> Result<Self> {
        let only = |value: &Value| -> Result<(String, Value)> {
            let Value::Object(map) = value else {
                let found = token(value);
                return Err(unparsable(format!(
                    "Failed to parse object: expecting token of type [START_OBJECT] but found [{found}]"
                )));
            };
            let mut entries = map.iter();
            match (entries.next(), entries.next()) {
                (Some((key, value)), None) => Ok((key.clone(), value.clone())),
                (None, _) => Err(unparsable(
                    "Failed to parse object: expecting token of type [FIELD_NAME] but found [END_OBJECT]",
                )),
                _ => Err(unparsable("Each composite source has one name, and one type")),
            }
        };
        let (name, source) = only(value)?;
        let (kind, options) = only(&source)?;
        let options = Options::of(&kind, &options)?;
        let steps = match kind.as_str() {
            "terms" => None,
            "histogram" => {
                let interval = options.number("interval")?.ok_or_else(|| refused("Required [interval]"))?;
                if interval.is_nan() || interval <= 0.0 {
                    let reason = "[interval] must be greater than 0 for [histogram] source";
                    return Err(options.failed("interval", refused(reason)));
                }
                Some(Steps::Numbers { interval, offset: 0.0 })
            }
            "date_histogram" => Some(Steps::of_dates(&options, options.text("time_zone")?)?),
            "geotile_grid" => None,
            other => return Err(unparsable(format!("invalid source type: {other}"))),
        };
        let cells = (kind == "geotile_grid").then(|| grid::Asked::parse(&kind, &options)).transpose()?;
        if cells.is_some() && options.get("script").is_some() {
            return Err(not_yet("[script] of [geotile_grid] in a composite aggregation"));
        }
        let dates = kind == "date_histogram";
        let text = |key| Ok::<_, Error>(options.text(key)?.map(str::to_owned));
        let source = Source {
            field: text("field")?,
            script: options.script("script")?,
            missing: None,
            format: if dates { text("format")? } else { None },
            zone: if dates { text("time_zone")? } else { None },
            kind: value_type(&options)?,
        };
        let source = source.given()?;
        let descending = match options.text("order")?.map(str::to_lowercase).as_deref() {
            None | Some("asc") => false,
            Some("desc") => true,
            Some(other) => {
                return Err(options.failed("order", none_of("order", other, &["asc", "desc"])));
            }
        };
        let place = match options.text("missing_order")?.map(str::to_lowercase).as_deref() {
            None | Some("default") => None,
            Some("first") => Some(Missing::First),
            Some("last") => Some(Missing::Last),
            Some(other) => {
                let cause = none_of("missing order", other, &["first", "last", "default"]);
                return Err(options.failed("missing_order", cause));
            }
        };
        let missing = match (options.flag("missing_bucket")?.unwrap_or(false), place) {
            (false, Some(_)) => {
                return Err(refused("missingOrder can only be set if missingBucket is true"));
            }
            (false, None) => None,
            (true, None) if descending => Some(Missing::Last),
            (true, place) => Some(place.unwrap_or(Missing::First)),
        };
        options.done()?;
        Ok(Self { name, source, steps, cells, descending, missing })
    }

    fn bind(&self, binding: &Binding<'_>) -> Result<Values> {
        let (accepts, agg) = match self.steps {
            None if self.cells.is_some() => (Accepts::Points, "geotile_grid"),
            None => (Accepts::Anything, "terms"),
            Some(Steps::Numbers { .. }) => (Accepts::Numbers, "histogram"),
            Some(Steps::Dates(_)) => (Accepts::Dates, "date_histogram"),
        };
        let mut values = self.source.bind(binding, accepts, agg)?;
        if let (Some(Steps::Numbers { .. }), Format::Boolean) = (&self.steps, &values.format) {
            return Err(refused(match &self.source.field {
                Some(name) => {
                    format!("Field [{name}] of type [boolean] is not supported for aggregation [{agg}]")
                }
                None => format!("Script yielding [boolean] is not supported for aggregation [{agg}]"),
            }));
        }
        // Dates are numbers unless a format is asked for.
        let plain = match (&self.steps, &values.format) {
            (Some(Steps::Numbers { .. }), Format::Date(_)) => false,
            (Some(Steps::Dates(_)), Format::Date(_)) => self.source.format.is_none(),
            (_, Format::Boolean) => false,
            _ => true,
        };
        if plain {
            values.format = Format::Plain;
        }
        Ok(values)
    }

    /// The key that `after` has for this source.
    fn after(&self, value: &Value, values: &Values) -> Result<Key> {
        if value.is_null() {
            return match self.missing {
                Some(_) => Ok(Key::Missing),
                None => Err(refused(format!(
                    "Invalid value for [after.{}], expected comparable, got [null]",
                    self.name
                ))),
            };
        }
        if let Some(cells) = &self.cells {
            return cells.place(&java_text(value), self.descending);
        }
        let date = match (&values.format, value) {
            (Format::Date(_), Value::String(_)) => {
                Some(crate::aggs::source::parse_number(value, &values.format)?)
            }
            _ => None,
        };
        let real = || match value {
            Value::Number(number) => number.as_f64().ok_or_else(|| no_number(value)),
            Value::String(text) => text.trim().parse().map_err(|_| no_number(value)),
            _ => Err(no_number(value)),
        };
        let key = match (values.held, &self.steps) {
            (_, Some(Steps::Numbers { .. })) => Key::Double(Real::new(date.map_or_else(real, Ok)?)),
            (Held::Word, _) => match value {
                Value::String(text) => Key::Text(text.as_str().into()),
                other => {
                    let found = match other {
                        Value::Bool(_) => "Boolean",
                        Value::Number(number) if number.is_f64() => "Double",
                        Value::Number(_) => "Integer",
                        _ => token(other),
                    };
                    return Err(refused(format!("invalid value, expected string, got {found}")));
                }
            },
            (Held::Address, _) => {
                let text = ruskdb_common::java_text(value);
                let address = ruskdb_split::parse_ip(&text)
                    .ok_or_else(|| refused(format!("'{text}' is not an IP string literal.")))?;
                Key::Address(address.into())
            }
            _ if matches!(values.format, Format::Boolean) => {
                Key::Long(crate::aggs::source::parse_number(value, &Format::Boolean)? as i64)
            }
            // Zero has two sides, and a bucket for each.
            (Held::Double, _) => Key::Double(Real::exact(real()?)),
            (Held::Unsigned, _) => Key::Unsigned(match value {
                Value::Number(number) => number.as_u64().unwrap_or(real()?.max(0.0) as u64),
                Value::String(text) => text.trim().parse().map_err(|_| no_number(value))?,
                _ => return Err(no_number(value)),
            }),
            (Held::Long | Held::Boolean | Held::Date | Held::OldDate | Held::DateNanos, _) => {
                Key::Long(match (date, value) {
                    (Some(millis), _) => millis as i64,
                    (None, Value::Number(number)) => number.as_i64().unwrap_or(real()? as i64),
                    (None, Value::String(text)) => text.trim().parse().map_err(|_| no_number(value))?,
                    _ => return Err(no_number(value)),
                })
            }
        };
        Ok(key)
    }

    fn compare(&self, a: &Key, b: &Key) -> Ordering {
        let missing = |key: &Key| *key == Key::Missing;
        match (missing(a), missing(b)) {
            (true, true) => Ordering::Equal,
            (true, false) if self.missing == Some(Missing::Last) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, true) => self.compare(b, a).reverse(),
            (false, false) if self.descending => b.cmp(a),
            (false, false) => a.cmp(b),
        }
    }

    /// How a key is written. What cannot be read again would not do to go on
    /// from there.
    fn show(&self, key: Key, shape: &Shape) -> Result<Value> {
        if let (Some(asked), Key::Unsigned(number)) = (&self.cells, &key) {
            return Ok(asked.cells.name(*number).into());
        }
        let key = match &self.steps {
            Some(steps) => steps.start(key),
            None => key,
        };
        let key = match (&shape.format, key.number()) {
            (Format::Date(_), Some(millis)) => Key::Long(millis as i64),
            _ => key,
        };
        if let (Format::Boolean, Key::Long(number @ (..=-1 | 2..))) = (&shape.format, &key) {
            let reason = format!("Format [boolean] created output it couldn't parse for value [{number}]");
            return Err(refused(reason));
        }
        if let (Format::Date(date), Key::Long(millis)) = (&shape.format, &key) {
            let read = date.format.parse(&date.write(*millis), date.zone.as_ref());
            if !read.is_ok_and(|nanos| nanos == i128::from(*millis) * 1_000_000) {
                let pattern = self.source.format.as_deref().unwrap_or("default");
                return Err(refused(format!(
                    "Format [{pattern}] created output it couldn't parse for value [{millis}]"
                )));
            }
        }
        Ok(key_json(&key, &shape.format))
    }
}

impl Composite {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let failed = |e| options.failed("sources", e);
        let sources: Vec<Sorted> = match options.get("sources") {
            None => return Err(options.lacks("sources")),
            Some(Value::Array(list)) => {
                list.iter().map(Sorted::parse).collect::<Result<_>>().map_err(failed)?
            }
            Some(one) => vec![Sorted::parse(one).map_err(failed)?],
        };
        if sources.is_empty() {
            return Err(failed(options.unfit(refused("Composite [sources] cannot be null or empty"))));
        }
        let mut names: Vec<&str> = sources.iter().map(|source| source.name.as_str()).collect();
        names.sort_unstable();
        if let Some(twice) = names.windows(2).find(|pair| pair[0] == pair[1]) {
            let reason = format!("Composite source names must be unique, found duplicates: [{}]", twice[0]);
            return Err(failed(options.unfit(refused(reason))));
        }
        let size = options.count(name, "size", 1)?.unwrap_or(10);
        check_buckets(size)?;
        let after = match options.object("after")? {
            None => None,
            Some(after) => {
                let after = after.all();
                let value = |source: &Sorted| {
                    after
                        .get(&source.name)
                        .cloned()
                        .ok_or_else(|| refused(format!("Missing value for [after.{}]", source.name)))
                };
                let values = sources.iter().map(value).collect::<Result<Vec<_>>>()?;
                if after.len() != sources.len() {
                    return Err(refused(format!(
                        "[after] has {} value(s) but [sources] has {}",
                        after.len(),
                        sources.len()
                    )));
                }
                Some(values)
            }
        };
        Ok(Self { sources, size, after })
    }

    fn compare(&self, a: &Key, b: &Key) -> Ordering {
        let (Key::Many(a), Key::Many(b)) = (a, b) else { return Ordering::Equal };
        let pairs = self.sources.iter().zip(a.iter().zip(b));
        pairs
            .map(|(source, (a, b))| source.compare(a, b))
            .find(|order| order.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

impl Aggregation for Composite {
    fn fields(&self) -> usize {
        self.sources.len()
    }

    fn has_buckets(&self) -> bool {
        true
    }

    fn check(&self, _: &Agg, above: &[&Agg]) -> Result<()> {
        // It goes through all documents just once.
        match above.iter().rev().find(|agg| !matches!(agg.kind.as_str(), "filter" | "nested")) {
            None => Ok(()),
            Some(agg) => Err(refused(format!(
                "[composite] aggregation cannot be used with a parent aggregation of type: [{}]",
                agg.kind
            ))),
        }
    }

    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let fields = self.sources.iter().map(|source| source.bind(binding)).collect::<Result<Vec<_>>>()?;
        let after = match &self.after {
            None => None,
            Some(after) => {
                let mut keys = Vec::with_capacity(after.len());
                for (at, ((source, value), values)) in self.sources.iter().zip(after).zip(&fields).enumerate()
                {
                    let is_date = matches!(values.format, Format::Date(_));
                    let key = source.after(value, values).map_err(|e| match value.is_null() || is_date {
                        true => e,
                        false => incompatible(&agg.name, at, e),
                    })?;
                    keys.push(key);
                }
                Some(keys)
            }
        };
        let bound = |(source, values): (&Sorted, Values)| {
            Ok(BoundSource {
                values,
                steps: source.steps.clone(),
                cells: source.cells.as_ref().map(grid::Asked::bind).transpose()?,
                descending: source.descending,
                missing: source.missing,
            })
        };
        let sources = self.sources.iter().zip(fields).map(bound).collect::<Result<_>>()?;
        Ok(Box::new(BoundComposite { sources, size: self.size, after }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        unify_parts(&mut parts);
        let mut all: Vec<(Key, Group)> = parts!(parts, Keyed).flat_map(|keyed| keyed.buckets).collect();
        // Finds the runs that are in order already.
        all.sort_by(|a, b| self.compare(&a.0, &b.0));
        let mut all = all.into_iter().peekable();
        let mut buckets = Vec::with_capacity(self.size.min(all.len()));
        while buckets.len() < self.size
            && let Some((key, group)) = all.next()
        {
            let mut same = vec![group];
            while let Some((_, group)) = all.next_if(|next| next.0 == key) {
                same.push(group);
            }
            let group = if same.len() == 1 { same.remove(0) } else { Group::join(same, subs)? };
            buckets.push((key, group));
        }
        Ok(Partial::Keyed(Box::new(Keyed { buckets, ..Keyed::default() })))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let mut buckets = if let Partial::Keyed(keyed) = part { keyed.buckets } else { Vec::new() };
        buckets.truncate(self.size);
        finishing.add_buckets(buckets.len())?;
        let mut list = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            let mut shown = Map::new();
            if let Key::Many(keys) = &key {
                for ((source, key), shape) in self.sources.iter().zip(keys).zip(&shape.parts) {
                    shown.insert(source.name.clone(), source.show(key.clone(), shape)?);
                }
            }
            let mut bucket = Bucket::new(key, group.count, agg.subs.finish(group.subs, finishing)?);
            bucket.json.insert("key".into(), shown.into());
            list.push(bucket);
        }
        let last = list.last().and_then(|bucket| bucket.json.get("key").cloned());
        let mut answer = Answer::buckets("composite", list, false);
        answer.json.extend(last.map(|key| ("after_key".to_string(), key)));
        Ok(answer)
    }
}

/// The error for a value of `after` its source cannot have.
fn incompatible(name: &str, at: usize, error: Error) -> Error {
    let why = match &error {
        Error::Problem(problem) => problem.reason.clone(),
        other => other.to_string(),
    };
    let what = format!("incompatible value in the position {at}: {why}");
    let cause = Problem::bad("illegal_argument_exception", what.clone());
    let reason = format!("Cannot set after key in the composite aggregation [{name}] - {what}");
    Problem::bad("parse_exception", reason).because(cause).into()
}

struct BoundSource {
    values: Values,
    steps: Option<Steps>,
    cells: Option<Gridded>,
    descending: bool,
    missing: Option<Missing>,
}

struct BoundComposite {
    sources: Vec<BoundSource>,
    size: usize,
    after: Option<Vec<Key>>,
}

impl Bound for BoundComposite {
    fn shape(&self) -> Shape {
        Shape::of_parts(self.sources.iter().map(|source| source.values.shape()).collect())
    }

    fn collector(&self, segment: &Segment<'_>, mut subs: Subs) -> Result<Box<dyn Collector>> {
        let part = |source: &BoundSource| -> Result<Part> {
            let column = match source.cells {
                Some(cells) => cells.inside(&source.values, segment)?,
                None => source.values.open(segment)?,
            };
            let part = match &source.steps {
                None => Part::values(column),
                Some(steps) => {
                    let coder = Coder::new(steps, &column);
                    Part::steps(column, coder)
                }
            };
            Ok(part.ordered(source.descending, source.missing))
        };
        let parts = self.sources.iter().map(part).collect::<Result<_>>()?;
        let tuples = Tuples::new(parts, segment.reader.max_doc(), segment.budget)?;
        let from = match &self.after {
            None => Some(0),
            Some(after) => tuples.after(after)?,
        };
        if !subs.is_empty() && tuples.width > self.size as u64 {
            subs.defer(segment.budget);
        }
        Ok(Box::new(CompositeCollector {
            end: if from.is_some() { tuples.width } else { 0 },
            from: from.unwrap_or(0),
            tuples,
            size: self.size,
            subs,
            known: NumberMap::default(),
            counts: Vec::new(),
            numbers: Vec::new(),
            lease: Lease::new(segment.budget),
        }))
    }
}

/// Counts the first combinations there are. There is just one bucket it can
/// be in.
struct CompositeCollector {
    tuples: Tuples,
    /// Codes before this one were on earlier pages.
    from: u64,
    /// Codes from this one on are not among the first.
    end: u64,
    size: usize,
    subs: Subs,
    /// The number of each code. Once given out, it is never used for another.
    known: NumberMap<u64, u32>,
    counts: Vec<u64>,
    numbers: Vec<u32>,
    lease: Lease,
}

impl CompositeCollector {
    /// Forgets the codes that are not among the first.
    fn shrink(&mut self) {
        let mut codes: Vec<u64> = self.known.keys().copied().collect();
        if codes.len() > self.size {
            let (_, first_out, _) = codes.select_nth_unstable(self.size);
            self.end = *first_out;
            self.known.retain(|code, _| *code < self.end);
        }
    }
}

impl Collector for CompositeCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.from >= self.end {
            return Ok(());
        }
        let docs: &[DocId] = block.docs;
        let fetched = self.tuples.fetch(docs)?;
        self.numbers.clear();
        let (mut last, mut number) = (u64::MAX, NOWHERE);
        for (i, &code) in fetched.raws.iter().enumerate() {
            if code < self.from || code >= self.end {
                self.numbers.push(NOWHERE);
                continue;
            }
            // Neighbours are often in the same bucket.
            if code != last || number == NOWHERE {
                let next = self.counts.len() as u32;
                number = *self.known.entry(code).or_insert(next);
                if number == next {
                    self.counts.push(0);
                }
                last = code;
            }
            self.counts[number as usize] += block.weight(fetched.at(i));
            self.numbers.push(number);
        }
        let at = (!fetched.aligned).then_some(&fetched.at[..]);
        self.subs.pass(block, at, &self.numbers, self.counts.len() as u32)?;
        if self.known.len() > 2 * self.size + 1024 {
            self.shrink();
        }
        self.lease.hold(32 * self.known.capacity() + 8 * self.counts.capacity())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        self.shrink();
        let mut found: Vec<(u64, u32)> = self.known.iter().map(|(code, number)| (*code, *number)).collect();
        found.sort_unstable();
        let (codes, numbers): (Vec<u64>, Vec<u32>) = found.into_iter().unzip();
        let keys = self.tuples.keys(&codes)?.into_iter().map(Key::Many);
        let groups = self.subs.finish(&numbers)?.into_iter().zip(&numbers);
        let groups = groups.map(|(subs, number)| Group { count: self.counts[*number as usize], subs });
        let buckets: Vec<(Key, Group)> = keys.zip(groups).collect();
        let part = match buckets.is_empty() {
            true => Partial::Nothing,
            false => Partial::Keyed(Box::new(Keyed { buckets, ..Keyed::default() })),
        };
        let mut parts = vec![part];
        parts.resize_with(owners.len(), || Partial::Nothing);
        Ok(parts)
    }
}
