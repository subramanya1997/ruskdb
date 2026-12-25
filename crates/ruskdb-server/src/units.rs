//! Sizes and durations as people read and write them.

use std::fmt::Write;

use ruskdb_common::{Error, Result};
use serde_json::{Map, Value};

const SIZES: [(&str, u64); 6] =
    [("pb", 1 << 50), ("tb", 1 << 40), ("gb", 1 << 30), ("mb", 1 << 20), ("kb", 1 << 10), ("b", 1)];

/// In nanoseconds.
const TIMES: [(&str, u128); 7] = [
    ("d", 86_400_000_000_000),
    ("h", 3_600_000_000_000),
    ("m", 60_000_000_000),
    ("s", 1_000_000_000),
    ("ms", 1_000_000),
    ("micros", 1_000),
    ("nanos", 1),
];

/// `6251` as `6.1kb`: in the largest unit there is at least one of, with one
/// decimal, cut off rather than rounded.
fn in_largest(amount: u128, units: impl Iterator<Item = (&'static str, u128)>) -> String {
    let mut last = "";
    for (unit, size) in units {
        last = unit;
        if amount >= size {
            let tenths = amount % size * 10 / size;
            let mut out = (amount / size).to_string();
            if tenths > 0 {
                let _ = write!(out, ".{tenths}");
            }
            return out + unit;
        }
    }
    format!("0{last}")
}

pub fn size_text(bytes: u64) -> String {
    in_largest(bytes.into(), SIZES.iter().map(|(unit, size)| (*unit, u128::from(*size))))
}

pub fn time_text(nanos: u128) -> String {
    match nanos {
        0 => "0s".into(),
        _ => in_largest(nanos, TIMES.into_iter()),
    }
}

/// How many bytes there are in a unit, which may be written without the `b`.
pub fn size_unit(name: &str) -> Option<u64> {
    let name = name.to_ascii_lowercase();
    let is_it = |unit: &str| unit == name || unit.len() == 2 && unit[..1] == name;
    SIZES.iter().find(|(unit, _)| is_it(unit)).map(|(_, size)| *size)
}

/// How many nanoseconds there are in a unit.
pub fn time_unit(name: &str) -> Option<u128> {
    TIMES.iter().find(|(unit, _)| *unit == name).map(|(_, size)| *size)
}

/// The same for a unit as it is written after a number, in either case. But
/// `M` is not `m`: elsewhere it stands for a month, and whoever wants to keep
/// something for `6M` does not mean six minutes.
pub fn unit_of_time(text: &str) -> Option<u128> {
    if text == "M" { None } else { time_unit(&text.to_ascii_lowercase()) }
}

/// `5gb` in bytes, for the parameter or setting `name`.
pub fn parse_size(name: &str, text: &str) -> Result<u64> {
    let refuse = |why: &str| {
        let what = format!("failed to parse setting [{name}] with value [{text}] as a size in bytes");
        Err(Error::invalid(format!("{what}: {why}")))
    };
    let trimmed = text.trim();
    if trimmed == "0" {
        return Ok(0);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let Some(unit) = size_unit(trimmed[digits..].trim()) else {
        return refuse("unit is missing or unrecognized");
    };
    match trimmed[..digits].parse::<u64>().ok().and_then(|number| number.checked_mul(unit)) {
        Some(bytes) => Ok(bytes),
        None => refuse("failed to parse the number"),
    }
}

/// `30s` in nanoseconds, for the parameter or setting `name`.
pub fn parse_time(name: &str, text: &str) -> Result<u128> {
    let refuse = |why: &str| {
        let what = format!("failed to parse setting [{name}] with value [{text}] as a time value");
        Err(Error::invalid(format!("{what}: {why}")))
    };
    let trimmed = text.trim();
    if trimmed == "0" {
        return Ok(0);
    }
    if trimmed.starts_with('-') {
        return refuse("negative durations are not supported");
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let Some(unit) = unit_of_time(&trimmed[digits..]) else {
        return refuse("unit is missing or unrecognized");
    };
    match trimmed[..digits].parse::<u64>() {
        Ok(number) => Ok(u128::from(number) * unit),
        Err(_) => refuse("failed to parse the number"),
    }
}

/// Adds to every number of bytes or milliseconds in `value` the same for
/// people to read: `size` next to `size_in_bytes`.
pub fn add_readable(value: &mut Value) {
    match value {
        Value::Array(list) => list.iter_mut().for_each(add_readable),
        Value::Object(fields) => {
            let mut readable = Map::new();
            for (name, value) in fields.iter_mut() {
                add_readable(value);
                let Some(number) = value.as_u64() else { continue };
                if let Some(name) = name.strip_suffix("_in_bytes") {
                    readable.insert(name.into(), size_text(number).into());
                } else if let Some(name) = name.strip_suffix("_in_millis") {
                    readable.insert(name.into(), time_text(u128::from(number) * 1_000_000).into());
                }
            }
            for (name, text) in readable {
                fields.entry(name).or_insert(text);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn there_and_back() {
        for (bytes, text) in [
            (0, "0b"),
            (1023, "1023b"),
            (1024, "1kb"),
            (6251, "6.1kb"),
            (2047, "1.9kb"),
            (u64::MAX, "16383.9pb"),
        ] {
            assert_eq!(size_text(bytes), text);
        }
        for (millis, text) in
            [(0, "0s"), (7, "7ms"), (1500, "1.5s"), (90_000, "1.5m"), (86_400_000 * 40, "40d")]
        {
            assert_eq!(time_text(millis * 1_000_000), text);
        }
        assert_eq!(parse_time("timeout", "30s").unwrap(), 30_000_000_000);
        for bad in ["5M", "", "s", "30", "-1s", "1é", "99999999999999999999s"] {
            assert!(parse_time("timeout", bad).is_err(), "{bad}");
        }
        assert_eq!(parse_size("max_size", "5gb").unwrap(), 5 << 30);
        assert_eq!(parse_size("max_size", " 10B ").unwrap(), 10);
        for bad in ["", "5", "gb", "-1b", "1.5gb", "1é", "20000pb"] {
            assert!(parse_size("max_size", bad).is_err(), "{bad}");
        }
        let units = ["kb", "K", "b", "x", ""].map(size_unit);
        assert_eq!(units, [Some(1024), Some(1024), Some(1), None, None]);
        let mut value = json!({ "a": [{ "size_in_bytes": 1024 }], "time_in_millis": 5 });
        add_readable(&mut value);
        let readable =
            json!({ "a": [{ "size_in_bytes": 1024, "size": "1kb" }], "time_in_millis": 5, "time": "5ms" });
        assert_eq!(value, readable);
    }
}
