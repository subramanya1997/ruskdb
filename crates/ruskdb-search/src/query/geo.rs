//! Clauses about points on the earth.

use ruskdb_common::{FieldType, Problem, Result, java_text};
use ruskdb_geo::{Area, Block, GridError, Point, Polygon, geohash_block, geohash_corners, is_point_list};
use ruskdb_geo::{metres_of, point_of_geohash, read_unchecked, tile_block};
use ruskdb_split::MappedField;
use serde_json::{Map, Value};
use tantivy::query::{EmptyQuery, Query};

use super::Building;
use super::options::{Options, illegal, not_a_number, not_yet, on_shard, token};
use super::options::{scalar_text, unfit, unreadable};
use crate::geo::{Beyond, WithinQuery, around, asked_point, invalid, no_point, off_the_earth, unit};

fn unexpected(clause: &str, name: &str) -> ruskdb_common::Error {
    if clause == "geo_polygon" {
        return unsupported(clause, name);
    }
    unreadable(format!("failed to parse [{clause}] query. unexpected field [{name}]"))
}

fn unsupported(clause: &str, name: &str) -> ruskdb_common::Error {
    unreadable(format!("[{clause}] query does not support [{name}]"))
}

fn unparsed(clause: &str, why: impl std::fmt::Display) -> ruskdb_common::Error {
    no_point(format!("failed to parse [{clause}] query. [{why}]")).into()
}

/// Points that are not on the earth, which is found out with the index.
fn not_validated(clause: &str, wrong: &[(String, f64)]) -> ruskdb_common::Error {
    let each = wrong.iter().enumerate();
    let each = each.map(|(n, (what, value))| format!("{}: [{clause}] {what} is invalid: {value:?};", n + 1));
    let reason = format!("Validation Failed: {}", each.collect::<String>());
    let cause = Problem::bad("query_validation_exception", reason);
    on_shard(
        Problem::bad("query_shard_exception", "couldn't validate latitude/ longitude values").because(cause),
    )
}

/// The query cannot be made for this index, `why` with a few words before.
fn not_created(before: &str, why: String) -> ruskdb_common::Error {
    let problem = Problem::bad("query_shard_exception", format!("{before}{why}"));
    on_shard(problem.because(Problem::bad("illegal_argument_exception", why)))
}

fn failed_to_create(why: String) -> ruskdb_common::Error {
    not_created("failed to create query: ", why)
}

/// Where a circle has its centre. Unlike elsewhere, an object may name a cell.
fn centre(field: &str, value: &Value) -> Result<Point> {
    let given = match value {
        Value::Object(given) => given,
        Value::Number(number) => return Ok(asked_point(&Value::String(number.to_string()))?),
        value => return Ok(asked_point(value)?),
    };
    if !given.keys().all(|key| matches!(&**key, "lat" | "lon" | "geohash")) {
        return Err(unsupported("geo_distance", field));
    }
    let mut others = given.clone();
    match others.remove("geohash") {
        None | Some(Value::Null) => Ok(asked_point(&Value::Object(others))?),
        // The later one would count, and their order is not known here.
        Some(_) if !others.is_empty() => {
            Err(not_yet("[geo_distance] with a [geohash] beside [lat] or [lon]"))
        }
        Some(cell) => {
            let cell = scalar_text(&cell).map_err(|_| unsupported("geo_distance", field))?;
            Ok(point_of_geohash(&cell).map_err(no_point)?)
        }
    }
}

/// The one field that a clause names beside its options.
fn field_beside<'a>(options: &Options<'a>, known: &[&str]) -> Result<Option<(&'a str, &'a Value)>> {
    let clause = options.clause;
    let is_known = |name: &str| known.contains(&name) || matches!(name, "boost" | "_name");
    let mut fields = options.iter().filter(|(name, _)| !is_known(name));
    match (fields.next(), fields.next()) {
        (Some((name, value)), None) => Ok(Some((name, value))),
        (Some((name, first)), Some((other, second))) => {
            let is_plain = |value: &Value| !(value.is_object() || value.is_array());
            Err(match (is_plain(first), is_plain(second)) {
                (true, false) => unexpected(clause, name),
                (_, true) => unexpected(clause, other),
                _ => unreadable(format!(
                    "[{clause}] query doesn't support multiple fields, found [{name}] and [{other}]"
                )),
            })
        }
        (None, _) => Ok(None),
    }
}

/// `{"p.lat": 1, "p.lon": 2}` as `p` with a point.
fn joined(map: &Map<String, Value>) -> Option<Map<String, Value>> {
    let name = map.keys().find_map(|key| key.strip_suffix(".lat"))?;
    let lon = map.get(&format!("{name}.lon"))?;
    let point = serde_json::json!({ "lat": map[&format!("{name}.lat")], "lon": lon });
    let rest = map
        .iter()
        .filter(|(key, _)| !key.strip_prefix(name).is_some_and(|half| matches!(half, ".lat" | ".lon")));
    let mut joined: Map<String, Value> = rest.map(|(key, value)| (key.clone(), value.clone())).collect();
    joined.insert(name.to_string(), point);
    Some(joined)
}

