//! Classes that only Elasticsearch has, and what single contexts hand to
//! their scripts.

use super::Builder;
use super::score::{self, Vectors};
use crate::elastic::{GeoBox, GeoPoint, IpAddress, Vector};
use crate::error::{Result, illegal_argument, null_pointer};
use crate::ops::wrong_class;
use crate::record::Record;
use crate::types::{self, ty};
use crate::value::{List, Value};

pub(super) fn install(b: &mut Builder) {
    install_values(b);
    install_vector(b);
    install_records(b);
    install_moving(b);
}

fn install_values(b: &mut Builder) {
    fn point(value: &Value) -> Result<&GeoPoint> {
        value.as_obj().ok_or_else(|| wrong_class(value, ty::class(types::GEO_POINT)))
    }
    b.class(types::GEO_POINT)
        .create("()", |_, _| Ok(Value::obj(GeoPoint { lat: 0.0, lon: 0.0 })))
        .create("(double, double)", |_, a| {
            Ok(Value::obj(GeoPoint { lat: a[0].to_f64(), lon: a[1].to_f64() }))
        })
        .method("double getLat()", |_, a| Ok(Value::Double(point(&a[0])?.lat)))
        .method("double getLon()", |_, a| Ok(Value::Double(point(&a[0])?.lon)));

    fn corner(value: &Value, which: fn(&GeoBox) -> GeoPoint) -> Result {
        let found = value.as_obj().ok_or_else(|| wrong_class(value, ty::class(types::GEO_BOX)))?;
        Ok(Value::obj(which(found)))
    }
    b.class(types::GEO_BOX)
        .method("GeoPoint topLeft()", |_, a| corner(&a[0], |found| found.top_left))
        .method("GeoPoint bottomRight()", |_, a| corner(&a[0], |found| found.bottom_right));

    fn address(value: &Value) -> Result<&IpAddress> {
        value.as_obj().ok_or_else(|| wrong_class(value, ty::class(types::IP_ADDRESS)))
    }
    b.class(types::IP_ADDRESS)
        .create("(String)", |_, a| {
            let text = a[0].as_str()?;
            match text.parse() {
                Ok(address) => Ok(Value::obj(IpAddress(address))),
                Err(_) => Err(illegal_argument(format!("'{text}' is not an IP string literal."))),
            }
        })
        .method("boolean isV4()", |_, a| Ok(Value::Bool(address(&a[0])?.0.to_canonical().is_ipv4())))
        .method("boolean isV6()", |_, a| Ok(Value::Bool(address(&a[0])?.0.to_canonical().is_ipv6())));
}

fn install_vector(b: &mut Builder) {
    fn own(value: &Value) -> Result<&Vector> {
        value.as_obj().ok_or_else(|| wrong_class(value, ty::class(types::DENSE_VECTOR)))
    }
    fn present(value: &Value) -> Result<&Vector> {
        let own = own(value)?;
        if own.numbers.is_empty() { Err(crate::docs::no_vector()) } else { Ok(own) }
    }
    macro_rules! compared {
        ($members:expr, $($name:literal $run:path)*) => {
            $members$(.method(concat!("double ", $name, "(Object)"), |_, a| {
                let own = present(&a[0])?;
                if let other @ Value::Str(_) = &a[1] {
                    return Err(illegal_argument(format!(
                        "Cannot use vector [{}] with class [{}] as query vector",
                        other.to_text()?,
                        other.class_name()
                    )));
                }
                let query = score::query(&a[1], Some(own.numbers.len()), own.bytes)?;
                let length = score::magnitude(&query) as f32;
                $run(Vectors { query: &query, length, own: &own.numbers, bytes: own.bytes }).map(Value::Double)
            }))*
        };
    }
    compared! {
        b.class(types::DENSE_VECTOR),
        "cosineSimilarity" score::cosine "dotProduct" score::dot "l1Norm" score::l1 "l2Norm" score::l2
    }
    .constant("DenseVector EMPTY", || Value::obj(Vector { numbers: Box::default(), bytes: false }))
    .method("int getDims()", |_, a| Ok(Value::Int(present(&a[0])?.numbers.len() as i32)))
    .method("float getMagnitude()", |_, a| {
        Ok(Value::Float(score::magnitude(&present(&a[0])?.numbers) as f32))
    })
    .method("float[] getVector()", |_, a| {
        let numbers = present(&a[0])?.numbers.iter().map(|number| Value::Float(*number)).collect();
        Ok(Value::array(ty::FLOAT, numbers))
    })
    .method("boolean isEmpty()", |_, a| Ok(Value::Bool(own(&a[0])?.numbers.is_empty())))
    .method("int size()", |_, a| Ok(Value::Int(i32::from(!own(&a[0])?.numbers.is_empty()))));
}

