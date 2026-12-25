//! `auto_date_histogram`: buckets that follow each other at the shortest
//! intervals that do not make too many of them.

use ruskdb_common::Result;
use ruskdb_dates::{Interval, Rounding};

use super::histogram::{Coder, Steps};
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, Lease, MAX_BUCKETS, NOWHERE, Subs, check_buckets_of};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::metric::grow;
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Group, Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, time_zone};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Key, NumberMap};

/// Lengths of time, each with its sign, about how many milliseconds it has,
/// and how many of them a bucket may take.
const UNITS: &[(&str, &str, i64, &[usize])] = &[
    ("second", "s", 1000, &[1, 5, 10, 30]),
    ("minute", "m", 60_000, &[1, 5, 10, 30]),
    ("hour", "h", 3_600_000, &[1, 3, 12]),
    ("day", "d", 86_400_000, &[1, 7]),
    ("month", "M", 30 * 86_400_000, &[1, 3]),
    ("year", "y", 365 * 86_400_000, &[1, 5, 10, 20, 50, 100]),
];

/// One of these in a time zone.
#[derive(Clone)]
struct Unit {
    sign: &'static str,
    /// About how long it is.
    length: i64,
    lots: &'static [usize],
    rounding: Rounding,
    /// Buckets of one unit there may be before the next unit is better.
    room: usize,
}

pub(crate) struct AutoHistogram {
    source: Source,
    wanted: usize,
    /// The shortest first.
    units: Vec<Unit>,
}

impl Unit {
    /// Whether it is short enough for so many buckets, of which the last
    /// begins `apart` milliseconds after the first.
    fn has_room(&self, count: usize, apart: i64) -> bool {
        count <= self.room && apart <= self.length.saturating_mul(self.room as i64)
    }
}

type Buckets = Vec<(Key, Group)>;

/// How far the last of them is from the first.
fn apart(buckets: &Buckets) -> i64 {
    let ends = buckets.first().zip(buckets.last());
    ends.map_or(0, |((first, _), (last, _))| millis(last).saturating_sub(millis(first)))
}

fn millis(key: &Key) -> i64 {
    if let Key::Long(millis) = key { *millis } else { 0 }
}

