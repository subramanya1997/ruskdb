//! Shapes as GeoJSON.

use serde_json::{Map, Value, json};

use super::geometry::{Geometry, Kind, Position, Rings};
use super::reading::{DEPTH, Reading, turns_left};
use crate::units::metres_of;

/// Lists in lists, down to those that are a place.
enum Node {
    Place(Position),
    List(Vec<Node>),
}

fn node(value: &Value, depth: usize) -> Result<Node, String> {
    let wrong = || "geo coordinates must be numbers".to_string();
    let Value::Array(items) = value else { return Err(wrong()) };
    if items.first().is_none_or(Value::is_array) {
        if depth == 0 {
            return Err("coordinates are too deep in each other".into());
        }
        return Ok(Node::List(items.iter().map(|item| node(item, depth - 1)).collect::<Result<_, _>>()?));
    }
    let numbers: Option<Vec<f64>> = items.iter().take(4).map(Value::as_f64).collect();
    match numbers.ok_or_else(wrong)?[..] {
        [x, y] => Ok(Node::Place(Position { x, y, z: f64::NAN })),
        [x, y, z] => Ok(Node::Place(Position { x, y, z })),
        [_] => Err(wrong()),
        _ => Err("geo coordinates may have three dimensions at most".into()),
    }
}

impl Node {
    fn place(self) -> Result<Position, String> {
        match self {
            Self::Place(place) => Ok(place),
            Self::List(_) => Err("expected a single point but got a list".into()),
        }
    }

    fn list<T>(self, read: impl Fn(Self) -> Result<T, String>) -> Result<Vec<T>, String> {
        match self {
            Self::Place(_) => Err("expected a list of points but got a point".into()),
            Self::List(all) => all.into_iter().map(read).collect(),
        }
    }

    fn places(self) -> Result<Vec<Position>, String> {
        self.list(Self::place)
    }
}

fn some<T>(all: Vec<T>) -> Result<Vec<T>, String> {
    if all.is_empty() { Err("the list of shapes cannot be null or empty".into()) } else { Ok(all) }
}

impl Reading {
    pub(super) fn object(self, given: &Map<String, Value>, depth: usize) -> Result<Geometry, String> {
        let name = match given.get("type") {
            None => return Err("Required [type]".into()),
            Some(Value::String(name)) => name,
            Some(_) => return Err("[type] must be a string".into()),
        };
        let kind = Kind::ALL.iter().find(|(_, known)| name.eq_ignore_ascii_case(known));
        let Some((kind, _)) = kind else {
            return Err(format!("unknown shape type [{}]", name.chars().take(50).collect::<String>()));
        };
        let has_regions = matches!(kind, Kind::Polygon | Kind::MultiPolygon);
        for (name, is_its_own) in [
            ("coordinates", *kind != Kind::Collection),
            ("geometries", *kind == Kind::Collection),
            ("radius", *kind == Kind::Circle),
            ("orientation", has_regions),
        ] {
            if !is_its_own && given.contains_key(name) {
                return Err(format!("parameter {name} is not supported for type {}", kind.name()));
            }
        }
        let rules = match given.get("orientation") {
            None => self,
            Some(Value::String(name)) => Self { turns_left: turns_left(name)?, ..self },
            Some(_) => return Err("[orientation] must be a string".into()),
        };
        if *kind == Kind::Collection {
            let Some(shapes) = given.get("geometries") else { return Err("geometries not included".into()) };
            // A shape on its own is as good as a list of one.
            let shapes = match shapes {
                Value::Array(shapes) => shapes.as_slice(),
                one => std::slice::from_ref(one),
            };
            if depth == 0 {
                return Err("shapes are too deep in each other".into());
            }
            let shapes = shapes.iter().map(|shape| match shape {
                Value::Object(shape) => self.object(shape, depth - 1),
                _ => Err("[geometries] must be a list of shapes".into()),
            });
            return Ok(Geometry::Collection(some(shapes.collect::<Result<_, _>>()?)?));
        }
        let Some(places) = given.get("coordinates") else { return Err("coordinates not included".into()) };
        // A list of polygons is one of lists of rings of places.
        let places = node(places, 4)?;
        let line = |node: Node| match node.places()? {
            line if line.len() < 2 => Err("not enough points to build a line".into()),
            line => rules.line(line),
        };
        let ring = |node: Node| {
            let mut ring = node.places()?;
            if rules.turns_left {
                ring.reverse();
            }
            if ring.len() < 2 { Err("not enough points to build a line".into()) } else { Ok(ring) }
        };
        let rings = |node: Node| rules.rings(node.list(ring)?);
        Ok(match kind {
            Kind::Point => Geometry::Point(places.place()?),
            Kind::MultiPoint => Geometry::MultiPoint(some(places.places()?)?),
            Kind::Line => Geometry::Line(line(places)?),
            Kind::MultiLine => Geometry::MultiLine(some(places.list(line)?)?),
            Kind::Polygon => Geometry::Polygon(rings(places)?),
            Kind::MultiPolygon => Geometry::MultiPolygon(some(places.list(rings)?)?),
            Kind::Box => {
                let corners = places.places()?;
                let [upper, lower] = corners[..] else {
                    let given = corners.len();
                    return Err(format!("an envelope has 2 corners, but this one has {given}"));
                };
                rules.rectangle(upper.x, lower.x, upper.y, lower.y)?
            }
            Kind::Circle => {
                let radius = match given.get("radius") {
                    Some(Value::String(text)) => metres_of(text, 1.0),
                    Some(_) => return Err("[radius] must be a text".into()),
                    None => return Err("radius is not specified".into()),
                };
                rules.circle(places.place()?, radius.map_err(|_| "[radius] must be a distance")?)?
            }
            Kind::Collection => return Err("geometries not included".into()),
        })
    }