fn beyond(options: &Options<'_>) -> Result<Beyond> {
    options.text("validation_method")?.map_or(Ok(Beyond::IsRefused), |text| Beyond::parse(&text))
}

impl Building<'_> {
    /// The field a clause looks for points in. `None` if there is none and
    /// that does not matter.
    fn field_of_points<'a>(
        &'a self,
        options: &Options<'_>,
        name: &'a str,
    ) -> Result<Option<&'a MappedField>> {
        let clause = options.clause;
        let is_polygon = clause == "geo_polygon";
        let ignores = options.flag("ignore_unmapped", false)?;
        let Some(field) = self.index.mapped(name) else {
            let kind = if is_polygon { "geo_point" } else { "geo" };
            return if ignores {
                Ok(None)
            } else {
                Err(unfit(format!("failed to find {kind} field [{name}]")))
            };
        };
        let is_refused = is_polygon && field.runtime.is_some();
        if field.field_type != FieldType::Point || is_refused {
            return Err(unfit(match is_polygon {
                true => format!("field [{name}] is not a geo_point field"),
                false => format!(
                    "Field [{name}] is of unsupported type [{}] for [{clause}] query",
                    self.type_name(name)
                ),
            }));
        }
        if !field.indexed && !field.fast {
            return Err(failed_to_create(format!(
                "Cannot search on field [{name}] since it is not indexed nor has doc values."
            )));
        }
        Ok(Some(field))
    }

    fn within(
        &self,
        options: &Options<'_>,
        field: Option<&MappedField>,
        area: Area,
        text: String,
    ) -> Result<Box<dyn Query>> {
        let query: Box<dyn Query> = match field {
            Some(field) => match self.computed(&field.name) {
                Some(computed) => self.computed_in(computed, area),
                None => {
                    let mishap = self.occasion.mishap.clone();
                    Box::new(WithinQuery::new(&field.name, field.cells, area, text, mishap))
                }
            },
            None => Box::new(EmptyQuery),
        };
        self.finish(options, query)
    }

    pub(super) fn geo_distance(&self, body: &Value) -> Result<Box<dyn Query>> {
        const KNOWN: [&str; 5] =
            ["distance", "unit", "distance_type", "validation_method", "ignore_unmapped"];
        let whole = body.as_object().and_then(joined).map(Value::Object);
        let options = Options::body("geo_distance", whole.as_ref().unwrap_or(body))?;
        let unit = options.text("unit")?.map_or(Ok(1.0), |name| unit(&name))?;
        let metres = match options.get("distance") {
            None | Some(Value::Array(_)) => {
                return Err(unreadable("geo_distance requires 'distance' to be specified"));
            }
            Some(Value::Number(number)) => number.as_f64().map(|number| number * unit),
            Some(Value::String(text)) if text.is_empty() => {
                return Err(illegal("distance must not be null or empty"));
            }
            Some(Value::String(text)) => Some(metres_of(text, unit).map_err(|number| not_a_number(&number))?),
            Some(_) => return Err(unsupported("geo_distance", "distance")),
        };
        let metres = metres.ok_or_else(|| illegal("distance must be a number"))?;
        if metres.is_nan() || metres <= 0.0 {
            return Err(illegal("distance must be greater than zero"));
        }
        // Near the ground both ways to measure come to the same, and this
        // one is exact elsewhere as well.
        options.text("distance_type")?.map(|name| crate::geo::is_plane(&name)).transpose()?;
        let beyond = beyond(&options)?;
        let Some((name, value)) = field_beside(&options, &KNOWN)? else {
            return Err(illegal("fieldName must not be null or empty"));
        };
        let mut centre = centre(name, value)?;
        if beyond != Beyond::IsRefused {
            centre = around(centre)?;
        } else if let Some((what, value)) = off_the_earth(centre) {
            return Err(not_validated("geo_distance", &[(format!("center point {what}"), value)]));
        }
        let field = self.field_of_points(&options, name)?;
        let text = format!("{name}:{:?},{:?} +/- {metres:?} meters", centre.lat, centre.lon);
        self.within(&options, field, Area::circle(centre, metres), text)
    }

    pub(super) fn geo_bounding_box(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "geo_bounding_box";
        let options = Options::body(CLAUSE, body)?;
        let nothing = || no_point(format!("failed to parse [{CLAUSE}] query. bounding box not provided"));
        let (name, sides) = match field_beside(&options, &["validation_method", "ignore_unmapped"])? {
            Some((name, Value::Object(sides))) => (name, Sides::read(sides)?),
            Some((_, Value::Null | Value::Array(_))) | None => return Err(nothing().into()),
            Some((name, _)) => return Err(unexpected(CLAUSE, name)),
        };
        let (beyond, sides) = (beyond(&options)?, sides.complete()?);
        let (south_west, north_east) = match beyond {
            Beyond::GoesAround => sides.around()?,
            Beyond::IsRefused | Beyond::IsTaken => {
                let Sides { top, left, bottom, right } = sides;
                let ends = [
                    ("top", Point::new(top, 0.0)),
                    ("left", Point::new(0.0, left)),
                    ("bottom", Point::new(bottom, 0.0)),
                    ("right", Point::new(0.0, right)),
                ];
                let wrong = ends.iter().filter_map(|(side, point)| Some((*side, off_the_earth(*point)?)));
                let wrong: Vec<_> = wrong.collect();
                if beyond == Beyond::IsRefused && !wrong.is_empty() {
                    let wrong =
                        wrong.into_iter().map(|(side, (what, value))| (format!("{side} {what}"), value));
                    return Err(not_validated(CLAUSE, &wrong.collect::<Vec<_>>()));
                }
                if let Some((_, wrong)) = wrong.first() {
                    let before = format!("Exception creating query on Field [{name}] ");
                    return Err(not_created(&before, invalid(*wrong)));
                }
                (Point::new(bottom, left), Point::new(top, right))
            }
        };
        let field = self.field_of_points(&options, name)?;
        let area = Area::rectangle(south_west, north_east);
        let text = blocks_text(name, &area);
        self.within(&options, field, area, text)
    }

    pub(super) fn geo_polygon(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("geo_polygon", body)?;
        let Some((name, value)) = field_beside(&options, &["validation_method", "ignore_unmapped"])? else {
            return Err(illegal("fieldName must not be null"));
        };
        let Value::Object(shape) = value else {
            return Err(unsupported("geo_polygon", name));
        };
        let unknown = |key: &str, value: &Value| {
            unreadable(format!(
                "[geo_polygon] query does not support token type [{}] under [{key}]",
                token(value)
            ))
        };
        if let Some((key, value)) = shape.iter().find(|(key, _)| *key != "points") {
            return Err(unknown(key, value));
        }
        let points = match shape.get("points") {
            None => &Vec::new(),
            Some(Value::Array(points)) => points,
            Some(other) => return Err(unknown("points", other)),
        };
        if points.is_empty() {
            return Err(illegal("polygon must not be null or empty"));
        }
        let mut points: Vec<Point> = points.iter().map(asked_point).collect::<Result<_, _>>()?;
        let is_closed = points.first() == points.last();
        if points.len() < if is_closed { 4 } else { 3 } {
            return Err(illegal("too few points defined for geo_polygon query"));
        }
        let beyond = beyond(&options)?;
        for point in &mut points {
            match (beyond, off_the_earth(*point)) {
                (Beyond::GoesAround, _) => *point = around(*point)?,
                (_, None) => {}
                (Beyond::IsTaken, Some(wrong)) => return Err(failed_to_create(invalid(wrong))),
                (Beyond::IsRefused, Some((what, value))) => {
                    return Err(unfit(format!("illegal {what} value [{value:?}] for [geo_polygon]")));
                }
            }
        }
        let field = self.field_of_points(&options, name)?;
        // A query may have a hundred thousand of them.
        let shown = points.iter().take(100).map(|point| format!("[{:?}, {:?}] ", point.lat, point.lon));
        let text = format!("{name}:Polygon{}", shown.collect::<String>().trim_end());
        let polygon = Polygon::new(points).map_err(failed_to_create)?;
        self.within(&options, field, Area::polygon(polygon), text)
    }

    pub(super) fn geo_grid(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "geo_grid";
        let options = Options::body(CLAUSE, body)?;
        let nothing = || no_point(format!("failed to parse [{CLAUSE}] query. grid name not provided"));
        let Some((name, value)) = field_beside(&options, &["ignore_unmapped"])? else {
            return Err(nothing().into());
        };
        let Value::Object(grid) = value else { return Err(unexpected(CLAUSE, name)) };
        let mut cells = grid.iter();
        let (grid, cell) = cells.next().ok_or_else(nothing)?;
        if let Some((other, _)) = cells.next() {
            return Err(unexpected(CLAUSE, other));
        }
        if cell.is_null() || cell.is_array() || cell.is_object() {
            return Err(unexpected(CLAUSE, grid));
        }
        let cell = scalar_text(cell)?;
        let area = match grid.as_str() {
            "geohash" => geohash_block(&cell),
            "geotile" => tile_block(&cell),
            "geohex" => return Err(not_yet("[geohex] in a [geo_grid] query")),
            _ => {
                let why = format!("failed to parse [{CLAUSE}] query. Invalid grid name [{grid}]");
                return Err(no_point(why).into());
            }
        };
        let area = area.map_err(|why| match why {
            GridError::Unreadable(why) => illegal(why),
            GridError::Unknown(why) => failed_to_create(why),
        })?;
        let field = self.field_of_points(&options, name)?;
        let text = blocks_text(name, &area);
        self.within(&options, field, area, text)
    }
}

