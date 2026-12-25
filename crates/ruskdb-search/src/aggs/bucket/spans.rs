//! `histogram` and `date_histogram` over fields whose values are ranges. A
//! document is in every bucket that one of its ranges touches, but only once.

use ruskdb_common::Result;
use ruskdb_split::{Reading, Span};
use tantivy::columnar::MonotonicallyMappableToU64;

use super::histogram::{Limits, Steps};
use super::tally::{Codes, Tally};
use crate::aggs::block::{Block, Collector, MAX_BUCKETS, Subs, check_buckets};
use crate::aggs::column::Fetched;
use crate::aggs::options::refused;
use crate::aggs::partial::Partial;
use crate::aggs::source::{Shape, Values};
use crate::aggs::tree::{Bound, Segment};
use crate::aggs::value::{Key, Real};
use crate::leaf::err;
use crate::query::ranges::SpanColumns;

/// Buckets of a segment up to which they are listed.
const LISTED: usize = 1 << 14;
/// Buckets passed on at once.
const BATCH: usize = 1 << 16;
/// How often the documents of a segment may be put into a bucket. A single
/// one with a long range can be in very many.
const MAX_PLACES: u64 = 1 << 30;

pub(super) struct BoundSpans {
    pub values: Values,
    /// How the ends of the ranges are read.
    pub ends: Reading,
    pub how: Steps,
    pub extended: Limits,
    /// Buckets before the one that the least is in, or after that of the
    /// greatest, are left out.
    pub hard: Limits,
}

impl Bound for BoundSpans {
    fn shape(&self) -> Shape {
        Shape { limits: self.extended, ..self.values.shape() }
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let name = self.values.column.as_deref().unwrap_or_default();
        let columns = SpanColumns::open(segment.reader, name).map_err(err)?;
        let limits = [self.hard.min, self.hard.max].map(|limit| limit.map(|limit| self.how.key(limit)));
        let mut buckets =
            Buckets { how: self.how.clone(), ends: self.ends.clone(), limits, listed: None, places: 0 };
        if let Some(columns) = &columns {
            buckets.list(columns.reach());
        }
        let width = buckets.listed.as_ref().map_or(u64::MAX, |listed| listed.len() as u64);
        Ok(Box::new(SpanCollector {
            tally: Tally::new(width, subs, segment.budget),
            columns,
            buckets,
            spans: Vec::new(),
            fetched: Fetched::default(),
        }))
    }
}

/// The buckets of ranges in a segment.
struct Buckets {
    how: Steps,
    ends: Reading,
    limits: [Option<Key>; 2],
    /// All there can be, if they are few. Then their codes are their places
    /// here, otherwise what [`code_of`] gives.
    listed: Option<Vec<Key>>,
    places: u64,
}

fn code_of(key: &Key) -> u64 {
    match key {
        Key::Double(step) => step.0,
        Key::Long(start) => start.to_u64(),
        _ => 0,
    }
}

impl Buckets {
    /// The first and the last one that a range touches, if there is any
    /// within the limits.
    fn touched(&self, span: Span) -> Option<(Key, Key)> {
        let [first, last] = [span.from, span.to].map(|place| self.how.key(self.ends.number_at(place)));
        let [least, greatest] = &self.limits;
        let first = least.as_ref().map_or(first.clone(), |least| first.max(least.clone()));
        let last = greatest.as_ref().map_or(last.clone(), |greatest| last.min(greatest.clone()));
        (first <= last).then_some((first, last))
    }

    /// Runs `with` on the buckets from one to another, of which there may be
    /// no more than an answer can have.
    fn walk(&self, first: Key, last: &Key, mut with: impl FnMut(&Key)) -> Result<()> {
        if let (Key::Double(first), Key::Double(last)) = (&first, last)
            && first != last
        {
            // Far from zero, one step more may be no step at all.
            let steps = last.get() - first.get();
            let few = steps < MAX_BUCKETS as f64 && first.get() + 1.0 > first.get();
            check_buckets(if few { steps as usize + 1 } else { usize::MAX })?;
        }
        let mut count = 0;
        let mut next = Some(first).filter(|first| first <= last);
        while let Some(key) = next {
            count += 1;
            check_buckets(count)?;
            with(&key);
            let after = self.how.after(&key);
            next = (after > key && after <= *last).then_some(after);
        }
        Ok(())
    }

    fn list(&mut self, reach: Span) {
        let mut listed = Vec::new();
        if let Some((first, last)) = self.touched(reach) {
            let listing = self.walk(first, &last, |key| {
                if listed.len() <= LISTED {
                    listed.push(key.clone());
                }
            });
            if listing.is_err() || listed.len() > LISTED {
                return;
            }
        }
        self.listed = Some(listed);
    }

    /// Adds the codes of all buckets that one of these ranges touches. The
    /// ranges come in the order of where they begin.
    fn codes(&mut self, spans: &[Span], codes: &mut Vec<u64>) -> Result<()> {
        let before = codes.len();
        // The last bucket there is so far.
        let mut done: Option<Key> = None;
        for span in spans {
            let Some((first, last)) = self.touched(*span) else { continue };
            if done.as_ref().is_some_and(|done| last <= *done) {
                continue;
            }
            if let Some(listed) = &self.listed {
                let from = match &done {
                    Some(done) if *done >= first => listed.partition_point(|key| key <= done),
                    _ => listed.partition_point(|key| *key < first),
                };
                let to = listed.partition_point(|key| *key <= last);
                codes.extend(from as u64..to as u64);
            } else {
                let first = match &done {
                    Some(done) if *done >= first => self.how.after(done),
                    _ => first,
                };
                self.walk(first, &last, |key| codes.push(code_of(key)))?;
            }
            done = Some(last);
        }
        self.places += (codes.len() - before) as u64;
        if self.places > MAX_PLACES {
            return Err(refused(
                "the ranges of the documents are in too many buckets, use a larger interval or [hard_bounds]",
            ));
        }
        Ok(())
    }

