//! Moments as a query writes them: in the format of the field or of the
//! query, relative to now, and standing for a whole day or month where a
//! range ends.

use std::ops::Bound;

use ruskdb_common::{Error, FieldType, Kind, Problem, Result, java_text};
use ruskdb_dates::{DateFormat, Locale, TimeZone};
use ruskdb_split::{DocMapper, End, MappedField};
use serde_json::{Map, Value};
use tantivy::DateTime;
use tantivy::query::Occur;
use tantivy::query_grammar::{UserInputAst, UserInputBound, UserInputLeaf};
use tantivy::time::format_description::well_known::Rfc3339;

use super::options::{Options, illegal, on_shard, scalar_text, token, unreadable};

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
                Some(millis) => return Ok(i128::from(millis) * 1_000_000),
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

/// The ends of a range as they are given, in nanoseconds.
fn given(field: &MappedField, options: &Options<'_>, now: i128, old: bool) -> Result<(End, End)> {
    let given = match options.text("format")? {
        Some(pattern) => {
            let format = DateFormat::parse_pattern(&pattern).map_err(|why| illegal(why.to_string()))?;
            Some(format.with_locale(Locale::Root))
        }
        None => None,
    };
    let zone = match options.text("time_zone")? {
        Some(id) => Some(TimeZone::parse(&id).map_err(|why| {
            let cause = Problem::bad("zone_rules_exception", why.to_string());
            Problem::bad("illegal_argument_exception", why.to_string()).because(cause)
        })?),
        None => None,
    };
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
    let millis = |end: End| end.map(|(nanos, included)| (nanos.div_euclid(1_000_000), included));
    given(field, options, now, false).map(|(lower, upper)| (millis(lower), millis(upper)))
}

/// The moments from the first to the last one that a range contains, as the
/// column holds them. Neither end is left out.
pub(crate) fn range(
    field: &MappedField,
    options: &Options<'_>,
    now: i128,
    old: bool,
) -> Result<(Bound<i64>, Bound<i64>)> {
    let (lower, upper) = given(field, options, now, old)?;
    let step = step(field);
    // What a field cuts off its values must not keep a bound from them.
    let whole = |(nanos, included): (i128, bool), next: i128| {
        let nanos = nanos.div_euclid(step) * step + if included { 0 } else { next };
        Bound::Included(field.reading().date_count(nanos))
    };
    Ok((
        lower.map_or(Bound::Unbounded, |end| whole(end, step)),
        upper.map_or(Bound::Unbounded, |end| whole(end, -step)),
    ))
}

/// The first and the last moment of what `value` says, which is a whole day
/// if it names one and no time, as the column holds them.
pub(crate) fn period(field: &MappedField, value: &Value, now: i128) -> Result<(i64, i64)> {
    let both = Map::from_iter([("gte".to_string(), value.clone()), ("lte".to_string(), value.clone())]);
    match range(field, &Options::of("term", &both), now, false)? {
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

/// Has the dates in a query string stand for what the columns hold, written
/// the only way its parser reads them.
pub(crate) fn as_held(ast: UserInputAst, mapper: &DocMapper, now: i128) -> Result<UserInputAst> {
    let leaf = match ast {
        UserInputAst::Clause(clauses) => {
            let held = clauses.into_iter().map(|(occur, ast)| Ok((occur, as_held(ast, mapper, now)?)));
            return held.collect::<Result<_>>().map(UserInputAst::Clause);
        }
        UserInputAst::Boost(ast, boost) => {
            return Ok(UserInputAst::Boost(Box::new(as_held(*ast, mapper, now)?), boost));
        }
        UserInputAst::Leaf(leaf) => *leaf,
    };
    let is_date = |name: &Option<String>| {
        let field = mapper.mapped(name.as_deref()?)?;
        (field.field_type == FieldType::Date).then_some(field)
    };
    let written = |count: i64| {
        let date = DateTime::from_timestamp_nanos(count).into_utc();
        date.format(&Rfc3339).map_err(|why| Error::internal(why.to_string()))
    };
    let bound = |bound: Bound<i64>| {
        Ok::<_, Error>(match bound {
            Bound::Included(count) => UserInputBound::Inclusive(written(count)?),
            Bound::Excluded(count) => UserInputBound::Exclusive(written(count)?),
            Bound::Unbounded => UserInputBound::Unbounded,
        })
    };
    let within = |name: &str, (lower, upper): (Bound<i64>, Bound<i64>)| {
        let (field, lower, upper) = (Some(name.to_string()), bound(lower)?, bound(upper)?);
        Ok::<_, Error>(UserInputLeaf::Range { field, lower, upper }.into())
    };
    let one = |field: &MappedField, text: String| {
        let (first, last) = period(field, &text.into(), now)?;
        within(&field.name, (Bound::Included(first), Bound::Included(last)))
    };
    match leaf {
        UserInputLeaf::Literal(literal) => match is_date(&literal.field_name) {
            Some(field) if !literal.prefix => one(field, literal.phrase),
            _ => Ok(UserInputLeaf::Literal(literal).into()),
        },
        UserInputLeaf::Set { field, elements } => match is_date(&field) {
            Some(field) => {
                let any = elements.into_iter().map(|text| Ok((Some(Occur::Should), one(field, text)?)));
                any.collect::<Result<_>>().map(UserInputAst::Clause)
            }
            None => Ok(UserInputLeaf::Set { field, elements }.into()),
        },
        UserInputLeaf::Range { field, lower, upper } => match is_date(&field) {
            Some(field) => {
                let ends = [(lower, ["gte", "gt"]), (upper, ["lte", "lt"])];
                let given = ends.into_iter().filter_map(|(end, [with, without])| match end {
                    UserInputBound::Inclusive(text) => Some((with.to_string(), text.into())),
                    UserInputBound::Exclusive(text) => Some((without.to_string(), text.into())),
                    UserInputBound::Unbounded => None,
                });
                let given = Map::from_iter(given);
                within(&field.name, range(field, &Options::of("range", &given), now, false)?)
            }
            None => Ok(UserInputLeaf::Range { field, lower, upper }.into()),
        },
        other => Ok(other.into()),
    }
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
