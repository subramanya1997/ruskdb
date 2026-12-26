//! `matrix_stats`: how several fields vary, each and with each other.

use ruskdb_common::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::aggs::answer::{Answer, Finishing, object};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused, token, unparsable};
use crate::aggs::partial::{Partial, parts, scaled};
use crate::aggs::source::{Accepts, Binding, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::number_json;

/// What a document with several values in a field counts with.
#[derive(Debug, Clone, Copy)]
enum Mode {
    Avg,
    Min,
    Max,
    Sum,
    Median,
}

/// Fields of one aggregation: their products take memory in every bucket.
const MAX_FIELDS: usize = 100;

pub(crate) struct MatrixStats {
    sources: Vec<Source>,
    mode: Mode,
}

/// Running moments of the fields that are mapped.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Matrix {
    names: Vec<String>,
    count: u64,
    /// How many documents each one stands for.
    factor: f64,
    /// Per field: the mean, and sums of the powers of what is off it.
    fields: Vec<[f64; 4]>,
    /// Products of what is off the means, for each pair of fields.
    products: Vec<f64>,
}

impl MatrixStats {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        if let Some(script) = options.get("script") {
            return Err(unparsable(format!(
                "Unexpected token {} [script] in [{name}]. Multi-field aggregations do not support scripts.",
                token(script)
            )));
        }
        let names = match options.get("fields") {
            Some(Value::Array(names)) => names.iter().map(Value::as_str).collect::<Option<Vec<_>>>(),
            Some(Value::String(name)) => Some(vec![name.as_str()]),
            _ => None,
        };
        let names = names
            .filter(|names| !names.is_empty())
            .ok_or_else(|| refused("Required at least one field name in [fields] of [matrix_stats]"))?;
        if names.len() > MAX_FIELDS {
            return Err(refused(format!("[matrix_stats] takes up to [{MAX_FIELDS}] fields")));
        }
        let missing = match options.get("missing") {
            None => None,
            Some(Value::Object(missing)) => Some(missing),
            Some(_) => return Err(refused("[missing] of [matrix_stats] must be an object of fields")),
        };
        let mut sources: Vec<Source> = Vec::new();
        for name in names {
            if !sources.iter().any(|source| source.field.as_deref() == Some(name)) {
                let missing = missing.and_then(|missing| missing.get(name)).cloned();
                sources.push(Source { missing, ..Source::of_field(name) });
            }
        }
        let mode = match options.text("mode")?.unwrap_or("avg").to_lowercase().as_str() {
            "avg" => Mode::Avg,
            "min" => Mode::Min,
            "max" => Mode::Max,
            "sum" => Mode::Sum,
            "median" => Mode::Median,
            other => return Err(refused(format!("Illegal sort mode: {other}"))),
        };
        Ok(Self { sources, mode })
    }
}

/// Where a hash map of Java's has a name, which is the order Elasticsearch
/// lists fields in.
fn place(name: &str, count: usize) -> usize {
    let hash = name.encode_utf16().fold(0u32, |hash, unit| hash.wrapping_mul(31).wrapping_add(unit.into()));
    let table = (count * 4).div_ceil(3).max(16).next_power_of_two();
    (hash ^ (hash >> 16)) as usize & (table - 1)
}

impl Matrix {
    fn new(names: Vec<String>) -> Self {
        let size = names.len();
        Self { names, count: 0, factor: 1.0, fields: vec![[0.0; 4]; size], products: vec![0.0; size * size] }
    }

    pub fn scale(&mut self, by: f64) {
        self.factor *= by;
    }

    fn shown_count(&self) -> u64 {
        scaled(self.count, self.factor)
    }

    fn add(&mut self, values: &[f64]) {
        self.count += 1;
        let n = self.count as f64;
        let size = values.len();
        for i in 0..size {
            let away = values[i] - self.fields[i][0];
            // The means of those before have moved already, that of `i` not yet.
            let before = values.iter().zip(&self.fields).take(i);
            for (product, (value, field)) in self.products[i * size..].iter_mut().zip(before) {
                *product += away * (value - field[0]);
            }
            let [mean, m2, m3, m4] = &mut self.fields[i];
            let step = away / n;
            let term = away * step * (n - 1.0);
            *mean += step;
            *m4 += term * step * step * (n * n - 3.0 * n + 3.0) + 6.0 * step * step * *m2 - 4.0 * step * *m3;
            *m3 += term * step * (n - 2.0) - 3.0 * step * *m2;
            *m2 += term;
        }
    }

