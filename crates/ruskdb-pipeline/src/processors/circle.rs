//! `circle`: makes polygons of circles, which no index can hold.

use ruskdb_geo::haversine;

use super::{Made, Processor};
use crate::config::{Options, wrapped_illegal, wrong};
use crate::document::Document;
use crate::error::{Result, illegal};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::{Map, Value};

const MOST_SIDES: f64 = 1000.0;
/// Steps in which a corner on the earth is searched for. Circles that have
/// one need fewer.
const MOST_STEPS: usize = 200;

#[derive(Debug)]
struct Circle {
    field: Path,
    target: Path,
    ignore_missing: bool,
    /// How far the middle of a side may be from the circle.
    error: f64,
    /// Whether it is one on the earth, in degrees and metres.
    is_geo: bool,
}

pub fn circle(options: &mut Options, _: &mut Making) -> Made {
    let field = Path::new(&options.text("field")?)?;
    let target = options.text_if_any("target_field")?.map(|name| Path::new(&name)).transpose()?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let error = options.needed("error_distance")?.show();
    let error = error.parse::<f64>().map_err(|_| {
        wrong("error_distance", format!("property cannot be converted to a double [{error}]"))
    })?;
    let shape = options.text("shape_type")?;
    let is_geo = match shape.to_ascii_lowercase().as_str() {
        "shape" => false,
        "geo_shape" => true,
        _ => {
            let reason = format!("illegal [shape_type] value [{shape}]. valid values are [SHAPE, GEO_SHAPE]");
            return Err(wrapped_illegal(illegal(reason)));
        }
    };
    let target = target.unwrap_or_else(|| field.clone());
    Ok(Box::new(Circle { field, target, ignore_missing, error, is_geo }))
}

struct Round {
    x: f64,
    y: f64,
    radius: f64,
}

/// Reads `CIRCLE (x y radius)`. There may be a height behind the radius,
/// which counts for nothing.
fn from_text(text: &str) -> Option<Round> {
    let text = text.trim();
    let rest = text.get(6..).filter(|_| text.as_bytes()[..6].eq_ignore_ascii_case(b"circle"))?.trim_start();
    let rest = rest.strip_prefix(['z', 'Z']).unwrap_or(rest).trim();
    let numbers = rest.strip_prefix('(')?.strip_suffix(')')?;
    let numbers: Vec<f64> = numbers.split_whitespace().map(|it| it.parse().ok()).collect::<Option<_>>()?;
    match numbers[..] {
        [x, y, radius] | [x, y, radius, _] => Some(Round { x, y, radius }),
        _ => None,
    }
}

/// The units a radius can have, in metres. Longer names come first.
const UNITS: [(&str, f64); 20] = [
    ("nauticalmiles", 1852.0),
    ("centimeters", 0.01),
    ("millimeters", 0.001),
    ("kilometers", 1000.0),
    ("meters", 1.0),
    ("miles", 1609.344),
    ("yards", 0.9144),
    ("feet", 0.3048),
    ("inch", 0.0254),
    ("NM", 1852.0),
    ("nmi", 1852.0),
    ("mi", 1609.344),
    ("yd", 0.9144),
    ("ft", 0.3048),
    ("in", 0.0254),
    ("km", 1000.0),
    ("cm", 0.01),
    ("mm", 0.001),
    ("m", 1.0),
    ("", 1.0),
];

/// Reads a circle as GeoJSON would have it, if it had circles.
fn from_object(object: &Map) -> Option<Round> {
    if !object.keys().all(|key| matches!(key.as_str(), "type" | "coordinates" | "radius")) {
        return None;
    }
    let is_circle = object.get("type")?.as_str()?.eq_ignore_ascii_case("circle");
    let radius = object.get("radius")?.as_str().filter(|_| is_circle)?.trim();
    let (unit, metres) = UNITS.iter().find(|(unit, _)| radius.ends_with(unit))?;
    let radius = radius[..radius.len() - unit.len()].trim_end().parse::<f64>().ok()? * metres;
    let Value::List(place) = object.get("coordinates")? else { return None };
    let number = |value: &Value| match value {
        Value::Str(_) | Value::Null | Value::Bool(_) => None,
        number => number.show().parse::<f64>().ok(),
    };
    let place: Vec<f64> = place.iter().map(number).collect::<Option<_>>()?;
    match place[..] {
        [x, y] | [x, y, _] => Some(Round { x, y, radius }),
        _ => None,
    }
}

/// Puts the corners of a polygon down.
type Writer = fn(&[(f64, f64)]) -> Value;

impl Circle {
    /// The sides it takes for none to be too far from the circle.
    fn sides(&self, radius: f64) -> usize {
        let sides = (std::f64::consts::TAU / (1.0 - self.error / radius).acos()).ceil();
        // An error larger than the circle leaves no number at all.
        if sides.is_nan() { 4 } else { sides.clamp(4.0, MOST_SIDES) as usize }
    }

    /// The corners of the polygon, the first of them again at the end.
    fn corners(&self, round: &Round) -> Result<Vec<(f64, f64)>> {
        let sides = self.sides(round.radius);
        let corner = |at: usize| {
            let angle = (at as f64 * (360.0 / sides as f64)).to_radians();
            match self.is_geo {
                true => on_earth(round, angle),
                false => Ok((round.x + round.radius * angle.cos(), round.y + round.radius * angle.sin())),
            }
        };
        let mut corners = (0..sides).map(corner).collect::<Result<Vec<_>>>()?;
        corners.push(corners[0]);
        Ok(corners)
    }

