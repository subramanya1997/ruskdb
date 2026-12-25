//! Reading the options of a request the way Elasticsearch does: numbers and
//! flags may be given as text, and errors say what was found instead.

use std::time::Duration;

use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value};

/// What a JSON parser calls the start of a value.
pub(crate) fn token(value: &Value) -> &'static str {
    match value {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

pub(crate) fn parsing(reason: impl Into<String>) -> Error {
    Problem::bad("parsing_exception", reason).into()
}

pub(crate) fn x_content(reason: impl Into<String>) -> Error {
    Problem::bad("x_content_parse_exception", reason).into()
}

/// An option nobody knows, or one that takes other kinds of values.
pub(crate) fn unknown_key(key: &str, value: &Value) -> Error {
    parsing(format!("Unknown key for a {} in [{key}].", token(value)))
}

fn not_a_number(text: &str) -> Problem {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\""))
}

pub(crate) fn object<'a>(what: &str, value: &'a Value) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| x_content(format!("[{what}] Expected START_OBJECT but was: {}", token(value))))
}

pub(crate) fn flag_text(text: &str) -> Result<bool> {
    match text {
        "" | "true" => Ok(true),
        "false" => Ok(false),
        other => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

pub(crate) fn flag(key: &str, value: &Value) -> Result<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::String(text) if !text.is_empty() => flag_text(text),
        Value::String(_) => {
            Err(Error::invalid("Failed to parse value [] as only [true] or [false] are allowed."))
        }
        other => Err(unknown_key(key, other)),
    }
}

/// A 32 bit number, which most options are.
pub(crate) fn int(key: &str, value: &Value) -> Result<i64> {
    let number = match value {
        Value::Number(n) => match n.as_i64() {
            Some(n) => n,
            None => n.as_f64().map(|n| n.trunc() as i64).unwrap_or(i64::MAX),
        },
        Value::String(text) => match text.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => return Err(not_a_number(text).into()),
        },
        other => return Err(unknown_key(key, other)),
    };
    match i32::try_from(number) {
        Ok(_) => Ok(number),
        Err(_) => Err(Problem::bad(
            "input_coercion_exception",
            format!("Numeric value ({number}) out of range of int (-2147483648 - 2147483647)"),
        )
        .into()),
    }
}

/// The same for an option in the URL.
pub(crate) fn int_text(name: &str, text: &str) -> Result<i64> {
    text.trim().parse::<i32>().map(i64::from).map_err(|_| {
        Problem::bad(
            "illegal_argument_exception",
            format!("Failed to parse int parameter [{name}] with value [{text}]"),
        )
        .because(not_a_number(text))
        .into()
    })
}

pub(crate) fn float(key: &str, value: &Value) -> Result<f32> {
    match value {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(f64::NAN) as f32),
        Value::String(text) => text.trim().parse().map_err(|_| not_a_number(text).into()),
        other => Err(unknown_key(key, other)),
    }
}

/// `10`, or `"10"` in the URL, that must not be negative.
pub(crate) fn size(n: i64) -> Result<usize> {
    usize::try_from(n)
        .map_err(|_| Error::invalid(format!("[size] parameter cannot be negative, found [{n}]")))
}

pub(crate) fn from(n: i64) -> Result<usize> {
    usize::try_from(n)
        .map_err(|_| Error::invalid(format!("[from] parameter cannot be negative but was [{n}]")))
}

/// `1m`, `30s`, `100ms`; `None` for `-1`, which is no limit.
pub fn time_value(setting: &str, text: &str) -> Result<Option<Duration>> {
    let given = text.trim().to_ascii_lowercase();
    let fails = |why: &str| {
        Error::invalid(format!(
            "failed to parse setting [{setting}] with value [{text}] as a time value: {why}"
        ))
    };
    if given == "-1" {
        return Ok(None);
    }
    if given == "0" {
        return Ok(Some(Duration::ZERO));
    }
    const UNITS: [(&str, u64); 7] = [
        ("nanos", 1),
        ("micros", 1_000),
        ("ms", 1_000_000),
        ("s", 1_000_000_000),
        ("m", 60_000_000_000),
        ("h", 3_600_000_000_000),
        ("d", 86_400_000_000_000),
    ];
    let in_unit = |(unit, nanos): &(&str, u64)| Some((given.strip_suffix(unit)?.trim(), *nanos));
    let Some((number, nanos)) = UNITS.iter().find_map(in_unit) else {
        return Err(fails("unit is missing or unrecognized"));
    };
    let number: i64 = number.parse().map_err(|_| {
        let fraction = number.parse::<f64>().is_ok_and(f64::is_finite);
        let why = if fraction { ", fractional time values are not supported" } else { "" };
        let cause = Problem::bad("number_format_exception", format!("For input string: \"{number}\""));
        Problem::bad("illegal_argument_exception", format!("failed to parse [{text}]{why}")).because(cause)
    })?;
    match u64::try_from(number) {
        Ok(number) => Ok(Some(Duration::from_nanos(number.saturating_mul(nanos)))),
        Err(_) => Err(fails("negative durations are not supported")),
    }
}

/// A name or a list of names.
pub(crate) fn names(key: &str, value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(name) => Ok(name.clone()),
                Value::Number(_) | Value::Bool(_) => Ok(java_text(item)),
                other => Err(unknown_key(key, other)),
            })
            .collect(),
        Value::String(name) => Ok(vec![name.clone()]),
        other => Err(unknown_key(key, other)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn numbers_and_flags_as_text() {
        assert_eq!(int("size", &json!("3")), Ok(3));
        assert_eq!(int("size", &json!(3.7)), Ok(3));
        assert!(int("size", &json!(3_000_000_000u64)).is_err());
        assert!(int("size", &json!("x")).unwrap_err().to_string().contains("For input string"));
        assert_eq!(flag("explain", &json!("true")), Ok(true));
        assert!(flag("explain", &json!("yes")).is_err());
        assert!(flag("explain", &json!(1)).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(time_value("timeout", "10ms"), Ok(Some(Duration::from_millis(10))));
        assert_eq!(time_value("timeout", "2 h"), Ok(Some(Duration::from_secs(7200))));
        assert_eq!(time_value("timeout", "-1"), Ok(None));
        for wrong in ["", "1", "x", "1x", "-5s", "1.5s", "99999999999999999999s"] {
            assert!(time_value("timeout", wrong).is_err(), "{wrong}");
        }
    }
}
