//! Moments as a query writes them: in the format of the field or of the
//! query, relative to now, and standing for a whole day or month where a
//! range ends.

use std::ops::Bound;

use ruskdb_common::{Error, Kind, Problem, Result, java_text};
use ruskdb_dates::{DateFormat, Locale, TimeZone, to_millis, to_nanos};
use ruskdb_split::{End, MappedField};
use serde_json::{Map, Value};

use super::options::{Options, illegal, on_shard, scalar_text, token, uncreated, unreadable};

/// The finest step between two values of a field, in nanoseconds.
fn step(field: &MappedField) -> i128 {
    if field.reading().kind == Kind::DateNanos { 1 } else { 1_000_000 }
}

/// Why a text is no date, the way a shard says it.
fn no_date(text: &str, format: &DateFormat, why: impl std::fmt::Display) -> Error {
    let what = format!("failed to parse date field [{text}] with format [{}]", format.pattern());
    let cause = Problem::bad("illegal_argument_exception", why.to_string());
    on_shard(Problem::bad("parse_exception", format!("{what}: [{why}]")).because(cause))
}

/// How the bounds of one range are read.
struct Reader<'a> {
    field: &'a MappedField,
    given: Option<DateFormat>,
    zone: Option<TimeZone>,
    now: i128,
    /// Indexes of the older formats take `2020-01-01` for its first moment
    /// at either end of a range.
    old: bool,
}

impl Reader<'_> {
    fn read(&self, value: &Value, round_up: bool) -> Result<i128> {
        let format = self.given.as_ref().unwrap_or(&self.field.reading().format);
        let text = match value {
            Value::Array(_) | Value::Object(_) => {
                return Err(unreadable(format!("[range] unknown token [{}]", token(value))));
            }
            // A number says when, whatever dates look like in this field.
            Value::Number(number) if self.given.is_none() && !self.old => match number.as_i64() {
                Some(millis) => {
                    let rest = if round_up { 999_999 } else { 0 };
                    return Ok(i128::from(millis) * 1_000_000 + rest);
                }
                None => number.to_string(),
            },
            other => scalar_text(other)?,
        };
        if let (None, Some(nanos)) = (&self.given, self.field.reading().counted_date(&text)) {
            return Ok(nanos);
        }
        let computed = text.starts_with("now") || text.contains("||");
        let round_up = round_up && (computed || !self.old);
        let read = format.date_math(&text, self.now, self.zone.as_ref(), round_up);
        read.map_err(|why| no_date(&text, format, why))
    }
}

/// The `time_zone` of a clause.
pub(crate) fn zone(options: &Options<'_>) -> Result<Option<TimeZone>> {
    let Some(id) = options.text("time_zone")? else { return Ok(None) };
    let zone = TimeZone::parse(&id).map_err(|why| {
        let cause = Problem::bad("zone_rules_exception", why.to_string());
        Problem::bad("illegal_argument_exception", why.to_string()).because(cause)
    });
    Ok(Some(zone?))
}

/// The ends of a range as they are given, in nanoseconds.
fn given(field: &MappedField, options: &Options<'_>, now: i128, old: bool) -> Result<(End, End)> {
    let given = match options.text("format")? {
        Some(pattern) => {
            let format = DateFormat::parse_pattern(&pattern).map_err(|why| illegal(why.to_string()))?;
            Some(format.with_locale(Locale::Root))
        }
        None => None,
    };
    let zone = zone(options)?;
    let reader = Reader { field, given, zone, now, old };
    let lower = match (options.get("gte"), options.get("gt")) {
        (Some(from), _) => Some((reader.read(from, false)?, true)),
        (None, Some(after)) => Some((reader.read(after, true)?, false)),
        (None, None) => None,
    };
    let upper = match (options.get("lte"), options.get("lt")) {
        (Some(to), _) => Some((reader.read(to, true)?, true)),
        (None, Some(before)) => Some((reader.read(before, false)?, false)),
        (None, None) => None,
    };
    Ok((lower, upper))
}

/// The same in milliseconds, for a field whose values are ranges of dates.
pub(crate) fn ends(field: &MappedField, options: &Options<'_>, now: i128) -> Result<(End, End)> {
    let (lower, upper) = given(field, options, now, false)?;
    if [lower, upper].into_iter().flatten().any(|(nanos, _)| to_millis(nanos).is_err()) {
        return Err(uncreated(Problem::bad("arithmetic_exception", "long overflow")));
    }
    let millis = |end: End| end.map(|(nanos, included)| (nanos.div_euclid(1_000_000), included));
    Ok((millis(lower), millis(upper)))
}