    fn merge(&mut self, other: &Matrix) {
        if self.count == 0 || other.count == 0 || self.names != other.names {
            if self.count == 0 {
                *self = other.clone();
            }
            return;
        }
        let (na, nb) = (self.count as f64, other.count as f64);
        let n = na + nb;
        let size = self.names.len();
        for i in 0..size {
            let away = other.fields[i][0] - self.fields[i][0];
            for j in 0..i {
                let at = i * size + j;
                let across = away * (other.fields[j][0] - self.fields[j][0]);
                self.products[at] += other.products[at] + across * na * nb / n;
            }
        }
        for (a, b) in self.fields.iter_mut().zip(&other.fields) {
            let d = b[0] - a[0];
            let (d2, both) = (d * d, na * nb);
            let m4 = a[3]
                + b[3]
                + d2 * d2 * both * (na * na - both + nb * nb) / (n * n * n)
                + 6.0 * d2 * (na * na * b[1] + nb * nb * a[1]) / (n * n)
                + 4.0 * d * (na * b[2] - nb * a[2]) / n;
            let m3 =
                a[2] + b[2] + d2 * d * both * (na - nb) / (n * n) + 3.0 * d * (na * b[1] - nb * a[1]) / n;
            *a = [a[0] + d * nb / n, a[1] + b[1] + d2 * both / n, m3, m4];
        }
        self.count += other.count;
    }

    fn json(&self) -> Map<String, Value> {
        let mut out = object([("doc_count", self.shown_count().into())]);
        if self.count == 0 {
            return out;
        }
        let (n, size) = (self.count as f64, self.names.len());
        let free = n - 1.0;
        let variance = |i: usize| self.fields[i][1] / free;
        let covariance = |i: usize, j: usize| match i == j {
            true => variance(i),
            false => self.products[i.max(j) * size + i.min(j)] / free,
        };
        let mut order: Vec<usize> = (0..size).collect();
        order.sort_by_key(|&i| place(&self.names[i], size));
        let field = |&i: &usize| {
            let [mean, m2, m3, m4] = self.fields[i];
            let with = |of: &dyn Fn(usize) -> f64| {
                Value::Object((0..size).map(|j| (self.names[j].clone(), number_json(of(j)))).collect())
            };
            let correlation = |j: usize| match i == j {
                true => 1.0,
                false => covariance(i, j) / (variance(i).sqrt() * variance(j).sqrt()),
            };
            Value::Object(object([
                ("name", self.names[i].clone().into()),
                ("count", self.shown_count().into()),
                ("mean", number_json(mean)),
                ("variance", number_json(variance(i))),
                ("skewness", number_json(n.sqrt() * m3 / m2.powf(1.5))),
                ("kurtosis", number_json(n * m4 / (m2 * m2))),
                ("covariance", with(&|j| covariance(i, j))),
                ("correlation", with(&correlation)),
            ]))
        };
        out.insert("fields".into(), order.iter().map(field).collect());
        out
    }
}

impl Aggregation for MatrixStats {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let mut values = Vec::new();
        for source in &self.sources {
            let one = source.bind(binding, Accepts::Numbers, "matrix_stats")?;
            if !one.is_unmapped() {
                values.push((source.field.clone().unwrap_or_default(), one));
            }
        }
        Ok(Box::new(BoundMatrix { values, mode: self.mode }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Matrix::default();
        for part in parts!(parts, Matrix) {
            if all.count > 0 && all.names != part.names {
                return Err(Error::invalid(
                    "[matrix_stats] over indexes that have not the same of its fields is not supported yet",
                ));
            }
            all.merge(&part);
        }
        Ok(Partial::Matrix(Box::new(all)))
    }

    fn finish(&self, part: Partial, _: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let all = if let Partial::Matrix(all) = part { *all } else { Matrix::default() };
        Ok(Answer::metric("matrix_stats", all.json(), Vec::new()))
    }

    fn numbers(&self) -> Numbers {
        Numbers::None
    }
}

struct BoundMatrix {
    values: Vec<(String, Values)>,
    mode: Mode,
}

impl Bound for BoundMatrix {
    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let columns = self.values.iter().map(|(_, values)| Ok((values.open(segment)?, Vec::new())));
        Ok(Box::new(MatrixCollector {
            columns: columns.collect::<Result<_>>()?,
            names: self.values.iter().map(|(name, _)| name.clone()).collect(),
            mode: self.mode,
            all: Vec::new(),
            fetched: Fetched::default(),
            lease: Lease::new(segment.budget),
        }))
    }
}

