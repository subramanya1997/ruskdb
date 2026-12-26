//! Aggregations that compute numbers from the values of documents.

pub(crate) mod bitmap;
pub(crate) mod cardinality;
pub(crate) mod digest;
pub(crate) mod geo;
pub(crate) mod hdr;
pub(crate) mod line;
pub(crate) mod matrix;
pub(crate) mod percentiles;
pub(crate) mod scripted;
pub(crate) mod sketch;
pub(crate) mod stats;
pub(crate) mod strings;
pub(crate) mod top;
pub(crate) mod weighted;

use serde_json::{Map, Value};

use super::value::{Format, java_double, number_json};

/// Makes room for one item per bucket.
#[inline]
pub(crate) fn grow<T: Clone + Default>(list: &mut Vec<T>, buckets: u32) {
    if list.len() < buckets as usize {
        list.resize(buckets as usize, T::default());
    }
}

/// Adds a number to an answer, and what the format makes of it.
pub(crate) fn put(json: &mut Map<String, Value>, name: &str, number: f64, format: &Format) {
    json.insert(name.to_string(), number_json(number));
    if let Some(text) = in_format(number, format) {
        json.insert(format!("{name}_as_string"), text);
    }
}

/// A number the way its field is written, in answers that have several.
pub(crate) fn in_format(number: f64, format: &Format) -> Option<Value> {
    match format {
        Format::Plain => None,
        Format::Boolean => Some((number != 0.0).into()),
        Format::Unsigned => Some(number_json(number)),
        // No moment is that far off.
        Format::Date(_) if number.abs() >= i64::MAX as f64 => Some(Value::Null),
        _ => as_text(number, format),
    }
}

/// The same where it is always text.
pub(crate) fn as_text(number: f64, format: &Format) -> Option<Value> {
    format.number(number).map(Value::String)
}

/// `null` for what is no number.
pub(crate) fn or_null(number: f64) -> Value {
    if number.is_finite() { number_json(number) } else { Value::Null }
}

/// A list of numbers by a number, as an object or a list.
pub(crate) fn by_number(list: &[(f64, f64)], keyed: bool, format: &Format) -> Value {
    if keyed {
        let mut out = Map::new();
        for (key, value) in list {
            let key = java_double(*key);
            if let Some(text) = as_text(*value, format).filter(|_| value.is_finite()) {
                out.insert(format!("{key}_as_string"), text);
            }
            out.insert(key, or_null(*value));
        }
        return Value::Object(out);
    }
    let one = |(key, value): &(f64, f64)| {
        let mut out = Map::new();
        out.insert("key".into(), number_json(*key));
        out.insert("value".into(), or_null(*value));
        if let Some(text) = as_text(*value, format).filter(|_| value.is_finite()) {
            out.insert("value_as_string".into(), text);
        }
        Value::Object(out)
    };
    list.iter().map(one).collect()
}