    /// A shape as GeoJSON or as text.
    pub fn value(self, value: &Value) -> Result<Geometry, String> {
        match value {
            Value::Object(given) => self.object(given, DEPTH),
            Value::String(text) => self.text(text),
            _ => Err("shape must be an object consisting of type and coordinates".into()),
        }
    }
}

fn place(at: &Position) -> Value {
    if at.z.is_nan() { json!([at.x, at.y]) } else { json!([at.x, at.y, at.z]) }
}

fn places(line: &[Position]) -> Value {
    line.iter().map(place).collect()
}

fn lines(all: &[Vec<Position>]) -> Value {
    all.iter().map(|line| places(line)).collect()
}

impl Geometry {
    pub fn to_json(&self) -> Value {
        let coordinates = match self {
            Self::Nothing(Kind::Collection) => {
                return json!({ "type": "GeometryCollection", "geometries": [] });
            }
            Self::Collection(all) => {
                let all: Vec<Value> = all.iter().map(Self::to_json).collect();
                return json!({ "type": "GeometryCollection", "geometries": all });
            }
            // That is where an index has them.
            Self::Nothing(Kind::Point) => json!([0.0, 0.0]),
            Self::Nothing(Kind::Box) => json!([[0.0, 0.0], [0.0, 0.0]]),
            Self::Nothing(_) => json!([]),
            Self::Point(at) => place(at),
            Self::MultiPoint(all) | Self::Line(all) => places(all),
            Self::MultiLine(all) => lines(all),
            Self::Polygon(rings) => lines(rings),
            Self::MultiPolygon(all) => all.iter().map(|rings: &Rings| lines(rings)).collect(),
            Self::Box { west, east, north, south } => json!([[west, north], [east, south]]),
            Self::Circle { centre, radius } => {
                return json!({ "type": "Circle", "coordinates": place(centre), "radius": format!("{radius:?}m") });
            }
        };
        json!({ "type": self.kind().name(), "coordinates": coordinates })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: Value) -> Result<Geometry, String> {
        Reading::default().value(&value)
    }

