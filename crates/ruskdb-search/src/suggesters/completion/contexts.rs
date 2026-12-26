//! The contexts that a request asks for.

use std::collections::BTreeMap;

use ruskdb_common::{
    CompletionOptions, Context, ContextKind, Error, Problem, Result, java_text, letters_of, token,
};
use ruskdb_geo::{Rules, geohash, geohash_neighbours, point_of_geohash, read_point};
use ruskdb_split::completion::{context_prefix, no_context};
use serde_json::{Map, Value};

use super::walk::{Effort, Terms, after};
use crate::aggs::options::problem_of;
use crate::request::parse::{int, x_content};
use crate::suggesters::refused;

/// Contexts that a request may name.
const MOST_ASKED: usize = 1000;
/// Letters that cells may have.
const MOST_LETTERS: usize = 12;

/// A context that somebody asks for.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Asked {
    /// Its place in the mapping.
    place: u8,
    value: String,
    /// Whether those that begin with it are meant as well.
    begins: bool,
    /// How much more what has it counts.
    boost: u32,
}

/// A context that a segment has and that was asked for.
#[derive(Debug, PartialEq)]
pub(super) struct Within {
    /// How its terms begin.
    pub start: Vec<u8>,
    pub place: u8,
    pub value: String,
    pub boost: u32,
}

fn unparsable(reason: String) -> Error {
    Problem::bad("parse_exception", reason).into()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice)
}

/// Reads the `contexts` of a request.
pub(super) fn asked(field: &str, options: &CompletionOptions, given: Option<&Value>) -> Result<Vec<Asked>> {
    let given = given.and_then(Value::as_object);
    if options.contexts.is_empty() {
        return match given {
            Some(_) => Err(refused(format!("suggester [{field}] doesn't expect any context"))),
            None => Ok(Vec::new()),
        };
    }
    let mut asked = Vec::new();
    for (name, values) in given.into_iter().flatten() {
        let place = options.contexts.iter().position(|context| context.name == *name);
        let place = place.ok_or_else(|| refused(no_context(name, options)))?;
        for value in items(values) {
            let context = &options.contexts[place];
            match context.kind {
                ContextKind::Category => asked.push(category(place as u8, value)?),
                ContextKind::Geo(letters) => cells(place as u8, context, letters, value, &mut asked)?,
            }
        }
        if asked.len() > MOST_ASKED {
            return Err(refused(format!("a suggestion takes at most {MOST_ASKED} contexts")));
        }
    }
    match asked.is_empty() {
        true => Err(refused("Missing mandatory contexts in context query")),
        false => Ok(asked),
    }
}

fn category(place: u8, value: &Value) -> Result<Asked> {
    let text = |value: &Value| match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(java_text(value)),
        _ => None,
    };
    let Value::Object(options) = value else {
        let reason = "category context must be an object, string, number or boolean";
        let value = text(value).ok_or_else(|| x_content(reason))?;
        return Ok(Asked { place, value, begins: false, boost: 1 });
    };
    let wrong = || x_content("category context must be a string, number or boolean");
    let mut asked = Asked { place, value: String::new(), begins: false, boost: 1 };
    let mut is_there = false;
    for (name, value) in options {
        match name.as_str() {
            "context" => {
                asked.value = text(value).ok_or_else(wrong)?;
                is_there = true;
            }
            "prefix" => asked.begins = ruskdb_common::flag(name, value)?,
            "boost" => {
                let boost = int(name, value).ok().and_then(|boost| u32::try_from(boost).ok());
                asked.boost = boost.filter(|boost| *boost > 0).ok_or_else(wrong)?;
            }
            _ => return Err(wrong()),
        }
    }
    if is_there { Ok(asked) } else { Err(unparsable("category must not be null".into())) }
}

