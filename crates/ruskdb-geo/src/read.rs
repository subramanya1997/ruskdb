//! The many ways to write a point in JSON.

use serde_json::{Map, Value};

use crate::Point;
use crate::geohash::point_of_geohash;
use crate::point::wrapped;

/// What is taken for a point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    /// It may have a height, of which nothing is made.
    pub takes_height: bool,
    /// Beyond the poles and the date line it goes on around the earth. Else
    /// it is refused.
    pub wraps: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self { takes_height: true, wraps: false }
    }
}

/// Whether a list is one point rather than several.
pub fn is_point_list(items: &[Value]) -> bool {
    items.first().is_some_and(Value::is_number)
}

/// What stands for one point each in a value of a document: a list is a point
/// or has several. Lists among several have to have numbers and nothing else.
/// The others are errors, whatever [`read_point`] makes of them.
pub fn points_in(value: &Value) -> impl Iterator<Item = Result<&Value, &Value>> {
    let several = match value {
        Value::Array(items) if !is_point_list(items) => Some(items),
        _ => None,
    };
    let alone = several.is_none().then_some(Ok(value));
    let is_wrong = |item: &Value| item.as_array().is_some_and(|items| !items.iter().all(Value::is_number));
    let each =
        several.into_iter().flatten().map(move |item| if is_wrong(item) { Err(item) } else { Ok(item) });
    alone.into_iter().chain(each)
}

/// What is wrong with such a list.
pub const NOT_NUMBERS: &str = "numeric value expected";

/// The one point that `value` stands for, or why it stands for none:
/// `{"lat": 1, "lon": 2}`, `"1,2"`, `[2, 1]`, `"POINT (2 1)"`, a geohash or
/// `{"type": "Point", "coordinates": [2, 1]}`.
pub fn read_point(value: &Value, rules: Rules) -> Result<Point, String> {
    let point = read_unchecked(value, rules.takes_height)?;
    if rules.wraps {
        return wrapped(point).ok_or_else(|| "cannot normalize the point - not a number".into());
    }
    within(point)
}

/// The same for a point that need not be on the earth.
pub fn read_unchecked(value: &Value, takes_height: bool) -> Result<Point, String> {
    let rules = Rules { takes_height, wraps: false };
    match value {
        Value::Object(object) => of_object(object, rules),
        Value::Array(items) => of_list(items, rules),
        Value::String(text) if text.to_ascii_lowercase().contains("point") => of_wkt(text, rules),
        Value::String(text) if text.contains(',') => of_text(text, rules),
        Value::String(text) => point_of_geohash(text),
        _ => Err("geo_point expected".into()),
    }
}

fn within(point: Point) -> Result<Point, String> {
    // Written so that it holds for what is not a number.
    if !(-90.0..=90.0).contains(&point.lat) {
        return Err(format!("illegal latitude value [{:?}]", point.lat));
    }
    if !(-180.0..=180.0).contains(&point.lon) {
        return Err(format!("illegal longitude value [{:?}]", point.lon));
    }
    Ok(point)
}

fn check_height(height: f64, rules: Rules) -> Result<(), String> {
    match rules.takes_height {
        true => Ok(()),
        false => Err(format!("found Z value [{height:?}] but [ignore_z_value] parameter is [false]")),
    }
}

pub(crate) fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    // Java takes the letter of a type at the end.
    let text = text.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(text);
    // Rust also reads names of numbers, such as "inf".
    let plain = |byte: u8| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-');
    text.bytes().all(plain).then(|| text.parse().ok()).flatten()
}

/// A number, or a text with one.
fn number(value: &Value, name: &str) -> Result<f64, String> {
    match value {
        Value::Number(number) => number.as_f64().ok_or_else(|| format!("{name} must be a number")),
        Value::String(text) => {
            parse_number(text).ok_or_else(|| format!("[{name}] must be a valid double value"))
        }
        _ => Err(format!("{name} must be a number")),
    }
}

fn of_text(text: &str, rules: Rules) -> Result<Point, String> {
    // Commas at the end are taken for nothing.
    let parts: Vec<&str> = text.trim_end_matches(',').split(',').take(4).collect();
    let part = |at: usize, name: &str| {
        let number = parts.get(at).and_then(|part| parse_number(part));
        number.ok_or_else(|| format!("{name} must be a number"))
    };
    if parts.len() > 3 {
        return Err(format!("failed to parse [{text}], expected 2 or 3 coordinates"));
    }
    let point = Point::new(part(0, "latitude")?, part(1, "longitude")?);
    if parts.len() == 3 {
        check_height(part(2, "z")?, rules)?;
    }
    Ok(point)
}

