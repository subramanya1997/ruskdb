//! What requests say about points and distances in more than one place.

use ruskdb_common::{Problem, Result};
use ruskdb_geo::{Point, metres_in, read_unchecked, wrapped};
use serde_json::Value;

use crate::query::illegal;

/// What becomes of a point beyond the poles or the date line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Beyond {
    /// `STRICT`: the request is refused.
    IsRefused,
    /// `COERCE`: it goes on around the earth.
    GoesAround,
    /// `IGNORE_MALFORMED`: it is taken as it is, by those who can.
    IsTaken,
}

impl Beyond {
    pub fn parse(text: &str) -> Result<Self> {
        match text.to_ascii_uppercase().as_str() {
            "STRICT" => Ok(Self::IsRefused),
            "COERCE" => Ok(Self::GoesAround),
            "IGNORE_MALFORMED" => Ok(Self::IsTaken),
            _ => Err(illegal(format!(
                "operator needs to be either [COERCE, IGNORE_MALFORMED, STRICT], but not [{text}]"
            ))),
        }
    }
}

/// What is wrong with a point that is not on the earth, by its latitude or
/// its longitude.
pub(crate) fn off_the_earth(point: Point) -> Option<(&'static str, f64)> {
    // Written so that it holds for what is not a number.
    if !(-90.0..=90.0).contains(&point.lat) {
        return Some(("latitude", point.lat));
    }
    if !(-180.0..=180.0).contains(&point.lon) {
        return Some(("longitude", point.lon));
    }
    None
}

/// The error for such a point where it was not refused at first.
pub(crate) fn invalid((what, value): (&str, f64)) -> String {
    let most = if what == "latitude" { 90.0 } else { 180.0 };
    format!("invalid {what} {value:?}; must be between -{most:?} and {most:?}")
}

pub(crate) fn around(point: Point) -> Result<Point> {
    wrapped(point).ok_or_else(|| illegal("cannot normalize the point - not a number"))
}

/// The metres in one of a unit.
pub(crate) fn unit(name: &str) -> Result<f64> {
    metres_in(name).ok_or_else(|| illegal(format!("No distance unit match [{name}]")))
}

/// `distance_type`: whether the earth is taken to be flat.
pub(crate) fn is_plane(name: &str) -> Result<bool> {
    match name.to_ascii_lowercase().as_str() {
        "plane" => Ok(true),
        "arc" => Ok(false),
        _ => Err(illegal(format!("No geo distance for [{name}]"))),
    }
}

/// A point as a request gives it, which may be off the earth.
pub(crate) fn asked_point(value: &Value) -> Result<Point, Problem> {
    read_unchecked(value, false).map_err(|why| match why.starts_with("found Z value") {
        true => no_point(format!("Exception parsing coordinates: {why}")),
        false => no_point(why),
    })
}

/// A point cannot be read.
pub(crate) fn no_point(why: String) -> Problem {
    Problem::bad("parse_exception", why)
}
