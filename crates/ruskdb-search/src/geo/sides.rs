//! Boxes as requests write them.

use ruskdb_common::{Problem, java_text};
use ruskdb_geo::{Point, geohash_corners, is_point_list, read_unchecked};
use serde_json::{Map, Value};

use super::options::{no_point, off_the_earth};

/// Where a box ends. Not a number where that is not known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sides {
    pub top: f64,
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
}

impl Sides {
    /// The sides that are given one by one, by corners or as text.
    pub fn read(given: &Map<String, Value>) -> Result<Self, Problem> {
        let mut sides = Self { top: f64::NAN, left: f64::NAN, bottom: f64::NAN, right: f64::NAN };
        for (name, value) in given {
            let Sides { top, left, bottom, right } = &mut sides;
            let (lat, lon) = match name.as_str() {
                "wkt" if given.len() > 1 => {
                    return Err(no_point(
                        "failed to parse bounding box. Conflicting definition found using well-known text and \
                         explicit corners."
                            .into(),
                    ));
                }
                "wkt" => {
                    let text = value.as_str().and_then(box_of_text);
                    return text.ok_or_else(|| no_point("failed to parse WKT bounding box".into()));
                }
                "top" => (Some((top, true)), None),
                "bottom" => (Some((bottom, false)), None),
                "left" => (None, Some((left, false))),
                "right" => (None, Some((right, true))),
                "top_left" => (Some((top, true)), Some((left, false))),
                "top_right" => (Some((top, true)), Some((right, true))),
                "bottom_left" => (Some((bottom, false)), Some((left, false))),
                "bottom_right" => (Some((bottom, false)), Some((right, true))),
                other => {
                    let why = format!("failed to parse bounding box. unexpected field [{other}]");
                    return Err(no_point(why));
                }
            };
            let (low, high) = match (&lat, &lon) {
                (Some(_), Some(_)) => corner(value)?,
                _ => {
                    let number = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok());
                    let number = number.ok_or_else(|| {
                        let reason = format!("For input string: \"{}\"", java_text(value));
                        Problem::bad("number_format_exception", reason)
                    })?;
                    (Point::new(number, number), Point::new(number, number))
                }
            };
            if let Some((side, is_high)) = lat {
                *side = if is_high { high.lat } else { low.lat };
            }
            if let Some((side, is_high)) = lon {
                *side = if is_high { high.lon } else { low.lon };
            }
        }
        Ok(sides)
    }

    /// Whether all of them are known.
    pub fn are_known(&self) -> bool {
        [self.top, self.left, self.bottom, self.right].iter().all(|side| side.is_finite())
    }

    /// What is wrong with the first corner that is not on the earth.
    pub fn off_the_earth(&self) -> Option<(&'static str, f64)> {
        off_the_earth(Point::new(self.top, self.left))
            .or_else(|| off_the_earth(Point::new(self.bottom, self.right)))
    }
}

/// A corner of a box, twice. If it is a cell, the box begins and ends with
/// it: then these are the first and the last corner of the cell.
fn corner(value: &Value) -> Result<(Point, Point), Problem> {
    if let Value::String(text) = value
        && !text.contains(',')
        && !text.to_ascii_lowercase().contains("point")
    {
        return geohash_corners(text).map_err(|why| Problem::bad("illegal_argument_exception", why));
    }
    if value.as_array().is_some_and(|items| !is_point_list(items)) {
        return Err(no_point("numeric value expected".into()));
    }
    read_unchecked(value, false).map(|point| (point, point)).map_err(no_point)
}

/// `BBOX (left, right, top, bottom)`.
fn box_of_text(text: &str) -> Option<Sides> {
    let text = text.trim();
    let (name, rest) = text.split_at_checked(4)?;
    let inside = rest.trim().strip_prefix('(')?.strip_suffix(')')?;
    let numbers = inside.split(',').take(5).map(|number| number.trim().parse::<f64>().ok());
    let numbers: Vec<f64> = numbers.collect::<Option<_>>()?;
    match numbers[..] {
        [left, right, top, bottom] if name.eq_ignore_ascii_case("bbox") && top >= bottom => {
            Some(Sides { top, left, bottom, right })
        }
        _ => None,
    }
}