struct MatrixCollector {
    /// Each with the numbers of a block, or no number.
    columns: Vec<(Column, Vec<f64>)>,
    names: Vec<String>,
    mode: Mode,
    all: Vec<Matrix>,
    fetched: Fetched,
    lease: Lease,
}

impl Mode {
    /// Of numbers in ascending order.
    fn of(self, numbers: impl ExactSizeIterator<Item = f64> + Clone) -> f64 {
        let count = numbers.len();
        let mut numbers = numbers;
        match self {
            Mode::Avg => numbers.sum::<f64>() / count as f64,
            Mode::Sum => numbers.sum(),
            Mode::Min => numbers.next().unwrap_or(f64::NAN),
            Mode::Max => numbers.last().unwrap_or(f64::NAN),
            Mode::Median if count.is_multiple_of(2) => {
                let first = numbers.clone().nth(count / 2 - 1).unwrap_or(f64::NAN);
                (first + numbers.nth(count / 2).unwrap_or(f64::NAN)) / 2.0
            }
            Mode::Median => numbers.nth(count / 2).unwrap_or(f64::NAN),
        }
    }
}

impl Collector for MatrixCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.columns.is_empty() {
            return Ok(());
        }
        while self.all.len() < block.buckets as usize {
            self.all.push(Matrix::new(self.names.clone()));
        }
        let size = self.names.len();
        self.lease.hold(self.all.len() * (size_of::<Matrix>() + size * (64 + 8 * size)))?;
        for (column, numbers) in &mut self.columns {
            column.fetch_sorted(block.docs, &mut self.fetched);
            let held = column.held();
            let raws = &self.fetched.raws;
            numbers.clear();
            if self.fetched.aligned {
                numbers.extend(raws.iter().map(|&raw| held.number(raw)));
                continue;
            }
            numbers.resize(block.docs.len(), f64::NAN);
            let mut from = 0;
            for run in self.fetched.at.chunk_by(|a, b| a == b) {
                let of_doc = raws[from..from + run.len()].iter().map(|&raw| held.number(raw));
                numbers[run[0] as usize] = self.mode.of(of_doc);
                from += run.len();
            }
        }
        let mut row = vec![0.0; size];
        for at in 0..block.docs.len() {
            row.iter_mut().zip(&self.columns).for_each(|(value, (_, numbers))| *value = numbers[at]);
            // Only documents that have all of the fields count.
            if !row.iter().any(|value| value.is_nan()) {
                self.all[block.owners.of(at) as usize].add(&row);
            }
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| match self.all.get(*owner as usize) {
            Some(all) if all.count > 0 => Partial::Matrix(Box::new(all.clone())),
            _ => Partial::Nothing,
        };
        Ok(owners.iter().map(part).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joined parts say what adding everything to one does.
    #[test]
    fn parts_join_to_the_whole() {
        let row = |i: u32| {
            let x = f64::from(i * 37 % 101);
            [x, (x * 0.3).sin() * 5.0 + x, f64::from(i % 7)]
        };
        let names = || vec!["a".to_string(), "b".into(), "c".into()];
        let (mut whole, mut parts) = (Matrix::new(names()), vec![Matrix::new(names()); 3]);
        for i in 0..500 {
            whole.add(&row(i));
            parts[(i * i % 3) as usize].add(&row(i));
        }
        let mut joined = Matrix::default();
        parts.iter().for_each(|part| joined.merge(part));
        assert_eq!(joined.count, 500);
        let pairs = whole.fields.iter().flatten().zip(joined.fields.iter().flatten());
        for (a, b) in pairs.chain(whole.products.iter().zip(&joined.products)) {
            assert!((a - b).abs() <= 1e-9 * a.abs().max(1.0), "{a} is not {b}");
        }
        let mean: f64 = (0..500).map(|i| row(i)[1]).sum::<f64>() / 500.0;
        assert!((whole.fields[1][0] - mean).abs() < 1e-9);
    }
}