/// Here the longitude comes first.
fn of_list(items: &[Value], rules: Rules) -> Result<Point, String> {
    match items {
        [lon, lat, height @ ..] if height.len() < 2 => {
            let point = Point::new(number(lat, "latitude")?, number(lon, "longitude")?);
            if let [height] = height {
                check_height(number(height, "z")?, rules)?;
            }
            Ok(point)
        }
        [_, _, ..] => Err("[geo_point] field type does not accept > 3 dimensions".into()),
        _ => Err("[coordinates] must contain at least two values".into()),
    }
}

fn of_object(object: &Map<String, Value>, rules: Rules) -> Result<Point, String> {
    const KNOWN: [&str; 5] = ["lon", "lat", "z", "type", "coordinates"];
    if let Some(unknown) = object.keys().find(|key| !KNOWN.contains(&key.as_str())) {
        let known = KNOWN.join(", ");
        return Err(format!("field [{unknown}] not supported - must be one of: {known}"));
    }
    let [lon, lat, height, kind, coordinates] = KNOWN.map(|key| object.get(key));
    if kind.is_some_and(|kind| !kind.is_string()) {
        return Err("[type] must be a string".into());
    }
    match (lat, lon, coordinates) {
        (Some(_), Some(_), Some(_)) => Err("fields matching more than one point format".into()),
        (Some(lat), Some(lon), None) => {
            if let Some(height) = height {
                check_height(number(height, "z")?, rules)?;
            }
            Ok(Point::new(number(lat, "latitude")?, number(lon, "longitude")?))
        }
        (_, _, Some(coordinates)) => {
            match kind {
                Some(Value::String(kind)) if kind.eq_ignore_ascii_case("point") => {}
                Some(_) => return Err("[type] for geo_point can only be 'Point'".into()),
                None => return Err("Required [type]".into()),
            }
            of_list(coordinates.as_array().ok_or("[coordinates] must be an array")?, rules)
        }
        (Some(_), None, None) => Err("Required [lon]".into()),
        (None, Some(_), None) => Err("Required [lat]".into()),
        (None, None, None) if kind.is_some() => Err("Required [coordinates]".into()),
        (None, None, None) => Err("field must be either lat/lon, geohash string or type/coordinates".into()),
    }
}

