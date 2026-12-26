//! Clauses that ask how shapes lie to one that is given.

use ruskdb_common::{FieldType, Problem, Result};
use ruskdb_geo::{Area, Figure, Geometry, Plane, Reading, Relation};
use ruskdb_split::MappedField;
use serde_json::{Map, Value};
use tantivy::query::{BooleanQuery, EmptyQuery, Occur, Query};

use super::Building;
use super::constant::ConstantQuery;
use super::options::{Options, failed_to_create, illegal, not_yet, on_shard, token, unfit, unreadable};
use crate::geo::{Effort, LyingQuery, Wanted, WithinQuery};

/// Bytes of a shape that are shown where a query is described.
const SHOWN: usize = 500;

/// What a clause asks for.
struct Asked {
    geometry: Geometry,
    relation: Relation,
}

/// The one field of a clause, with what is asked of it.
fn field_of<'a>(options: &Options<'a>) -> Result<(&'a str, &'a Map<String, Value>)> {
    let mut found = None;
    for (name, value) in options.iter() {
        match value {
            Value::Object(asked) if found.is_none() => found = Some((&**name, asked)),
            Value::Object(_) => return Err(unreadable(format!("point specified twice. [{name}]"))),
            _ if matches!(&**name, "boost" | "_name" | "ignore_unmapped") => {}
            _ => return Err(unreadable(format!("query does not support [{name}]"))),
        }
    }
    found.ok_or_else(|| illegal("fieldName is required"))
}

fn relation(value: &Value) -> Result<Relation> {
    let name = match value {
        Value::String(name) => name.clone(),
        Value::Number(_) | Value::Bool(_) => value.to_string(),
        _ => return Err(illegal(format!("Expected text but found {}", token(value)))),
    };
    Ok(match &*name.to_ascii_lowercase() {
        "intersects" => Relation::Intersects,
        "disjoint" => Relation::Disjoint,
        "within" => Relation::Within,
        "contains" => Relation::Contains,
        _ => return Err(unreadable(format!("Unknown shape operation [{name} ]"))),
    })
}

impl Asked {
    fn read(given: &Map<String, Value>) -> Result<Self> {
        let known = ["shape", "relation", "strategy", "indexed_shape"];
        if let Some(other) = given.keys().find(|key| !known.contains(&&***key)) {
            return Err(unreadable(format!("query does not support [{other}]")));
        }
        let relation = given.get("relation").map_or(Ok(Relation::Intersects), relation)?;
        match given.get("strategy") {
            None => {}
            Some(Value::String(name)) if name == "recursive" => {}
            Some(Value::String(name)) if name == "term" => {
                if relation != Relation::Intersects {
                    let found = format!("{relation:?}").to_lowercase();
                    return Err(illegal(format!(
                        "strategy [term] only supports relation [intersects] found relation [{found}]"
                    )));
                }
            }
            Some(other) => {
                let other = other.as_str().map_or_else(|| other.to_string(), str::to_string);
                return Err(illegal(format!("Unknown strategy [{other}]")));
            }
        }
        let shape = match given.get("shape") {
            Some(shape) if !shape.is_null() => shape,
            // Before this it has been put in its place.
            _ if given.get("indexed_shape").is_some_and(|from| from.get("id").is_some()) => {
                return Err(not_yet("[indexed_shape] in a query that is kept"));
            }
            _ => return Err(illegal("either shape or indexedShapeId is required")),
        };
        let geometry = Reading { closes: true, turns_left: false }.value(shape).map_err(|why| {
            let is_shape = shape.is_object() || shape.is_string();
            Problem::bad(if is_shape { "illegal_argument_exception" } else { "parse_exception" }, why)
        })?;
        Ok(Self { geometry, relation })
    }

    /// In words.
    fn text(&self, name: &str) -> String {
        let shape = self.geometry.to_text();
        let relation = format!("{:?}", self.relation).to_uppercase();
        format!("{name}:{relation}:{}", shape.get(..SHOWN).unwrap_or(&shape))
    }
}

fn unsupported(clause: &str, name: &str, kind: &str) -> ruskdb_common::Error {
    // Those that every index has are of a type of their own.
    let kind = if name.starts_with('_') { name } else { kind };
    unfit(format!("Field [{name}] is of unsupported type [{kind}] for [{clause}] query"))
}