impl AutoHistogram {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let source = Source::parse(options)?;
        let wanted = match options.whole("buckets")? {
            Some(n) if n < 1 => {
                let reason = refused(format!("buckets must be greater than 0 for [{name}]"));
                return Err(options.failed("buckets", reason));
            }
            wanted => wanted.map_or(10, |wanted| usize::try_from(wanted).unwrap_or(usize::MAX)),
        };
        let first = match options.text("minimum_interval")? {
            None => 0,
            Some(asked) => UNITS.iter().position(|(name, ..)| *name == asked).ok_or_else(|| {
                let names: Vec<&str> = UNITS.iter().map(|(name, ..)| *name).collect();
                let reason = format!("minimum_interval must be one of [{}]", names.join(", "));
                options.failed("minimum_interval", refused(reason))
            })?,
        };
        let zone = time_zone(source.zone.as_deref().unwrap_or("UTC"))?;
        // There is no way out of too many years.
        let (_, others) = UNITS.split_last().unwrap_or((&UNITS[0], &[]));
        let largest = others.iter().skip(first).filter_map(|(.., lots)| lots.last()).max().unwrap_or(&1);
        if wanted > MAX_BUCKETS / largest {
            return Err(refused(format!("buckets must be less than {}", MAX_BUCKETS / largest)));
        }
        let unit = |(name, sign, length, lots): &(&str, &'static str, i64, &'static [usize])| {
            let rounding = Interval::calendar(name).and_then(|unit| Rounding::new(unit, zone.clone(), 0));
            Ok(Unit {
                sign,
                length: *length,
                lots,
                rounding: rounding.map_err(|e| refused(e.to_string()))?,
                room: wanted * lots.last().unwrap_or(&1),
            })
        };
        let units = UNITS[first..].iter().map(unit).collect::<Result<_>>()?;
        Ok(Self { source, wanted, units })
    }

    /// Goes over to longer units until there is room for all buckets.
    fn fit(&self, mut unit: usize, mut buckets: Buckets, subs: &Level) -> Result<(usize, Buckets)> {
        while !self.units[unit].has_room(buckets.len(), apart(&buckets)) && unit + 1 < self.units.len() {
            unit += 1;
            buckets = self.join(unit, buckets, subs)?;
        }
        Ok((unit, buckets))
    }

    /// Puts buckets into those of a longer unit.
    fn join(&self, unit: usize, buckets: Buckets, subs: &Level) -> Result<Buckets> {
        let rounding = &self.units[unit].rounding;
        let mut joined = Vec::new();
        let mut buckets = buckets.into_iter().map(|(key, group)| (rounding.round(millis(&key)), group));
        let mut next = buckets.next();
        while let Some((start, group)) = next.take() {
            let mut same = vec![group];
            for (other, group) in buckets.by_ref() {
                if other != start {
                    next = Some((other, group));
                    break;
                }
                same.push(group);
            }
            let group = if same.len() == 1 { same.remove(0) } else { Group::join(same, subs)? };
            joined.push((Key::Long(start), group));
        }
        Ok(joined)
    }

    /// The shortest unit, `unit` or longer, with room for all buckets from
    /// the first to the last, the empty ones included.
    fn unit_for(&self, unit: usize, first: i64, last: i64) -> usize {
        let fits = |unit: &Unit| {
            // Where it is clear there is no need to count.
            if last.saturating_sub(first) / unit.length > 2 * unit.room as i64 + 2 {
                return false;
            }
            let (mut count, mut start) = (0, first);
            while start < last && count <= unit.room {
                count += 1;
                let next = unit.rounding.next(unit.rounding.round(start));
                if next <= start {
                    break;
                }
                start = next;
            }
            count <= unit.room
        };
        let longer = self.units.iter().enumerate().skip(unit);
        longer.filter(|(_, unit)| fits(unit)).map(|(at, _)| at).next().unwrap_or(self.units.len() - 1)
    }

    /// Adds the buckets no document is in. There are no more than `most` or
    /// than one of the answer may take.
    fn fill(&self, unit: usize, buckets: Buckets, most: usize) -> Result<Buckets> {
        let Unit { rounding, room, .. } = &self.units[unit];
        let mut filled: Buckets = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            while let Some(last) = filled.last().map(|(last, _)| millis(last)) {
                let next = rounding.next(last);
                if next <= last || next >= millis(&key) {
                    break;
                }
                filled.push((Key::Long(next), Group::default()));
                if filled.len() >= most.max(*room) {
                    check_buckets_of(filled.len() + 1, most)?;
                }
            }
            filled.push((key, group));
        }
        Ok(filled)
    }

    /// The buckets of the answer, which may have `most`, and how many units
    /// each has.
    fn settle(&self, keyed: Keyed, subs: &Level, most: usize) -> Result<(Buckets, String)> {
        let (mut unit, mut buckets) = self.fit(keyed.unit.into(), keyed.buckets, subs)?;
        if let (Some((first, _)), Some((last, _))) = (buckets.first(), buckets.last()) {
            let better = self.unit_for(unit, millis(first), millis(last));
            if better != unit {
                (unit, buckets) = (better, self.join(better, buckets, subs)?);
            }
            (unit, buckets) = self.fit(unit, self.fill(unit, buckets, most)?, subs)?;
        }
        let Unit { sign, lots, .. } = &self.units[unit];
        let mut lot = 1;
        if buckets.len() > self.wanted
            && let Some(enough) = lots.iter().find(|lot| buckets.len().div_ceil(**lot) <= self.wanted)
        {
            lot = *enough;
            let mut joined = Vec::with_capacity(self.wanted);
            let mut rest = buckets.into_iter();
            while let Some((key, group)) = rest.next() {
                let mut same = vec![group];
                same.extend(rest.by_ref().take(lot - 1).map(|(_, group)| group));
                joined.push((key, Group::join(same, subs)?));
            }
            buckets = joined;
        }
        Ok((buckets, format!("{lot}{sign}")))
    }
}

impl Aggregation for AutoHistogram {
    fn has_buckets(&self) -> bool {
        true
    }