/// `POINT (lon lat)`, which goes around nothing.
fn of_wkt(text: &str, rules: Rules) -> Result<Point, String> {
    let invalid = |why: &str| format!("Invalid WKT format: {why}");
    let text = text.trim();
    let end = text.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    if !name.eq_ignore_ascii_case("point") {
        let name = name.to_ascii_uppercase();
        return Err(format!("[geo_point] supports only POINT among WKT primitives, but found {name}"));
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(['Z', 'z']).map_or(rest, str::trim_start);
    if rest.eq_ignore_ascii_case("empty") {
        return Ok(Point::new(0.0, 0.0));
    }
    let inside = rest.strip_prefix('(').ok_or_else(|| invalid("expected EMPTY or ("))?;
    let (inside, _) = inside.split_once(')').ok_or_else(|| invalid("expected )"))?;
    let numbers: Vec<&str> = inside.split_whitespace().take(4).collect();
    let numbers: Option<Vec<f64>> = numbers.into_iter().map(parse_number).collect();
    match numbers.ok_or_else(|| invalid("expected number"))?[..] {
        [lon, lat] => within(Point::new(lat, lon)),
        [lon, lat, height] => {
            check_height(height, rules)?;
            within(Point::new(lat, lon))
        }
        _ => Err(invalid("expected two or three numbers")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const STRICT: Rules = Rules { takes_height: false, wraps: false };

    #[test]
    fn points_are_read_in_every_form() {
        for value in [
            json!({ "lat": 41.12, "lon": -71.34 }),
            json!({ "lat": "41.12", "lon": "-71.34", "z": 5 }),
            json!("41.12,-71.34"),
            json!(" 41.12 , -71.34,10 "),
            json!("41.12d,-7134e-2"),
            json!("41.12,-71.34,"),
            json!("41.12,-71.34,,,"),
            json!("41.12,-71.34,5,"),
            json!([-71.34, 41.12]),
            json!([-71.34, "41.12", 10]),
            json!("POINT (-71.34 41.12)"),
            json!(" point(-71.34 41.12 5)"),
            json!("POINT Z (-71.34 41.12 5)"),
            json!({ "type": "Point", "coordinates": [-71.34, 41.12] }),
            json!({ "type": "point", "coordinates": ["-71.34", 41.12, 7], "lat": 1 }),
            // Of no use here.
            json!({ "lat": 41.12, "lon": -71.34, "type": "x" }),
        ] {
            assert_eq!(read_point(&value, Rules::default()), Ok(Point::new(41.12, -71.34)), "{value}");
        }
        assert_eq!(read_point(&json!("u"), STRICT), Ok(Point::new(45.0, 0.0)));
        assert_eq!(read_point(&json!([180, -90]), STRICT), Ok(Point::new(-90.0, 180.0)));
    }

    #[test]
    fn a_list_is_one_point_or_several() {
        for (value, points, wrong) in [
            (json!([1, 2]), json!([[1, 2]]), json!([])),
            (json!([1, "2"]), json!([[1, "2"]]), json!([])),
            (json!([[1, 2], [3, 4]]), json!([[1, 2], [3, 4]]), json!([])),
            (json!(["1,2", { "lat": 1 }, [], null, 5]), json!(["1,2", { "lat": 1 }, [], null, 5]), json!([])),
            (json!([[1, "2"], ["1"], [[3, 4]], [5, 6]]), json!([[5, 6]]), json!([[1, "2"], ["1"], [[3, 4]]])),
            (json!("1,2"), json!(["1,2"]), json!([])),
            (json!([]), json!([]), json!([])),
        ] {
            let (fine, others): (Vec<_>, Vec<_>) = points_in(&value).partition(Result::is_ok);
            assert_eq!(json!(fine.into_iter().flatten().collect::<Vec<_>>()), points, "{value}");
            assert_eq!(
                json!(others.into_iter().filter_map(Result::err).collect::<Vec<_>>()),
                wrong,
                "{value}"
            );
        }
    }

    #[test]
    fn what_is_no_point_is_refused() {
        for value in [
            json!(5),
            json!(true),
            json!(null),
            json!({}),
            json!([]),
            json!([1]),
            json!([1, 2, 3, 4]),
            json!([1, null]),
            json!([1, [2]]),
            json!({ "lat": 1 }),
            json!({ "lon": 1 }),
            json!({ "lat": 1, "lon": 2, "x": 3 }),
            json!({ "lat": "a", "lon": 2 }),
            json!({ "lat": null, "lon": 2 }),
            json!({ "lat": 1, "lon": 2, "type": "Point", "coordinates": [1, 2] }),
            json!({ "type": "Point" }),
            json!({ "lat": 1, "lon": 2, "type": 5 }),
            json!({ "lat": 1, "lon": 2, "type": null }),
            json!({ "type": ["Point"], "coordinates": [1, 2] }),
            json!({ "coordinates": [1, 2] }),
            json!({ "type": "LineString", "coordinates": [[1, 2], [3, 4]] }),
            json!("1,2,3,4"),
            json!("NaN,1"),
            json!("inf,1"),
            json!("0x10,1"),
            json!("abc,1"),
            json!("1,"),
            json!(","),
            json!("1,,2"),
            json!(",1,2"),
            json!("1,2, "),
            json!("1,2,3,4,"),
            json!("POINT(1,2)"),
            json!("POINT(1 2"),
            json!("POINT(1 2 3 4)"),
            json!("POINT 1 2"),
            json!("MULTIPOINT(1 2)"),
            json!("LINESTRING(0 0,1 1)"),
        ] {
            assert!(read_point(&value, Rules { wraps: true, ..Rules::default() }).is_err(), "{value}");
        }
        for value in
            [json!([1, 2, 3]), json!("1,2,3"), json!("POINT(1 2 3)"), json!({ "lat": 1, "lon": 2, "z": 3 })]
        {
            assert!(read_point(&value, STRICT).unwrap_err().contains("[ignore_z_value]"), "{value}");
        }
    }

    #[test]
    fn points_beyond_the_ends_are_refused_or_go_around() {
        let wraps = Rules { wraps: true, ..Rules::default() };
        for (value, wrapped) in [
            (json!({ "lat": 91, "lon": 2 }), Some(Point::new(89.0, -178.0))),
            (json!([181, 1]), Some(Point::new(1.0, -179.0))),
            // Not in this form.
            (json!("POINT(200 1)"), None),
        ] {
            assert!(read_point(&value, STRICT).is_err(), "{value}");
            assert_eq!(read_point(&value, wraps).ok(), wrapped, "{value}");
        }
    }
}