    #[test]
    fn what_is_written_is_read_again() {
        let ring = json!([[0.0, 0.0], [9.0, 0.0], [9.0, 9.0], [0.0, 0.0]]);
        for value in [
            json!({ "type": "Point", "coordinates": [1.5, -2.0] }),
            json!({ "type": "Point", "coordinates": [1.5, -2.0, 3.0] }),
            json!({ "type": "MultiPoint", "coordinates": [[1.0, 2.0], [3.0, 4.0]] }),
            json!({ "type": "LineString", "coordinates": [[1.0, 2.0], [3.0, 4.0]] }),
            json!({ "type": "MultiLineString", "coordinates": [[[1.0, 2.0], [3.0, 4.0]]] }),
            json!({ "type": "Polygon", "coordinates": [ring] }),
            json!({ "type": "MultiPolygon", "coordinates": [[ring], [ring]] }),
            json!({ "type": "Envelope", "coordinates": [[1.0, 4.0], [2.0, 3.0]] }),
            json!({ "type": "GeometryCollection", "geometries": [
                { "type": "Point", "coordinates": [1.0, 2.0] }
            ] }),
        ] {
            assert_eq!(read(value.clone()).unwrap().to_json(), value);
        }
        let alone = json!({ "type": "GeometryCollection", "geometries": {
            "type": "GeometryCollection", "geometries": { "type": "Point", "coordinates": [1, 2] }
        } });
        let one = "GEOMETRYCOLLECTION (GEOMETRYCOLLECTION (POINT (1.0 2.0)))";
        assert_eq!(read(alone).unwrap().to_text(), one);
        let circle = json!({ "type": "circle", "coordinates": [1, 2], "radius": "2km" });
        assert_eq!(read(circle).unwrap().to_text(), "CIRCLE (1.0 2.0 2000.0)");
        // Rings that are said to go the other way are turned.
        let left = json!({ "type": "polygon", "orientation": "CW", "coordinates": [ring] });
        assert_eq!(read(left).unwrap().to_text(), "POLYGON ((0.0 0.0, 9.0 9.0, 9.0 0.0, 0.0 0.0))");
    }

    #[test]
    fn says_what_is_wrong() {
        let point = |coordinates: Value| json!({ "type": "Point", "coordinates": coordinates });
        for (value, why) in [
            (json!(5), "shape must be an object consisting of type and coordinates"),
            (json!({}), "Required [type]"),
            (json!({ "type": 5 }), "[type] must be a string"),
            (json!({ "type": "Blob", "coordinates": [1, 2] }), "unknown shape type [Blob]"),
            (json!({ "type": "Point" }), "coordinates not included"),
            (point(json!("a")), "geo coordinates must be numbers"),
            (point(json!([])), "expected a single point but got a list"),
            (point(json!([1])), "geo coordinates must be numbers"),
            (point(json!([1, "2"])), "geo coordinates must be numbers"),
            (point(json!([1, 2, 3, 4])), "geo coordinates may have three dimensions at most"),
            (point(json!([[1, 2]])), "expected a single point but got a list"),
            (point(json!([[[[[[1, 2]]]]]])), "coordinates are too deep in each other"),
            (json!({ "type": "Polygon", "coordinates": [] }), "at least 4 polygon points required"),
            (json!({ "type": "Circle", "coordinates": [1, 2] }), "radius is not specified"),
            (json!({ "type": "GeometryCollection" }), "geometries not included"),
            (
                json!({ "type": "GeometryCollection", "geometries": "POINT (1 2)" }),
                "[geometries] must be a list of shapes",
            ),
            (
                json!({ "type": "GeometryCollection", "geometries": null }),
                "[geometries] must be a list of shapes",
            ),
            (
                json!({ "type": "Polygon", "orientation": "up", "coordinates": [] }),
                "Unknown orientation [up]",
            ),
            (
                json!({ "type": "Point", "orientation": "left", "coordinates": [1, 2] }),
                "parameter orientation is not supported for type Point",
            ),
            (
                json!({ "type": "Envelope", "radius": "1m", "coordinates": [[1, 2], [2, 1]] }),
                "parameter radius is not supported for type Envelope",
            ),
        ] {
            assert_eq!(read(value.clone()).unwrap_err(), why, "{value}");
        }
        let mut deep = point(json!([1, 2]));
        for _ in 0..200 {
            deep = json!({ "type": "GeometryCollection", "geometries": [deep] });
        }
        assert_eq!(read(deep).unwrap_err(), "shapes are too deep in each other");
    }
}