impl Building<'_> {
    /// `geo_shape` for a map of the earth, and `shape` for one of anything
    /// else.
    pub(super) fn shape_clause(&self, clause: &str, plane: Plane, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body(clause, body)?;
        let (name, given) = field_of(&options)?;
        let asked = Asked::read(given)?;
        let ignores = options.flag("ignore_unmapped", false)?;
        // Without a boost these do not add to a score.
        let boost = if options.has("boost") { options.boost()? } else { 0.0 };
        let here = self.index.mapped(name);
        // One that only other nested objects have, or what is around these, is
        // a field like any other. None of those searched has a value in it.
        let query = match here.or_else(|| self.index.fields().mapped(name)) {
            Some(field) => {
                let query = self.lying(clause, plane, name, field, asked)?;
                if here.is_some() { query } else { Box::new(EmptyQuery) }
            }
            None if ignores => Box::new(EmptyQuery),
            None if self.index.is_known(name) => {
                return Err(unsupported(clause, name, self.type_name(name)));
            }
            None => return Err(unfit(format!("failed to find type for field [{name}]"))),
        };
        self.named_as(&options.name()?, ConstantQuery::boxed(query, boost))
    }

    fn lying(
        &self,
        clause: &str,
        plane: Plane,
        name: &str,
        field: &MappedField,
        asked: Asked,
    ) -> Result<Box<dyn Query>> {
        if !field.field_type.is_geometry() || field.reading().plane() != plane {
            return Err(unsupported(clause, name, field.reading().kind.name()));
        }
        if !field.indexed && !field.fast && field.runtime.is_none() {
            return Err(failed_to_create(format!(
                "Cannot search on field [{name}] since it is not indexed nor has doc values."
            )));
        }
        let text = asked.text(name);
        let Asked { geometry, relation } = asked;
        let mishap = &self.occasion.mishap;
        let geometry = match geometry.settled(plane, false, &mut Effort::new(mishap)) {
            Ok(geometry) => geometry,
            // The time is up, which the answer tells.
            Err(_) if mishap.is_set() => return Ok(Box::new(EmptyQuery)),
            Err(why) if plane == Plane::Earth => return Err(uncreated_on(name, why)),
            Err(why) => return Err(failed_to_create(why)),
        };
        if plane == Plane::Flat {
            geometry.check_boxes().map_err(failed_to_create)?;
        }
        let figure = geometry.figure(plane);
        // On a flat map that is an error, unless it is asked what contains it.
        if plane == Plane::Flat
            && relation != Relation::Contains
            && figure.is_nothing()
            && (field.field_type == FieldType::Place || matches!(geometry, Geometry::Collection(_)))
        {
            return Err(failed_to_create("geometries must not be empty"));
        }
        if relation == Relation::Within && plane == Plane::Earth && figure.has_lines() {
            return Err(uncreated_on(&field.name, "found an unsupported shape Line".into()));
        }
        if field.field_type == FieldType::Shape {
            let area = Area::figure(figure.clone(), plane);
            return self.shapes_lying(field, (figure, area), relation, text);
        }
        self.points_lying(field, plane, figure, relation, text)
    }

    /// Documents whose shapes lie like this to a figure. The area is where
    /// it is.
    fn shapes_lying(
        &self,
        field: &MappedField,
        figure: (Figure, Area),
        relation: Relation,
        text: String,
    ) -> Result<Box<dyn Query>> {
        let (plane, mishap) = (field.reading().plane(), self.occasion.mishap.clone());
        let asked = if relation == Relation::Disjoint { Relation::Intersects } else { relation };
        let columns = (&*field.name, field.cells);
        let Some(query) = LyingQuery::new(columns, figure, plane, asked, text, mishap) else {
            return Ok(Box::new(EmptyQuery));
        };
        match relation {
            Relation::Disjoint => self.none_of(&field.name, Box::new(query)),
            _ => Ok(Box::new(query)),
        }
    }

    /// Documents with a shape on the earth that has a place in an area.
    pub(super) fn shapes_in(&self, field: &MappedField, area: Area, text: String) -> Result<Box<dyn Query>> {
        // There are no polygons that go around the earth where shapes are.
        let figure = area.as_figure().ok_or_else(|| not_yet("a polygon on shapes"))?;
        self.shapes_lying(field, (figure, area), Relation::Intersects, text)
    }

    /// Documents whose points lie like this to a figure.
    fn points_lying(
        &self,
        field: &MappedField,
        plane: Plane,
        figure: Figure,
        relation: Relation,
        text: String,
    ) -> Result<Box<dyn Query>> {
        if figure.is_nothing() {
            return Ok(Box::new(EmptyQuery));
        }
        let mishap = &self.occasion.mishap;
        let (cells, column) = (field.cells, &field.name);
        if relation == Relation::Contains {
            // Points have no room for anything but points.
            let Some(places) = figure.places() else { return Ok(Box::new(EmptyQuery)) };
            let places: Vec<i64> = places.into_iter().map(|place| plane.hold(place)).collect();
            if let Some(computed) = self.computed(&field.name) {
                let wanted = Wanted::These(places.into());
                return Ok(self.computed_in(computed, Area::nothing(), wanted));
            }
            let query = WithinQuery::of_places(column, cells, places, text, mishap.clone());
            return Ok(query.map_or_else(|| Box::new(EmptyQuery) as Box<dyn Query>, |query| Box::new(query)));
        }
        let wanted = if relation == Relation::Within { Wanted::Every } else { Wanted::Any };
        let area = Area::figure(figure, plane);
        if let Some(computed) = self.computed(&field.name) {
            return Ok(match relation {
                Relation::Disjoint => self.computed_outside(computed, area),
                _ => self.computed_in(computed, area, wanted),
            });
        }
        let query = WithinQuery::new(column, cells, area, text, mishap.clone()).wanting(wanted);
        match relation {
            Relation::Disjoint => self.none_of(&field.name, Box::new(query)),
            _ => Ok(Box::new(query)),
        }
    }

    /// Documents that have the field and that `query` does not find.
    fn none_of(&self, name: &str, query: Box<dyn Query>) -> Result<Box<dyn Query>> {
        let has = self.exists(name)?;
        Ok(Box::new(BooleanQuery::new(vec![(Occur::Must, has), (Occur::MustNot, query)])))
    }
}

/// The query cannot be made for this index.
fn uncreated_on(name: &str, why: String) -> ruskdb_common::Error {
    let reason = format!("Exception creating query on Field [{name}] {why}");
    let cause = Problem::bad("illegal_argument_exception", why);
    on_shard(Problem::bad("query_shard_exception", reason).because(cause))
}
