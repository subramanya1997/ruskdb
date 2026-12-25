//! The many ways to write a point in JSON.

use serde_json::{Map, Value};

use crate::geohash::point_of_geohash;
use crate::point::wrapped;
use crate::{Place, Point};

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

/// How points of one kind are written.
struct Words {
    kind: &'static str,
    /// What an object calls the way to the right and the way up.
    keys: [&'static str; 2],
    /// What errors call them.
    names: [&'static str; 2],
    /// Whether a text has the way up first.
    up_first: bool,
    /// What an object has to have.
    forms: &'static str,
}

const EARTH: Words = Words {
    kind: "geo_point",
    keys: ["lon", "lat"],
    names: ["longitude", "latitude"],
    up_first: true,
    forms: "lat/lon, geohash string or type/coordinates",
};

const FLAT: Words = Words {
    kind: "point",
    keys: ["x", "y"],
    names: ["x", "y"],
    up_first: false,
    forms: "x/y or type/coordinates",
};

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
    if let Value::String(text) = value
        && !is_wkt(text)
        && !text.contains(',')
    {
        return point_of_geohash(text);
    }
    EARTH.read(value, rules).map(point)
}

/// The place on a flat map that `value` stands for, or why it stands for
/// none: `{"x": 1, "y": 2}`, `"1,2"`, `[1, 2]`, `"POINT (1 2)"` or
/// `{"type": "Point", "coordinates": [1, 2]}`.
pub fn read_place(value: &Value, takes_height: bool) -> Result<Place, String> {
    if let Value::String(text) = value
        && !is_wkt(text)
        && !text.contains(',')
    {
        let symbol = text.chars().next().map_or("no symbol".into(), |c| format!("unsupported symbol [{c}]"));
        return Err(format!("{symbol} in point [{text}]"));
    }
    let place = FLAT.read(value, Rules { takes_height, wraps: false })?;
    for number in [place.x, place.y] {
        // An index holds them as short floating point numbers.
        if !(number as f32).is_finite() {
            let most = f64::from(f32::MAX);
            return Err(format!("invalid value {number:?}; must be between {:?} and {most:?}", -most));
        }
    }
    Ok(place)
}

fn is_wkt(text: &str) -> bool {
    text.to_ascii_lowercase().contains("point")
}

fn point(place: Place) -> Point {
    Point::new(place.y, place.x)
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

impl Words {
    fn read(&self, value: &Value, rules: Rules) -> Result<Place, String> {
        match value {
            Value::Object(object) => self.of_object(object, rules),
            Value::Array(items) => self.of_list(items, rules),
            Value::String(text) if is_wkt(text) => self.of_wkt(text, rules),
            Value::String(text) => self.of_text(text, rules),
            _ => Err(format!("{} expected", self.kind)),
        }
    }

    fn of_text(&self, text: &str, rules: Rules) -> Result<Place, String> {
        // Commas at the end are taken for nothing.
        let parts: Vec<&str> = text.trim_end_matches(',').split(',').take(4).collect();
        let part = |at: usize, name: &str| {
            let number = parts.get(at).and_then(|part| parse_number(part));
            number.ok_or_else(|| format!("{name} must be a number"))
        };
        if parts.len() > 3 {
            return Err(format!("failed to parse [{text}], expected 2 or 3 coordinates"));
        }
        let [right, up] = self.names;
        let place = match self.up_first {
            true => {
                let y = part(0, up)?;
                Place::new(part(1, right)?, y)
            }
            false => Place::new(part(0, right)?, part(1, up)?),
        };
        if parts.len() == 3 {
            check_height(part(2, "z")?, rules)?;
        }
        Ok(place)
    }

    /// Here the way to the right always comes first.
    fn of_list(&self, items: &[Value], rules: Rules) -> Result<Place, String> {
        let [right, up] = self.names;
        match items {
            [x, y, height @ ..] if height.len() < 2 => {
                let place = Place::new(number(x, right)?, number(y, up)?);
                if let [height] = height {
                    check_height(number(height, "z")?, rules)?;
                }
                Ok(place)
            }
            [_, _, ..] => Err(format!("[{}] field type does not accept > 3 dimensions", self.kind)),
            _ => Err("[coordinates] must contain at least two values".into()),
        }
    }

    fn of_object(&self, object: &Map<String, Value>, rules: Rules) -> Result<Place, String> {
        let [right, up] = self.keys;
        let known = [right, up, "z", "type", "coordinates"];
        if let Some(unknown) = object.keys().find(|key| !known.contains(&key.as_str())) {
            let known = known.join(", ");
            return Err(format!("field [{unknown}] not supported - must be one of: {known}"));
        }
        let [x, y, height, kind, coordinates] = known.map(|key| object.get(key));
        if kind.is_some_and(|kind| !kind.is_string()) {
            return Err("[type] must be a string".into());
        }
        match (x, y, coordinates) {
            (Some(_), Some(_), Some(_)) => Err("fields matching more than one point format".into()),
            (Some(x), Some(y), None) => {
                if let Some(height) = height {
                    check_height(number(height, "z")?, rules)?;
                }
                Ok(Place::new(number(x, self.names[0])?, number(y, self.names[1])?))
            }
            (_, _, Some(coordinates)) => {
                match kind {
                    Some(Value::String(kind)) if kind.eq_ignore_ascii_case("point") => {}
                    Some(_) => return Err(format!("[type] for {} can only be 'Point'", self.kind)),
                    None => return Err("Required [type]".into()),
                }
                // They say nothing here, but have to be right.
                for (alone, name) in [(x, right), (y, up), (height, "z")] {
                    alone.map(|value| number(value, name)).transpose()?;
                }
                self.of_list(coordinates.as_array().ok_or("[coordinates] must be an array")?, rules)
            }
            (None, Some(_), None) => Err(format!("Required [{right}]")),
            (Some(_), None, None) => Err(format!("Required [{up}]")),
            (None, None, None) if kind.is_some() => Err("Required [coordinates]".into()),
            (None, None, None) => Err(format!("field must be either {}", self.forms)),
        }
    }

    /// `POINT (1 2)`, which goes around nothing.
    fn of_wkt(&self, text: &str, rules: Rules) -> Result<Place, String> {
        let invalid = |why: &str| format!("Invalid WKT format: {why}");
        let text = text.trim();
        let end = text.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(text.len());
        let (name, rest) = text.split_at(end);
        if !name.eq_ignore_ascii_case("point") {
            let (kind, name) = (self.kind, name.to_ascii_uppercase());
            return Err(format!("[{kind}] supports only POINT among WKT primitives, but found {name}"));
        }
        let rest = rest.trim_start();
        let rest = rest.strip_prefix(['Z', 'z']).map_or(rest, str::trim_start);
        if rest.eq_ignore_ascii_case("empty") {
            return Ok(Place::new(0.0, 0.0));
        }
        let inside = rest.strip_prefix('(').ok_or_else(|| invalid("expected EMPTY or ("))?;
        let (inside, _) = inside.split_once(')').ok_or_else(|| invalid("expected )"))?;
        let numbers: Vec<&str> = inside.split_whitespace().take(4).collect();
        let numbers: Option<Vec<f64>> = numbers.into_iter().map(parse_number).collect();
        let place = match numbers.ok_or_else(|| invalid("expected number"))?[..] {
            [x, y] => Place::new(x, y),
            [x, y, height] => {
                check_height(height, rules)?;
                Place::new(x, y)
            }
            _ => return Err(invalid("expected two or three numbers")),
        };
        if self.kind == EARTH.kind {
            within(point(place))?;
        }
        Ok(place)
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

    #[test]
    fn places_on_a_flat_map_are_read_in_every_form() {
        for value in [
            json!({ "x": 200.5, "y": -1e30 }),
            json!({ "x": "200.5", "y": "-1e30", "z": 5 }),
            json!("200.5,-1e30"),
            json!(" 200.5 , -1e30,10 "),
            json!([200.5, "-1e30", 7]),
            json!("point(200.5 -1e30)"),
            json!("POINT Z (200.5 -1e30 5)"),
            json!({ "type": "Point", "coordinates": ["200.5", -1e30] }),
        ] {
            assert_eq!(read_place(&value, true), Ok(Place::new(200.5, -1e30)), "{value}");
        }
        assert_eq!(read_place(&json!("POINT EMPTY"), false), Ok(Place::new(0.0, 0.0)));
        for (value, why) in [
            (json!(5), "point expected"),
            (json!(""), "no symbol in point []"),
            (json!("u33d"), "unsupported symbol [u] in point [u33d]"),
            (json!({}), "field must be either x/y or type/coordinates"),
            (json!({ "x": 1 }), "Required [y]"),
            (json!({ "y": 1 }), "Required [x]"),
            (
                json!({ "lat": 1, "lon": 2 }),
                "field [lat] not supported - must be one of: x, y, z, type, coordinates",
            ),
            (json!({ "type": "Line", "coordinates": [1, 2] }), "[type] for point can only be 'Point'"),
            (
                json!("MULTIPOINT(1 2)"),
                "[point] supports only POINT among WKT primitives, but found MULTIPOINT",
            ),
            (
                json!([1e39, 2]),
                "invalid value 1e39; must be between -3.4028234663852886e38 and 3.4028234663852886e38",
            ),
            (json!([1, 2, 3]), "found Z value [3.0] but [ignore_z_value] parameter is [false]"),
        ] {
            assert_eq!(read_place(&value, false).unwrap_err(), why, "{value}");
        }
    }
}