/// The cells around a place. Those that are larger than the ones of the
/// field stand for all within them.
fn cells(place: u8, context: &Context, letters: usize, value: &Value, asked: &mut Vec<Asked>) -> Result<()> {
    let own = letters.min(MOST_LETTERS);
    let within = |why: Problem, name: &str| {
        let reason = format!("[{}] failed to parse field [{name}]", context.name);
        Error::from(Problem::bad("x_content_parse_exception", reason).because(why))
    };
    let (mut boost, mut precision, mut neighbours) = (1, own, None);
    let point = match value {
        Value::String(name) => point_of_geohash(name).map_err(|why| {
            Problem::bad("parse_exception", why.clone())
                .because(Problem::bad("illegal_argument_exception", why))
        })?,
        Value::Object(options) => {
            let mut point = Map::new();
            let mut given = None;
            for (name, value) in options {
                match name.as_str() {
                    "lat" | "lon" => _ = point.insert(name.clone(), value.clone()),
                    "context" if value.is_object() => given = Some(value),
                    "context" => {
                        let found = token(value);
                        let reason = format!("[geo] context doesn't support values of type: {found}");
                        return Err(x_content(reason));
                    }
                    "precision" => precision = levels(value).map_err(|why| within(why, name))?.min(own),
                    "neighbours" => {
                        let levels = items(value).iter().map(levels).collect::<Result<Vec<_>, _>>();
                        neighbours = Some(levels.map_err(|why| within(why, name))?);
                    }
                    "boost" => {
                        let given = int(name, value).map_err(|error| within(problem_of(error), name))?;
                        let given = u32::try_from(given).ok().filter(|boost| *boost > 0);
                        boost = given.ok_or_else(|| {
                            let why = "boost must be greater than 0";
                            within(Problem::bad("illegal_argument_exception", why), name)
                        })?;
                    }
                    _ => return Err(x_content(format!("[geo] unknown field [{name}]"))),
                }
            }
            let point = given.cloned().unwrap_or(Value::Object(point));
            if !["lat", "lon"].iter().all(|part| point.get(part).is_some()) {
                return Err(unparsable("geoPoint must not be null".into()));
            }
            read_point(&point, Rules { wraps: true, ..Rules::default() }).map_err(unparsable)?
        }
        _ => return Err(unparsable("geo context must be an object or string".into())),
    };
    let cell = geohash(point, precision);
    let around = |cell: &str| geohash_neighbours(cell).unwrap_or_default();
    let mut cells = Vec::new();
    match neighbours {
        None if precision == own => cells.extend(around(&cell)),
        None => {}
        Some(levels) => {
            for level in levels.into_iter().filter(|level| *level < precision) {
                let larger = &cell[..level];
                cells.extend(around(larger));
                cells.push(larger.to_string());
            }
        }
    }
    cells.push(cell);
    let new = |value: String| Asked { place, begins: value.len() < letters, value, boost };
    asked.extend(cells.into_iter().map(new));
    Ok(())
}

/// The letters of a cell, or of one as large as a distance.
fn levels(value: &Value) -> Result<usize, Problem> {
    let letters = letters_of(value)?;
    match value {
        Value::Number(_) if !(1..=MOST_LETTERS).contains(&letters) => {
            let reason = format!("precision must be between 1 and {MOST_LETTERS}");
            Err(Problem::bad("illegal_argument_exception", reason))
        }
        _ => Ok(letters.clamp(1, MOST_LETTERS)),
    }
}

/// The contexts of a segment that are asked for. Of several that a value
/// begins with, the longest says how much it counts.
pub(super) fn found(asked: &[Asked], terms: Terms<'_>, effort: &Effort) -> Result<Vec<Within>> {
    let mut longest: BTreeMap<(u8, &str), (bool, u32)> = BTreeMap::new();
    for Asked { place, value, begins, boost } in asked {
        let known = longest.entry((*place, value)).or_insert((false, 0));
        *known = (known.0 | begins, known.1.max(*boost));
    }
    let boost_of = |place: u8, value: &str| {
        let ends = (0..=value.len()).rev().filter(|end| value.is_char_boundary(*end));
        ends.filter_map(|end| longest.get(&(place, &value[..end]))).map(|(_, boost)| *boost).next()
    };
    let mut values: BTreeMap<(u8, String), u32> = BTreeMap::new();
    for ((place, value), (begins, boost)) in &longest {
        if !begins {
            values.insert((*place, value.to_string()), *boost);
            continue;
        }
        let start: Vec<u8> = std::iter::once(*place).chain(value.bytes()).collect();
        let mut from = start.clone();
        while let Some(term) = terms.first(&from, effort)? {
            let Some(end) =
                term.starts_with(&start).then(|| term.iter().skip(1).position(|b| *b == 0)).flatten()
            else {
                break;
            };
            let value = String::from_utf8_lossy(&term[1..=end]).into_owned();
            from = after(&term[..end + 2]);
            let boost = boost_of(*place, &value).unwrap_or(*boost);
            values.insert((*place, value), boost);
        }
    }
    let within = |((place, value), boost): ((u8, String), u32)| Within {
        start: context_prefix(place, value.as_bytes()),
        place,
        value,
        boost,
    };
    Ok(values.into_iter().map(within).collect())
}