    fn is_histogram(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Dates, "auto_date_histogram")?;
        Ok(Box::new(BoundAuto { values, units: self.units.clone() }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        let units = parts.iter().map(|part| if let Partial::Keyed(keyed) = part { keyed.unit } else { 0 });
        let unit = units.max().unwrap_or(0);
        for part in &mut parts {
            if let Partial::Keyed(keyed) = part
                && keyed.unit < unit
            {
                keyed.buckets = self.join(unit.into(), std::mem::take(&mut keyed.buckets), subs)?;
            }
        }
        let keyed = join_keyed(parts, subs)?;
        let (unit, buckets) = self.fit(unit.into(), keyed.buckets, subs)?;
        Ok(Partial::Keyed(Box::new(Keyed { buckets, unit: unit as u8, ..Keyed::default() })))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let (buckets, interval) = self.settle(keyed, &agg.subs, finishing.most_buckets)?;
        finishing.add_buckets(buckets.len())?;
        let mut list = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            let subs = agg.subs.finish(group.subs, finishing)?;
            list.push(Bucket::with_key(key, &shape.format, group.count, subs));
        }
        let mut answer = Answer::buckets("auto_date_histogram", list, false);
        answer.json.insert("interval".into(), interval.into());
        Ok(answer)
    }
}

struct BoundAuto {
    values: Values,
    units: Vec<Unit>,
}

impl Bound for BoundAuto {
    fn joins_buckets(&self) -> bool {
        true
    }

    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, mut subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        // Which buckets there will be is clear only at the end.
        subs.defer(segment.budget);
        Ok(Box::new(AutoCollector {
            coders: self.units.iter().map(|_| None).collect(),
            units: self.units.clone(),
            column,
            owners: Vec::new(),
            numbers: NumberMap::default(),
            buckets: Vec::new(),
            subs,
            fetched: Fetched::default(),
            passed: Vec::new(),
            lease: Lease::new(segment.budget),
        }))
    }
}

/// What there is for a bucket of the parent.
#[derive(Clone)]
struct Owned {
    unit: u8,
    /// Its buckets.
    numbers: Vec<u32>,
    /// When the first and the last of them begin.
    ends: (i64, i64),
}

impl Owned {
    fn new(unit: u8) -> Self {
        Self { unit, numbers: Vec::new(), ends: (i64::MAX, i64::MIN) }
    }

    fn fits(&self, units: &[Unit]) -> bool {
        let apart = self.ends.1.saturating_sub(self.ends.0);
        units[usize::from(self.unit)].has_room(self.numbers.len(), apart)
    }
}

impl Default for Owned {
    fn default() -> Self {
        Self::new(0)
    }
}

struct Made {
    count: u64,
    /// One of the values in it.
    raw: u64,
    /// The bucket of a longer unit that took its place, or [`NOWHERE`].
    now: u32,
}

struct AutoCollector {
    units: Vec<Unit>,
    /// Made when they are first needed.
    coders: Vec<Option<Coder>>,
    column: Column,
    /// By bucket of the parent.
    owners: Vec<Owned>,
    /// Buckets by the one of the parent, the unit and the code.
    numbers: NumberMap<(u32, u8, u64), u32>,
    buckets: Vec<Made>,
    subs: Subs,
    fetched: Fetched,
    /// The bucket of each value of a block.
    passed: Vec<u32>,
    lease: Lease,
}

impl AutoCollector {
    fn code(&mut self, unit: u8, raw: u64) -> u64 {
        let rounding = &self.units[usize::from(unit)].rounding;
        let column = &self.column;
        let coder = &mut self.coders[usize::from(unit)];
        coder.get_or_insert_with(|| Coder::new(&Steps::Dates(rounding.clone()), column)).code(raw)
    }

    /// The bucket of a value, which may be new.
    fn number(&mut self, owner: u32, unit: u8, code: u64, raw: u64) -> u32 {
        let (buckets, own) = (&mut self.buckets, &mut self.owners[owner as usize]);
        let coder = &self.coders[usize::from(unit)];
        *self.numbers.entry((owner, unit, code)).or_insert_with(|| {
            let start = coder.as_ref().map_or(0, |coder| millis(&coder.key(code)));
            own.ends = (own.ends.0.min(start), own.ends.1.max(start));
            buckets.push(Made { count: 0, raw, now: NOWHERE });
            own.numbers.push(buckets.len() as u32 - 1);
            buckets.len() as u32 - 1
        })
    }

