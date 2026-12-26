//! Reading the options of a request the way Elasticsearch does: numbers and
//! flags may be given as text, and errors say what was found instead.

use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
pub(crate) use ruskdb_common::{flag, flag_text, names, parsing, token, unknown_key};
use ruskdb_dates::{NotATime, time_in_nanos};
use serde_json::{Map, Value};

pub(crate) fn x_content(reason: impl Into<String>) -> Error {
    Problem::bad("x_content_parse_exception", reason).into()
}

fn not_a_number(text: &str) -> Problem {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\""))
}

pub(crate) fn object<'a>(what: &str, value: &'a Value) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| x_content(format!("[{what}] Expected START_OBJECT but was: {}", token(value))))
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
    if text.trim() == "-1" {
        return Ok(None);
    }
    let nanos = nanos(setting, text)?;
    Ok(Some(Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))))
}

/// The same in nanoseconds, of which there cannot be less than none.
pub fn nanos(setting: &str, text: &str) -> Result<u128> {
    let read = time_in_nanos(text).and_then(|nanos| u128::try_from(nanos).map_err(|_| NotATime::Negative));
    read.map_err(|why| {
        let reason = why.describe(text, setting);
        match why.number() {
            None => Error::invalid(reason),
            Some(number) => {
                Problem::bad("illegal_argument_exception", reason).because(not_a_number(number)).into()
            }
        }
    })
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
        for wrong in ["", "1", "x", "1x", "-5s", "1.5s", "99999999999999999999s", "1M", "1 M", "1m ", "-1m"] {
            assert!(time_value("timeout", wrong).is_err(), "{wrong}");
        }
    }
}