    fn is_valid(&self, round: &Round) -> bool {
        let is_finite = [round.x, round.y, round.radius].iter().all(|number| number.is_finite());
        let is_there = !self.is_geo || (round.x.abs() <= 180.0 && round.y.abs() <= 90.0);
        is_finite && is_there && round.radius >= 0.0
    }
}

/// Where a line from the middle meets the circle, to ten centimetres: goes
/// there in steps that are half as long after each turn. That does not come
/// to an end for every circle, so there is one to the steps.
fn on_earth(round: &Round, angle: f64) -> Result<(f64, f64)> {
    let (mut factor, mut step, mut before) = (2.0, 1.0, None);
    for _ in 0..MOST_STEPS {
        let place = (round.x + angle.cos() * factor, round.y + angle.sin() * factor);
        let far = haversine(round.y, round.x, place.1, place.0) - round.radius;
        if far.abs() < 0.1 && place.1.abs() <= 90.0 {
            return Ok(place);
        }
        let is_outside = far > 0.0;
        factor += if is_outside { -step } else { step };
        if before.is_some_and(|before| before != is_outside) {
            step /= 2.0;
        }
        before = Some(is_outside);
    }
    Err(illegal("the circle is too large, or a pole is in it"))
}

fn as_text(corners: &[(f64, f64)]) -> Value {
    let corners = corners.iter().map(|(x, y)| format!("{} {}", number(*x).show(), number(*y).show()));
    format!("POLYGON (({}))", corners.collect::<Vec<_>>().join(", ")).into()
}

fn number(number: f64) -> Value {
    Value::Double(number)
}

fn as_object(corners: &[(f64, f64)]) -> Value {
    let corners = corners.iter().map(|(x, y)| Value::List(vec![number(*x), number(*y)])).collect();
    let rings = Value::List(vec![Value::List(corners)]);
    Value::Map(Map::from([("type".to_string(), "Polygon".into()), ("coordinates".to_string(), rings)]))
}

impl Processor for Circle {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let name = &self.field.text;
        let value = match document.get(&self.field) {
            Ok(Value::Null) | Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Ok(Value::Null) => {
                return Err(illegal(format!("field [{name}] is null, cannot process it.")).into());
            }
            Ok(value) => value,
            Err(why) => return Err(why.into()),
        };
        let (round, write): (_, Writer) = match value {
            Value::Str(text) => (from_text(text), as_text),
            Value::Map(object) => (from_object(object), as_object),
            _ => {
                let reason = format!("field [{name}] must be a WKT Circle or a GeoJSON Circle value");
                return Err(illegal(reason).into());
            }
        };
        let round = round.filter(|round| self.is_valid(round));
        let round = round.ok_or_else(|| illegal("invalid circle definition"))?;
        document.set(&self.target, write(&self.corners(&round)?))?;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circle(error: f64, is_geo: bool) -> Circle {
        let field = Path::new("f").unwrap();
        Circle { target: field.clone(), field, ignore_missing: false, error, is_geo }
    }

    #[test]
    fn circles_become_polygons() {
        let round = from_text("circle Z(30 10 40 5)").unwrap();
        // The corners that Elasticsearch finds.
        let corners = circle(28.0, true).corners(&round).unwrap();
        assert_eq!(
            as_text(&corners),
            "POLYGON ((30.000365257263184 10.0, 30.000111397193788 10.00034284530941, 29.999706043744222 \
             10.000213571721195, 29.999706043744222 9.999786428278805, 30.000111397193788 9.99965715469059, \
             30.000365257263184 10.0))"
                .into()
        );
        assert_eq!(circle(5.0, false).sides(40.0), 13);
        assert_eq!([0.0, -1.0, 100.0].map(|error| circle(error, false).sides(40.0)), [1000, 4, 4]);
    }

    #[test]
    fn no_circle_takes_long() {
        let started = std::time::Instant::now();
        let error = circle(1e-9, true);
        for (y, radius) in [(89.9, 4e5), (10.0, 1e9), (0.0, 1.8e7), (0.0, 0.0), (90.0, 5.0), (89.5, 10.0)] {
            let done = error.corners(&Round { x: 30.0, y, radius });
            assert_eq!(done.is_ok(), radius < 1e5 && y < 90.0, "{y} {radius}");
        }
        assert!(started.elapsed().as_secs() < 5);
        for broken in
            ["", "x", "CIRCLE", "CIRCLE ()", "CIRCLE (1 2)", "CIRCLE (1 2 3", "ÜÜÜÜ (1 2 3)", "POINT (1 2)"]
        {
            assert!(from_text(broken).is_none(), "{broken}");
        }
        let valid = |text: &str| error.is_valid(&from_text(text).unwrap());
        assert!(valid("CIRCLE (30 90 5)") && !valid("CIRCLE (30 91 5)"));
        assert!(!valid("CIRCLE (30 10 -5)") && !valid("CIRCLE (30 NaN 5)") && !valid("CIRCLE (30 10 1e999)"));
    }
}