    /// Goes over to longer units if there are too many buckets.
    fn make_room(&mut self, owner: u32) {
        loop {
            let owned = &mut self.owners[owner as usize];
            let unit = owned.unit + 1;
            if owned.fits(&self.units) || usize::from(unit) == self.units.len() {
                return;
            }
            let old = std::mem::replace(owned, Owned::new(unit));
            for old in old.numbers {
                let raw = self.buckets[old as usize].raw;
                let code = self.code(unit, raw);
                let new = self.number(owner, unit, code, raw);
                self.buckets[new as usize].count += self.buckets[old as usize].count;
                self.buckets[old as usize].now = new;
            }
        }
    }

    fn now(&self, mut number: u32) -> u32 {
        while self.buckets[number as usize].now != NOWHERE {
            number = self.buckets[number as usize].now;
        }
        number
    }
}

impl Collector for AutoCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        grow(&mut self.owners, block.buckets);
        let mut fetched = std::mem::take(&mut self.fetched);
        self.column.fetch_sorted(block.docs, &mut fetched);
        self.passed.clear();
        // Of the value before: the document, what decides on the bucket, and
        // that.
        let mut last = (usize::MAX, (u32::MAX, 0, 0), NOWHERE);
        for (i, &raw) in fetched.raws.iter().enumerate() {
            let at = fetched.at(i);
            let owner = block.owners.of(at);
            let unit = self.owners[owner as usize].unit;
            let place = (owner, unit, self.code(unit, raw));
            if place == last.1 {
                if at == last.0 {
                    self.passed.push(NOWHERE);
                    continue;
                }
            } else {
                last.2 = self.number(owner, unit, place.2, raw);
                if !self.owners[owner as usize].fits(&self.units) {
                    self.make_room(owner);
                    last.2 = self.now(last.2);
                }
            }
            (last.0, last.1) = (at, place);
            self.buckets[last.2 as usize].count += block.weight(at);
            self.passed.push(last.2);
        }
        // With what the table of numbers takes.
        self.lease.hold(self.buckets.capacity() * (size_of::<Made>() + 48))?;
        let at = (!fetched.aligned).then_some(&fetched.at[..]);
        let count = self.buckets.len() as u32;
        let result = self.subs.pass(block, at, &self.passed, count);
        self.fetched = fetched;
        result
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        // What became of each bucket.
        let mut sets: Vec<Vec<u32>> = vec![Vec::new(); self.buckets.len()];
        for number in 0..self.buckets.len() as u32 {
            sets[self.now(number) as usize].push(number);
        }
        let (mut wanted, mut found) = (Vec::new(), Vec::with_capacity(owners.len()));
        for owner in owners {
            let Owned { unit, numbers, .. } = self.owners.get(*owner as usize).cloned().unwrap_or_default();
            let mut own = Vec::with_capacity(numbers.len());
            for number in numbers {
                let Made { count, raw, .. } = self.buckets[number as usize];
                let start = self.units[usize::from(unit)].rounding.round(self.column.held().whole(raw));
                own.push((start, count, number));
            }
            own.sort_unstable();
            wanted.extend(own.iter().map(|(.., number)| std::mem::take(&mut sets[*number as usize])));
            found.push((unit, own));
        }
        let mut subs = self.subs.finish_sets(&wanted)?.into_iter();
        let mut part = |(unit, own): (u8, Vec<(i64, u64, u32)>)| {
            if own.is_empty() {
                return Partial::Nothing;
            }
            let with_subs = |(start, count, _): (i64, u64, u32)| {
                (Key::Long(start), Group { count, subs: subs.next().unwrap_or_default() })
            };
            let buckets = own.into_iter().map(with_subs).collect();
            Partial::Keyed(Box::new(Keyed { buckets, unit, ..Keyed::default() }))
        };
        Ok(found.into_iter().map(&mut part).collect())
    }
}
