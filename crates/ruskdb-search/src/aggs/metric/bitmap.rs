//! `roaring_bitmap`: which numbers there are, each once, as a bitmap that
//! many libraries read.

use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ruskdb_common::{Kind, Result};
use serde_json::{Map, Value};
use tantivy::columnar::MonotonicallyMappableToU64;

use super::grow;
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Subs, too_large};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::roaring::{self, Width};

pub(crate) struct Bitmap {
    source: Source,
    /// That of the first index that has the field.
    width: OnceLock<Width>,
}

impl Bitmap {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let mut source = Source::of_numbers(options)?;
        // What stands in for a number has to be as whole as they are.
        let number = |missing: &Value| missing.as_f64().or_else(|| missing.as_str()?.parse().ok());
        if let Some(missing) = &mut source.missing
            && let Some(number) = number(missing).filter(|number| number.fract() != 0.0)
        {
            *missing = (number as i64).into();
        }
        Ok(Self { source, width: OnceLock::new() })
    }
}

impl Aggregation for Bitmap {
    fn check(&self, _: &Agg, above: &[&Agg]) -> Result<()> {
        match above.iter().any(|agg| agg.what.has_buckets()) {
            true => Err(refused(
                "[roaring_bitmap] aggregation cannot be nested inside an aggregation that collects more than a \
                 single bucket.",
            )),
            false => Ok(()),
        }
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Quantities, "roaring_bitmap")?;
        let name = self.source.field.as_deref().unwrap_or_default();
        let width = match values.kind {
            _ if values.is_unmapped() => None,
            _ if values.maker.is_some() => {
                let reason = "[roaring_bitmap] aggregation requires a mapped [integer] or [long] field";
                return Err(refused(reason));
            }
            Some(Kind::Integer) => Some(Width::Half),
            Some(Kind::Long) => Some(Width::Full),
            kind => {
                let kind = kind.map_or("unknown", Kind::name);
                return Err(refused(format!(
                    "[roaring_bitmap] aggregation is not supported on field [{name}] of type [{kind}]; only \
                     [integer] and [long] fields are supported"
                )));
            }
        };
        if let Some(width) = width
            && *self.width.get_or_init(|| width) != width
        {
            return Err(refused(format!(
                "[roaring_bitmap] field [{name}] is an [integer] in one index and a [long] in another"
            )));
        }
        Ok(Box::new(BoundBitmap { values, width: width.unwrap_or(Width::Full) }))
    }

    fn fields(&self) -> usize {
        0
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut lists: Vec<Vec<u64>> = parts!(parts, Distinct).collect();
        if lists.len() == 1 {
            return Ok(Partial::Distinct(lists.remove(0)));
        }
        let bytes = 8 * lists.iter().map(Vec::len).sum::<usize>() as u64;
        too_large(bytes)?;
        let mut all = lists.concat();
        distinct(&mut all);
        Ok(Partial::Distinct(all))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let numbers = if let Partial::Distinct(numbers) = part { numbers } else { Vec::new() };
        let value = match (finishing.shape(agg).held, self.width.get()) {
            (Some(_), Some(width)) => STANDARD.encode(roaring::write(&numbers, *width)).into(),
            _ => Value::Null,
        };
        let json = Map::from_iter([("value".to_string(), value)]);
        Ok(Answer::metric("roaring_bitmap", json, Vec::new()))
    }
}

/// Leaves each number once, in ascending order.
fn distinct(numbers: &mut Vec<u64>) {
    // They come in runs that are in order already.
    numbers.sort();
    numbers.dedup();
}

struct BoundBitmap {
    values: Values,
    width: Width,
}

impl Bound for BoundBitmap {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn is_heavy(&self) -> bool {
        false
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let (column, lease) = (self.values.open(segment)?, Lease::new(segment.budget));
        let (fetched, all) = Default::default();
        Ok(Box::new(Numbers { column, width: self.width, fetched, all, lease }))
    }
}

#[derive(Clone, Default)]
struct Seen {
    raws: Vec<u64>,
    /// How many there were when each was there only once.
    settled: usize,
}

/// So many numbers are gathered at least before they are looked through.
const LEAST_NEW: usize = 1 << 16;

struct Numbers {
    column: Column,
    width: Width,
    fetched: Fetched,
    all: Vec<Seen>,
    lease: Lease,
}

impl Collector for Numbers {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        grow(&mut self.all, block.buckets);
        self.column.fetch(block.docs, &mut self.fetched);
        for (i, &raw) in self.fetched.raws.iter().enumerate() {
            self.all[block.owners.of(self.fetched.at(i)) as usize].raws.push(raw);
        }
        let mut held = 0;
        for seen in &mut self.all {
            if seen.raws.len() > 2 * seen.settled + LEAST_NEW {
                distinct(&mut seen.raws);
                seen.settled = seen.raws.len();
            }
            held += 8 * seen.raws.capacity();
        }
        self.lease.hold(held)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| {
            let Some(seen) = self.all.get_mut(*owner as usize).filter(|seen| !seen.raws.is_empty()) else {
                return Ok(Partial::Nothing);
            };
            let mut raws = std::mem::take(&mut seen.raws);
            distinct(&mut raws);
            let (least, most) = (i64::from_u64(raws[0]), i64::from_u64(raws[raws.len() - 1]));
            if least < 0 {
                return Err(refused(format!(
                    "[roaring_bitmap] aggregation only supports non-negative values, but field produced [{least}]"
                )));
            }
            if self.width == Width::Half && most > i64::from(i32::MAX) {
                return Err(refused(format!(
                    "[roaring_bitmap] integer field produced out-of-range value [{most}]"
                )));
            }
            raws.iter_mut().for_each(|raw| *raw = i64::from_u64(*raw) as u64);
            Ok(Partial::Distinct(raws))
        };
        owners.iter().map(part).collect()
    }
}
