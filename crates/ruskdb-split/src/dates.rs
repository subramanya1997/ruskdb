//! Reading dates in the format a field declares.

use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// What Elasticsearch reads dates with if a field does not say.
const DEFAULT: &str = "strict_date_optional_time||epoch_millis";

/// The format of a date field.
#[derive(Debug, Clone, PartialEq)]
pub struct DateFormat {
    pattern: String,
}

impl Default for DateFormat {
    fn default() -> Self {
        Self { pattern: DEFAULT.into() }
    }
}

impl std::fmt::Display for DateFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.pattern)
    }
}

impl DateFormat {
    pub fn parse(pattern: &str) -> Result<Self, String> {
        Ok(Self { pattern: pattern.to_string() })
    }

    /// Nanoseconds since the epoch.
    pub fn read(&self, value: &Value) -> Option<i64> {
        let seconds = self.pattern.split("||").any(|part| part == "epoch_second");
        let epoch = |n: f64| {
            let nanos = n * if seconds { 1e9 } else { 1e6 };
            (nanos.abs() < 9.2e18).then_some(nanos as i64)
        };
        match value {
            Value::String(s) => match iso(s) {
                Some(nanos) => Some(nanos),
                None => match s.parse::<i64>() {
                    Ok(n) => n.checked_mul(if seconds { 1_000_000_000 } else { 1_000_000 }),
                    Err(_) => None,
                },
            },
            Value::Number(n) => match n.as_i64() {
                Some(n) => n.checked_mul(if seconds { 1_000_000_000 } else { 1_000_000 }),
                None => n.as_f64().and_then(epoch),
            },
            _ => None,
        }
    }
}

/// An ISO 8601 date, with or without a time and an offset.
pub(crate) fn iso(text: &str) -> Option<i64> {
    let nanos = |t: OffsetDateTime| i64::try_from(t.unix_timestamp_nanos()).ok();
    if let Ok(t) = OffsetDateTime::parse(text, &Rfc3339) {
        return nanos(t);
    }
    if !text.is_ascii() || text.len() < 10 {
        return None;
    }
    let full = match text.split_once('T') {
        None => format!("{text}T00:00:00Z"),
        Some((date, time)) => {
            let at = time.find(['Z', '+', '-']).unwrap_or(time.len());
            let (clock, zone) = time.split_at(at);
            let zone = if zone.is_empty() { "Z" } else { zone };
            match clock.len() {
                2 => format!("{date}T{clock}:00:00{zone}"),
                5 => format!("{date}T{clock}:00{zone}"),
                _ => format!("{date}T{clock}{zone}"),
            }
        }
    };
    OffsetDateTime::parse(&full, &Rfc3339).ok().and_then(nanos)
}

/// A date as microseconds, in the default format.
pub fn parse_date_micros(v: &Value) -> Option<i64> {
    DateFormat::default().read(v).map(|nanos| nanos.div_euclid(1000))
}