/// Objects that are a row of values with a getter for each.
fn install_records(b: &mut Builder) {
    macro_rules! records {
        ($($class:ident: $($signature:literal $at:literal)*;)*) => {
            $(b.class(types::$class)$(.method($signature, |_, a| Ok(Record::get(&a[0], $at))))*;)*
        };
    }
    records! {
        SIMILARITY_QUERY: "float getBoost()" 0;
        SIMILARITY_FIELD: "long getDocCount()" 0 "long getSumDocFreq()" 1 "long getSumTotalTermFreq()" 2;
        SIMILARITY_TERM: "long getDocFreq()" 0 "long getTotalTermFreq()" 1;
        SIMILARITY_DOC: "int getLength()" 0 "float getFreq()" 1;
        STATS_SUMMARY: "double getMin()" 0 "double getMax()" 1 "double getAverage()" 2 "double getSum()" 3
            "long getCount()" 4;
        TERM_STATS: "int uniqueTermsCount()" 0 "int matchedTermsCount()" 1 "StatsSummary docFreq()" 2
            "StatsSummary totalTermFreq()" 3 "StatsSummary termFreq()" 4 "StatsSummary termPositions()" 5;
        INTERVAL: "int getStart()" 0 "int getEnd()" 1 "int getGaps()" 2;
        TOKEN: "CharSequence getTerm()" 0 "String getType()" 1 "boolean isKeyword()" 2 "int getPosition()" 3
            "int getPositionIncrement()" 4 "int getPositionLength()" 5 "int getStartOffset()" 6
            "int getEndOffset()" 7;
    }
}

/// The numbers of a window that are there: gaps are NaN.
fn window(value: &Value) -> Result<Vec<f64>> {
    let Value::List(list) = value else { return Err(null_pointer("values")) };
    Ok(List::with(list, |items| items.iter().map(Value::to_f64).collect()))
}

fn install_moving(b: &mut Builder) {
    fn present(value: &Value) -> Result<Vec<f64>> {
        Ok(window(value)?.into_iter().filter(|v| !v.is_nan()).collect())
    }
    /// The best number, or NaN if there is none.
    fn best(value: &Value, pick: fn(f64, f64) -> f64) -> Result {
        Ok(Value::Double(present(value)?.into_iter().reduce(pick).unwrap_or(f64::NAN)))
    }
    /// The mean with weights that grow or fade over the window.
    fn weighted(value: &Value) -> Result {
        let (mut total, mut weights) = (0.0, 1.0);
        let mut weight = 1.0;
        for number in present(value)? {
            total += number * weight;
            weight += 1.0;
            weights += weight - 1.0;
        }
        // The sum of the weights starts at one, as in Elasticsearch.
        Ok(Value::Double(if weight == 1.0 { f64::NAN } else { total / weights }))
    }
    fn ewma(values: &[f64], alpha: f64) -> f64 {
        let mut average = f64::NAN;
        for number in values {
            average = if average.is_nan() { *number } else { number * alpha + average * (1.0 - alpha) };
        }
        average
    }
    b.class(types::MOVING_FUNCTIONS)
        .fixed("double max(double[])", |_, a| best(&a[0], f64::max))
        .fixed("double min(double[])", |_, a| best(&a[0], f64::min))
        .fixed("double sum(double[])", |_, a| Ok(Value::Double(present(&a[0])?.iter().sum())))
        .fixed("double unweightedAvg(double[])", |_, a| {
            let numbers = present(&a[0])?;
            Ok(Value::Double(numbers.iter().sum::<f64>() / numbers.len() as f64))
        })
        .fixed("double stdDev(double[], double)", |_, a| {
            let (numbers, average) = (present(&a[0])?, a[1].to_f64());
            if average.is_nan() || numbers.is_empty() {
                return Ok(Value::Double(f64::NAN));
            }
            let squares: f64 = numbers.iter().map(|v| (v - average).powi(2)).sum();
            Ok(Value::Double((squares / numbers.len() as f64).sqrt()))
        })
        .fixed("double linearWeightedAvg(double[])", |_, a| weighted(&a[0]))
        .fixed("double ewma(double[], double)", |_, a| {
            Ok(Value::Double(ewma(&present(&a[0])?, a[1].to_f64())))
        })
        .fixed("double holt(double[], double, double)", |_, a| {
            Ok(Value::Double(holt(&present(&a[0])?, a[1].to_f64(), a[2].to_f64())))
        })
        .fixed("double holtWinters(double[], double, double, double, int, boolean)", |_, a| {
            let numbers = window(&a[0])?;
            let (period, multiply) = (a[4].to_i32(), a[5].truth());
            if period < 1 {
                return Err(illegal_argument("[period] must be a positive integer."));
            }
            let factors = [a[1].to_f64(), a[2].to_f64(), a[3].to_f64()];
            Ok(Value::Double(holt_winters(&numbers, factors, period as usize, multiply)))
        });
}