/// `field:[from TO to],[from TO to]`, latitudes first.
fn blocks_text(name: &str, area: &Area) -> String {
    let text = |block: &Block| {
        let (low, high) = block.corners();
        format!("{name}:[{:?} TO {:?}],[{:?} TO {:?}]", low.lat, high.lat, low.lon, high.lon)
    };
    area.blocks().iter().map(text).collect::<Vec<_>>().join(" ")
}

/// Where a box ends. Not a number where that is not known.
#[derive(Debug, Clone, Copy)]
struct Sides {
    top: f64,
    left: f64,
    bottom: f64,
    right: f64,
}

impl Sides {
    fn read(given: &Map<String, Value>) -> Result<Self> {
        const CLAUSE: &str = "geo_bounding_box";
        let mut sides = Self { top: f64::NAN, left: f64::NAN, bottom: f64::NAN, right: f64::NAN };
        for (name, value) in given {
            let Sides { top, left, bottom, right } = &mut sides;
            let (lat, lon) = match name.as_str() {
                "wkt" if given.len() > 1 => {
                    return Err(unparsed(
                        CLAUSE,
                        "failed to parse bounding box. Conflicting definition found using well-known text and \
                         explicit corners.",
                    ));
                }
                "wkt" => {
                    let text = value.as_str().and_then(box_of_text);
                    return text.ok_or_else(|| unparsed(CLAUSE, "failed to parse WKT bounding box"));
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
                    return Err(unparsed(CLAUSE, why));
                }
            };
            let (low, high) = match (&lat, &lon) {
                (Some(_), Some(_)) => corner(value).map_err(|why| unparsed(CLAUSE, why))?,
                _ => {
                    let number = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok());
                    let number = number.ok_or_else(|| not_a_number(&java_text(value)))?;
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

    fn complete(self) -> Result<Self> {
        let Self { top, left, bottom, right } = self;
        for (name, side) in [
            ("top latitude", top),
            ("bottom latitude", bottom),
            ("left longitude", left),
            ("right longitude", right),
        ] {
            if !side.is_finite() {
                let shown = if side.is_nan() { "NaN".into() } else { format!("{side:?}") };
                return Err(illegal(format!("{name} is invalid: {shown}")));
            }
        }
        if top < bottom {
            return Err(illegal(format!("top is below bottom corner: {top:?} vs. {bottom:?}")));
        }
        Ok(self)
    }

    /// Its south-western and its north-eastern corner, on the earth. Once
    /// around it is the same as all of it.
    fn around(self) -> Result<(Point, Point)> {
        let Self { top, left, bottom, right } = self;
        let is_all = right > left && (right - left) % 360.0 == 0.0;
        // Going over a pole, a corner gets to the other side of the earth.
        let north_west = around(Point::new(top, if is_all { 0.0 } else { left }))?;
        let south_east = around(Point::new(bottom, if is_all { 0.0 } else { right }))?;
        if north_west.lat < south_east.lat {
            return Err(failed_to_create("max y cannot be less than min y".into()));
        }
        let (west, east) = if is_all { (-180.0, 180.0) } else { (north_west.lon, south_east.lon) };
        Ok((Point::new(south_east.lat, west), Point::new(north_west.lat, east)))
    }
}

/// A corner of a box, twice. If it is a cell, the box begins and ends with
/// it: then these are the first and the last corner of the cell.
fn corner(value: &Value) -> Result<(Point, Point), String> {
    if let Value::String(text) = value
        && !text.contains(',')
        && !text.to_ascii_lowercase().contains("point")
    {
        return geohash_corners(text);
    }
    if value.as_array().is_some_and(|items| !is_point_list(items)) {
        return Err("numeric value expected".into());
    }
    read_unchecked(value, false).map(|point| (point, point))
}

/// `BBOX (left, right, top, bottom)`.
fn box_of_text(text: &str) -> Option<Sides> {
    let text = text.trim();
    let (name, rest) = text.split_at_checked(4)?;
    let inside = rest.trim().strip_prefix('(')?.strip_suffix(')')?;
    let numbers = inside.split(',').take(5).map(|number| number.trim().parse::<f64>().ok());
    let numbers: Vec<f64> = numbers.collect::<Option<_>>()?;
    match numbers[..] {
        [left, right, top, bottom] if name.eq_ignore_ascii_case("bbox") => {
            Some(Sides { top, left, bottom, right })
        }
        _ => None,
    }
}
