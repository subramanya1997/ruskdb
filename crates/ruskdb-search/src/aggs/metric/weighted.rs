//! `weighted_avg`.

use ruskdb_common::Result;
use serde::{Deserialize, Serialize};

use super::grow;
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, decimal};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Format, Sum};

pub(crate) struct WeightedAvg {
    value: Source,
    weight: Source,
    format: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Weighted {
    sum: Sum,
    weight: Sum,
}

impl WeightedAvg {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let source = |key: &'static str| -> Result<Source> {
            let inner = options
                .object(key)?
                .ok_or_else(|| refused(format!("Could not find field name [{key}] in multiValuesSource")))?;
            let source = Source::parse_either(&inner)?;
            inner.done()?;
            Ok(source)
        };
        options.get("value_type");
        let format = options.text("format")?.map(str::to_owned);
        Ok(Self { value: source("value")?, weight: source("weight")?, format })
    }
}

impl Aggregation for WeightedAvg {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let bind = |source: &Source| source.bind(binding, Accepts::Numbers, "weighted_avg");
        let format = match &self.format {
            Some(pattern) => decimal(pattern)?,
            None => Format::Plain,
        };
        Ok(Box::new(BoundWeighted { value: bind(&self.value)?, weight: bind(&self.weight)?, format }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Weighted::default();
        parts!(parts, Weighted).for_each(|part| {
            all.sum.merge(part.sum);
            all.weight.merge(part.weight);
        });
        Ok(Partial::Weighted(all))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let part = if let Partial::Weighted(part) = part { part } else { Weighted::default() };
        let format = &finishing.shape(agg).format;
        Ok(Answer::number_if(part.weight.get() != 0.0, "weighted_avg", part.get(), format))
    }

    fn numbers(&self) -> Numbers {
        Numbers::One
    }
}

impl Weighted {
    fn get(&self) -> f64 {
        self.sum.get() / self.weight.get()
    }
}

struct BoundWeighted {
    value: Values,
    weight: Values,
    format: Format,
}

impl Bound for BoundWeighted {
    fn shape(&self) -> Shape {
        Shape { format: self.format.clone(), ..self.value.shape() }
    }

    fn is_heavy(&self) -> bool {
        false
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let (value, weight) = (self.value.open(segment)?, self.weight.open(segment)?);
        let (values, weights, by_place, all) = Default::default();
        let lease = Lease::new(segment.budget);
        Ok(Box::new(WeightedCollector { value, weight, values, weights, by_place, all, lease }))
    }
}

struct WeightedCollector {
    value: Column,
    weight: Column,
    values: Fetched,
    weights: Fetched,
    /// The weight of each document of a block that has one.
    by_place: Vec<Option<f64>>,
    all: Vec<(bool, Weighted)>,
    lease: Lease,
}

impl Collector for WeightedCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.value.is_empty() || self.weight.is_empty() {
            return Ok(());
        }
        grow(&mut self.all, block.buckets);
        self.lease.hold(self.all.capacity() * size_of::<(bool, Weighted)>())?;
        self.value.fetch(block.docs, &mut self.values);
        self.weight.fetch(block.docs, &mut self.weights);
        self.by_place.clear();
        self.by_place.resize(block.docs.len(), None);
        let mut several = vec![false; if self.weight.is_multivalued() { block.docs.len() } else { 0 }];
        for (i, &raw) in self.weights.raws.iter().enumerate() {
            let at = self.weights.at(i);
            if self.by_place[at].replace(self.weight.held().number(raw)).is_some()
                && let Some(several) = several.get_mut(at)
            {
                *several = true;
            }
        }
        for (i, &raw) in self.values.raws.iter().enumerate() {
            let at = self.values.at(i);
            // Only a document that has a value needs to have one weight.
            if several.get(at) == Some(&true) {
                return Err(refused(
                    "Encountered more than one weight for a single document. Use a script to combine multiple \
                     weights-per-doc into a single value.",
                ));
            }
            if let Some(weight) = self.by_place[at] {
                let (any, all) = &mut self.all[block.owners.of(at) as usize];
                *any = true;
                all.sum.add(self.value.held().number(raw) * weight);
                all.weight.add(weight);
            }
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| match self.all.get(*owner as usize) {
            Some((true, all)) => Partial::Weighted(*all),
            _ => Partial::Nothing,
        };
        Ok(owners.iter().map(part).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], _: Option<&str>) -> Result<Vec<f64>> {
        let number = |owner: &u32| self.all.get(*owner as usize).map_or(f64::NAN, |(_, all)| all.get());
        Ok(owners.iter().map(number).collect())
    }
}