/// Smooths the level and the trend, and foretells the next value.
fn holt(values: &[f64], alpha: f64, beta: f64) -> f64 {
    let Some(first) = values.first() else { return f64::NAN };
    let (mut level, mut trend) = (*first, 0.0);
    for (at, pair) in values.windows(2).enumerate() {
        if at == 0 {
            trend = pair[1] - pair[0];
        }
        let before = level;
        level = alpha * pair[1] + (1.0 - alpha) * (level + trend);
        trend = beta * (level - before) + (1.0 - beta) * trend;
    }
    level
}

/// The same with a season of so many values, added or multiplied.
fn holt_winters(values: &[f64], factors: [f64; 3], period: usize, multiply: bool) -> f64 {
    // Two seasons are needed to begin with.
    if values.len() < period * 2 {
        return f64::NAN;
    }
    let [alpha, beta, gamma] = factors;
    // Multiplying by zero would lose everything after it.
    let padding = if multiply { 1e-10 } else { 0.0 };
    let values: Vec<f64> = values.iter().map(|v| v + padding).collect();
    let length = period as f64;
    let (first, second) = (&values[..period], &values[period..period * 2]);
    let mut level = first.iter().sum::<f64>() / length;
    let mut trend = first.iter().zip(second).map(|(a, b)| (b - a) / length).sum::<f64>() / length;
    let mut season: Vec<f64> = first
        .iter()
        .map(|v| if multiply { if level == 0.0 { 0.0 } else { v / level } } else { v - level })
        .collect();
    for (at, value) in values.iter().enumerate().skip(period) {
        let past = season[at - period];
        let before = level;
        let without = if multiply { value / past } else { value - past };
        level = alpha * without + (1.0 - alpha) * (level + trend);
        trend = beta * (level - before) + (1.0 - beta) * trend;
        let now = if multiply { value / (before + trend) } else { value - before - trend };
        season.push(gamma * now + (1.0 - gamma) * past);
    }
    let season = season[values.len() - period];
    if multiply { (level + trend) * season } else { level + trend + season }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_straight_line_goes_on() {
        let line: Vec<f64> = (1..=8).map(f64::from).collect();
        assert!((holt(&line, 0.5, 0.5) - 8.0).abs() < 1e-9);
        let waves = [1.0, 3.0, 1.0, 3.0, 1.0, 3.0];
        assert!((holt_winters(&waves, [0.3, 0.1, 0.3], 2, false) - 1.0).abs() < 1e-9);
        assert!(holt_winters(&waves, [0.3, 0.1, 0.3], 4, false).is_nan());
    }
}