    fn key(&self, code: u64) -> Key {
        match (&self.listed, &self.how) {
            (Some(listed), _) => listed[code as usize].clone(),
            (None, Steps::Numbers { .. }) => Key::Double(Real(code)),
            (None, Steps::Dates(_)) => Key::Long(i64::from_u64(code)),
        }
    }
}

struct SpanCollector {
    tally: Tally,
    /// `None` if no document of the segment has a range.
    columns: Option<SpanColumns>,
    buckets: Buckets,
    spans: Vec<Span>,
    /// The codes of the buckets of a block in place of its values.
    fetched: Fetched,
}

impl SpanCollector {
    fn pass(&mut self, block: &Block<'_>) -> Result<()> {
        self.tally.collect(block, &self.fetched, Codes::All, Some)?;
        self.fetched.raws.clear();
        self.fetched.at.clear();
        Ok(())
    }
}

impl Collector for SpanCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        for (at, doc) in block.docs.iter().enumerate() {
            let Some(columns) = &self.columns else { return Ok(()) };
            columns.read(*doc, &mut self.spans);
            self.buckets.codes(&self.spans, &mut self.fetched.raws)?;
            self.fetched.at.resize(self.fetched.raws.len(), at as u32);
            if self.fetched.raws.len() >= BATCH {
                self.pass(block)?;
            }
        }
        if self.fetched.raws.is_empty() { Ok(()) } else { self.pass(block) }
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let wanted = self.tally.counted(owners);
        self.tally.keyed(wanted, |code| self.buckets.key(code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruskdb_common::{FieldType, Kind};
    use ruskdb_dates::{DateFormat, Interval, Rounding, TimeZone};

    fn buckets(how: Steps, limits: [Option<f64>; 2]) -> Buckets {
        let limits = limits.map(|limit| limit.map(|limit| how.key(limit)));
        let ends = Reading {
            kind: Kind::Long,
            field_type: FieldType::Long,
            coerce: true,
            scaling_factor: 1.0,
            format: DateFormat::parse_pattern("epoch_millis").unwrap(),
            date_unit: None,
            nanos_per_count: 1,
            lenient: false,
            ends: None,
            points: Default::default(),
            turns_left: false,
        };
        Buckets { how, ends, limits, listed: None, places: 0 }
    }

    fn tens() -> Steps {
        Steps::Numbers { interval: 10.0, offset: 0.0 }
    }

    /// The buckets of ranges, with those of a segment listed and not.
    fn both(how: Steps, limits: [Option<f64>; 2], spans: &[(i128, i128)]) -> Vec<f64> {
        let mut spans: Vec<Span> = spans.iter().map(|&(from, to)| Span { from, to }).collect();
        spans.sort_unstable();
        let reach = Span {
            from: spans.iter().map(|span| span.from).min().unwrap(),
            to: spans.iter().map(|span| span.to).max().unwrap(),
        };
        let found = [false, true].map(|list| {
            let mut buckets = buckets(how.clone(), limits);
            if list {
                buckets.list(reach);
                assert!(buckets.listed.is_some());
            }
            let mut codes = Vec::new();
            buckets.codes(&spans, &mut codes).unwrap();
            codes.iter().map(|code| buckets.key(*code).number().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(found[0], found[1]);
        found[1].clone()
    }

    #[test]
    fn a_document_is_in_each_bucket_once() {
        let all = [None, None];
        assert_eq!(both(tens(), all, &[(1, 15), (12, 25)]), [0.0, 1.0, 2.0]);
        assert_eq!(both(tens(), all, &[(1, 95), (12, 25), (30, 101)]).len(), 11);
        assert_eq!(both(tens(), all, &[(-1, 0), (40, 40)]), [-1.0, 0.0, 4.0]);
        assert_eq!(both(tens(), [Some(17.0), Some(40.0)], &[(1, 25), (41, 95)]), [1.0, 2.0, 4.0]);
        assert!(both(tens(), [Some(50.0), None], &[(1, 25), (3, 49)]).is_empty());
    }

    #[test]
    fn dates_are_in_the_days_they_touch() {
        const DAY: i128 = 86_400_000;
        let zone = TimeZone::parse("UTC").unwrap();
        let days = Steps::Dates(Rounding::new(Interval::calendar("day").unwrap(), zone, 0).unwrap());
        let found = both(days, [None, None], &[(DAY - 1, 2 * DAY), (3 * DAY, 4 * DAY - 1)]);
        assert_eq!(found, [0, 1, 2, 3].map(|day| (day * DAY) as f64));
    }

    #[test]
    fn ranges_without_an_end_are_refused_unless_there_are_bounds() {
        let open = [Span { from: i64::MIN.into(), to: i64::MAX.into() }];
        let tiny = Steps::Numbers { interval: 1e-300, offset: 0.0 };
        for how in [tens(), tiny] {
            let mut open_ended = buckets(how, [None, None]);
            open_ended.list(open[0]);
            assert!(open_ended.listed.is_none());
            assert!(open_ended.codes(&open, &mut Vec::new()).is_err());
        }
        assert_eq!(both(tens(), [Some(0.0), Some(29.0)], &[(i64::MIN.into(), i64::MAX.into())]).len(), 3);
    }

    #[test]
    fn work_is_bounded() {
        let mut few = buckets(tens(), [None, None]);
        few.places = MAX_PLACES;
        assert!(few.codes(&[Span { from: 1, to: 2 }], &mut Vec::new()).is_err());
    }
}