/// A moment that no document can have in the field, and why.
fn out_of_reach(field: &MappedField, (lower, upper): &(End, End)) -> Option<Problem> {
    let refused = |why: String| Problem::bad("illegal_argument_exception", why);
    [lower, upper].into_iter().flatten().find_map(|(nanos, _)| match step(field) {
        1 => to_nanos(*nanos).err().map(|why| refused(why.to_string())),
        _ => to_millis(*nanos).err().map(|why| {
            refused(why.to_string()).because(Problem::bad("arithmetic_exception", "long overflow"))
        }),
    })
}

/// The moments from the first to the last one that a range contains, as the
/// column holds them. Neither end is left out.
pub(crate) fn range(
    field: &MappedField,
    options: &Options<'_>,
    now: i128,
    old: bool,
) -> Result<(Bound<i64>, Bound<i64>)> {
    let ends = given(field, options, now, old)?;
    match out_of_reach(field, &ends) {
        Some(why) if !old => Err(on_shard(why)),
        _ => Ok(held(field, ends)),
    }
}

fn held(field: &MappedField, (lower, upper): (End, End)) -> (Bound<i64>, Bound<i64>) {
    let step = step(field);
    // What a field cuts off its values must not keep a bound from them.
    let whole = |(nanos, included): (i128, bool), next: i128| {
        nanos.div_euclid(step) * step + if included { 0 } else { next }
    };
    let (lower, upper) = (lower.map(|end| whole(end, step)), upper.map(|end| whole(end, -step)));
    let reading = field.reading();
    let (first, last) = (reading.date_of_count(i64::MIN), reading.date_of_count(i64::MAX));
    if lower.is_some_and(|lower| lower > last) || upper.is_some_and(|upper| upper < first) {
        // Beyond everything there is, so nothing is in it.
        return (Bound::Included(i64::MAX), Bound::Included(i64::MIN));
    }
    let count = |nanos| Bound::Included(reading.date_count(nanos));
    (lower.map_or(Bound::Unbounded, count), upper.map_or(Bound::Unbounded, count))
}

/// The first and the last moment of what `value` says, which is a whole day
/// if it names one and no time, as the column holds them.
pub(crate) fn period(field: &MappedField, value: &Value, now: i128) -> Result<(i64, i64)> {
    let both = Map::from_iter([("gte".to_string(), value.clone()), ("lte".to_string(), value.clone())]);
    let ends = given(field, &Options::of("term", &both), now, false)?;
    if let Some(why) = out_of_reach(field, &ends) {
        let reason = format!("failed to create query: {}", why.reason);
        return Err(on_shard(Problem::bad("query_shard_exception", reason).because(why)));
    }
    match held(field, ends) {
        (Bound::Included(first), Bound::Included(last)) => Ok((first, last)),
        _ => Err(illegal("value cannot be null")),
    }
}

/// The last moment of what `value` says, in nanoseconds.
pub(crate) fn end_of(field: &MappedField, value: &Value, now: i128) -> Result<i128> {
    let reader = Reader { field, given: None, zone: None, now, old: false };
    match value {
        Value::Array(_) | Value::Object(_) => reader.read(&java_text(value).into(), true),
        _ => reader.read(value, true),
    }
}

/// The moment `value` says, or the first one of the day or year it says, in
/// nanoseconds.
pub(crate) fn beginning(field: &MappedField, value: &Value, now: i128) -> Result<i128> {
    Reader { field, given: None, zone: None, now, old: false }.read(value, false)
}

/// The one moment `value` says, as an index of the older formats holds it.
/// `None` if no document can have it.
pub(crate) fn moment(field: &MappedField, value: &Value, now: i128) -> Result<Option<i64>> {
    let format = &field.reading().format;
    let text = scalar_text(value)?;
    let nanos = match field.reading().counted_date(&text) {
        Some(nanos) => nanos,
        None => format.date_math(&text, now, None, false).map_err(|why| no_date(&text, format, why))?,
    };
    Ok(field.reading().held_date(nanos).ok().map(|nanos| field.reading().date_count(nanos)))
}
