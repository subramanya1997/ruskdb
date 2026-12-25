//! The values of `doc['name']`, and `emit` of runtime fields.

use std::rc::Rc;

use ruskdb_extract::{Found, Kind};
use serde_json::Value as Json;

use super::Builder;
use super::string::chars;
use super::vectors::Elements;
use crate::context::Context;
use crate::docs::{DocField, DocValues, Stored, Values, missing, value_at};
use crate::elastic::{GeoBox, GeoPoint, show_ip};
use crate::error::{Result, illegal_argument, null_pointer, throw};
use crate::json;
use crate::map::{Map, MapKind};
use crate::meter;
use crate::ops::wrong_class;
use crate::ready::Extractor;
use crate::types::{self, ty};
use crate::value::Value;
use crate::vm::Vm;

pub(super) fn install(b: &mut Builder) {
    macro_rules! plain {
        ($($class:ident $signature:literal $value:literal)*) => {
            $(b.class(types::$class)
                .method($signature, |_, a| value_at(field(&a[0])?, a[1].to_i64()))
                .method($value, |_, a| first(&a[0]));)*
        };
    }
    plain! {
        DOC_LONGS "Long get(int)" "long getValue()"
        DOC_DOUBLES "Double get(int)" "double getValue()"
        DOC_BOOLEANS "Boolean get(int)" "boolean getValue()"
        DOC_DATES "ZonedDateTime get(int)" "ZonedDateTime getValue()"
        DOC_STRINGS "String get(int)" "String getValue()"
        DOC_BYTES "BytesRef get(int)" "BytesRef getValue()"
        DOC_GEO_POINTS "GeoPoint get(int)" "GeoPoint getValue()"
    }
    install_points(b);
    install_vectors(b);
    b.class(types::FIELD_LOOKUP)
        .method("def getValue()", |_, a| Ok(stored(&a[0]).into_iter().next().unwrap_or_default()))
        .method("List getValues()", |_, a| Ok(Value::list(stored(&a[0]))))
        .method("boolean isEmpty()", |_, a| Ok(Value::Bool(stored(&a[0]).is_empty())));
    install_emits(b);
    b.class(types::GROUP_EXTRACTOR).method("Map extract(String)", extract);
    // The compiler makes these ready; what is here gives it their signatures.
    b.class(types::GROK_FUNCTIONS)
        .fixed("NamedGroupExtractor grok(String)", |_, _| Ok(Value::Null))
        .fixed("NamedGroupExtractor dissect(String)", |_, _| Ok(Value::Null))
        .fixed("NamedGroupExtractor dissect(String, String)", |_, _| Ok(Value::Null));
}

fn field(on: &Value) -> Result<&Rc<DocField>> {
    match on.as_obj::<DocValues>() {
        Some(DocValues(field)) => Ok(field),
        None => Err(wrong_class(on, ty::class(types::DOC_LONGS))),
    }
}

fn first(on: &Value) -> Result {
    field(on)?.get(0).ok_or_else(missing)
}

fn stored(on: &Value) -> Vec<Value> {
    match on.as_obj::<Stored>() {
        Some(Stored(Value::List(list))) => list.to_vec().into_vec(),
        _ => Vec::new(),
    }
}

fn point(on: &Value) -> Result<GeoPoint> {
    let (lat, lon) = field(on)?.point(0).ok_or_else(missing)?;
    Ok(GeoPoint { lat, lon })
}

fn install_points(b: &mut Builder) {
    fn to(a: &[Value]) -> GeoPoint {
        GeoPoint { lat: a[1].to_f64(), lon: a[2].to_f64() }
    }
    fn is_empty(on: &Value) -> Result<bool> {
        Ok(field(on)?.len() == 0)
    }
    fn all(on: &Value, part: fn((f64, f64)) -> f64) -> Result {
        let field = field(on)?;
        let numbers =
            (0..field.len()).filter_map(|at| field.point(at)).map(|point| Value::Double(part(point)));
        Ok(Value::array(ty::DOUBLE, numbers.collect()))
    }
    /// Something of all the points together, or null if there are none.
    fn together(on: &Value, of: fn(&[(f64, f64)]) -> Value) -> Result {
        let field = field(on)?;
        let points: Vec<_> = (0..field.len()).filter_map(|at| field.point(at)).collect();
        Ok(if points.is_empty() { Value::Null } else { of(&points) })
    }
    fn middle(points: &[(f64, f64)]) -> GeoPoint {
        let (lat, lon) = points.iter().fold((0.0, 0.0), |sum, point| (sum.0 + point.0, sum.1 + point.1));
        let count = points.len() as f64;
        GeoPoint { lat: lat / count, lon: lon / count }
    }
    /// The point closest to the middle.
    fn label(points: &[(f64, f64)]) -> Value {
        let middle = middle(points);
        let points = points.iter().map(|(lat, lon)| GeoPoint { lat: *lat, lon: *lon });
        let near = |a: &GeoPoint, b: &GeoPoint| a.arc_distance(middle).total_cmp(&b.arc_distance(middle));
        points.min_by(near).map_or(Value::Null, Value::obj)
    }
    fn bounds(points: &[(f64, f64)]) -> Value {
        let first = GeoPoint { lat: points[0].0, lon: points[0].1 };
        let mut found = GeoBox { top_left: first, bottom_right: first };
        for (lat, lon) in points {
            found.top_left.lat = found.top_left.lat.max(*lat);
            found.top_left.lon = found.top_left.lon.min(*lon);
            found.bottom_right.lat = found.bottom_right.lat.min(*lat);
            found.bottom_right.lon = found.bottom_right.lon.max(*lon);
        }
        Value::obj(found)
    }
    b.class(types::DOC_GEO_POINTS)
        .method("GeoPoint getCentroid()", |_, a| together(&a[0], |points| Value::obj(middle(points))))
        .method("GeoPoint getLabelPosition()", |_, a| together(&a[0], label))
        .method("GeoBoundingBox getBoundingBox()", |_, a| together(&a[0], bounds))
        // What only shapes have more of.
        .method("int getDimensionalType()", |_, a| Ok(Value::Int(if is_empty(&a[0])? { -1 } else { 0 })))
        .method("double getMercatorWidth()", |_, _| Ok(Value::Double(0.0)))
        .method("double getMercatorHeight()", |_, _| Ok(Value::Double(0.0)))
        .method("double arcDistance(double, double)", |_, a| {
            Ok(Value::Double(point(&a[0])?.arc_distance(to(a))))
        })
        .method("double arcDistanceWithDefault(double, double, double)", |_, a| {
            if is_empty(&a[0])? {
                return Ok(a[3].clone());
            }
            Ok(Value::Double(point(&a[0])?.arc_distance(to(a))))
        })
        .method("double planeDistance(double, double)", |_, a| {
            Ok(Value::Double(point(&a[0])?.plane_distance(to(a))))
        })
        .method("double planeDistanceWithDefault(double, double, double)", |_, a| {
            if is_empty(&a[0])? {
                return Ok(a[3].clone());
            }
            Ok(Value::Double(point(&a[0])?.plane_distance(to(a))))
        })
        .method("double geohashDistance(String)", |_, a| {
            Ok(Value::Double(point(&a[0])?.arc_distance(GeoPoint::from_geohash(a[1].as_str()?)?)))
        })
        .method("double geohashDistanceWithDefault(String, double)", |_, a| {
            if is_empty(&a[0])? {
                return Ok(a[2].clone());
            }
            Ok(Value::Double(point(&a[0])?.arc_distance(GeoPoint::from_geohash(a[1].as_str()?)?)))
        })
        .method("double getLat()", |_, a| Ok(Value::Double(point(&a[0])?.lat)))
        .method("double getLon()", |_, a| Ok(Value::Double(point(&a[0])?.lon)))
        .method("double[] getLats()", |_, a| all(&a[0], |(lat, _)| lat))
        .method("double[] getLons()", |_, a| all(&a[0], |(_, lon)| lon));
}

fn install_vectors(b: &mut Builder) {
    b.class(types::DOC_VECTOR)
        .method("float getMagnitude()", |_, a| {
            let field = field(&a[0])?;
            field.with_vector(|vector| Value::Float(Elements::of(field.kind).magnitude(vector)))
        })
        .method("float[] getVectorValue()", |_, a| {
            field(&a[0])?.with_vector(|vector| {
                Value::array(ty::FLOAT, vector.iter().map(|number| Value::Float(*number)).collect())
            })
        });
}

// Runtime fields.

/// Values one script may emit for a document.
const MAX_VALUES: usize = 100;
/// Characters all its values may have together.
const MAX_CHARS: usize = 1024 * 1024;

fn emit(vm: &mut Vm, value: Value) -> Result {
    let emitted = &mut vm.globals.emitted;
    if emitted.len() == MAX_VALUES {
        return Err(too_many(vm, MAX_VALUES + 1, "values", MAX_VALUES));
    }
    emitted.push(value);
    Ok(Value::Null)
}

fn too_many(vm: &Vm, count: usize, what: &str, most: usize) -> crate::error::Thrown {
    illegal_argument(format!(
        "Runtime field [{}] is emitting [{count}] {what} while the maximum number of values allowed is [{most}]",
        vm.globals.field
    ))
}

fn emit_text(vm: &mut Vm, a: &[Value]) -> Result {
    if vm.program.context == Context::IpField {
        let Ok(text) = a[0].as_str() else {
            return Err(null_pointer(
                "Cannot invoke \"String.getBytes(java.nio.charset.Charset)\" because \"ipString\" is null",
            ));
        };
        let address =
            text.parse().map_err(|_| illegal_argument(format!("'{text}' is not an IP string literal.")))?;
        return emit(vm, Value::str(show_ip(address)));
    }
    if a[0].is_null() {
        return Err(null_pointer("Cannot invoke \"String.length()\" because \"v\" is null"));
    }
    let length = |value: &Value| value.text().map_or(0, |text| text.len());
    let before: usize = vm.globals.emitted.iter().map(length).sum();
    let chars = before + length(&a[0]);
    if chars > MAX_CHARS {
        return Err(too_many(vm, chars, "characters", MAX_CHARS));
    }
    emit(vm, a[0].clone())
}

fn emit_named(vm: &mut Vm, name: &Value, value: &Value) -> Result {
    let Value::Str(_) = name else {
        return Err(wrong_class(name, ty::STRING));
    };
    let same =
        |pair: &&Value| matches!(pair, Value::List(pair) if pair.get(0).is_some_and(|n| n.equals(name)));
    if vm.globals.emitted.iter().filter(same).count() == MAX_VALUES {
        return Err(too_many(vm, MAX_VALUES + 1, "values", MAX_VALUES));
    }
    meter::reserve(4 * size_of::<Value>())?;
    vm.globals.emitted.push(Value::list(vec![name.clone(), value.clone()]));
    Ok(Value::Null)
}

fn install_emits(b: &mut Builder) {
    for class in [types::EMIT_LONG, types::EMIT_DATE] {
        b.class(class).fixed("void emit(long)", |vm, a| emit(vm, a[0].clone()));
    }
    b.class(types::EMIT_BOOLEAN).fixed("void emit(boolean)", |vm, a| emit(vm, a[0].clone()));
    b.class(types::EMIT_DOUBLE).fixed("void emit(double)", |vm, a| emit(vm, a[0].clone()));
    b.class(types::EMIT_STRING).fixed("void emit(String)", emit_text);
    b.class(types::EMIT_GEOMETRY).fixed("void emit(Object)", |vm, a| match &a[0] {
        Value::Str(_) => emit(vm, a[0].clone()),
        shape => {
            let text = json::write(shape)?;
            emit(vm, Value::str(text))
        }
    });
    b.class(types::EMIT_POINT).fixed("void emit(double, double)", |vm, a| {
        emit(vm, Value::obj(GeoPoint { lat: a[0].to_f64(), lon: a[1].to_f64() }))
    });
    b.class(types::EMIT_DATE).fixed("long parse(def)", |vm, a| {
        if a[0].is_null() {
            return Err(null_pointer("Cannot invoke \"Object.toString()\" because \"str\" is null"));
        }
        let text = a[0].to_text()?;
        let read = match vm.docs.host() {
            Some(host) => host.parse_date(&text),
            None => crate::docs::default_date(&text),
        };
        read.map(Value::Long).map_err(|why| {
            let cause = throw(types::DATE_TIME_PARSE, "Failed to parse with all enclosed parsers");
            illegal_argument(why).because(&cause)
        })
    });
    b.class(types::EMIT_COMPOSITE)
        .fixed("void emit(String, Object)", |vm, a| emit_named(vm, &a[0], &a[1]))
        .fixed("void emit(Map)", |vm, a| {
            if !a[0].is_null() {
                for (name, value) in super::map::entries(vm, &a[0])? {
                    emit_named(vm, &name, &value)?;
                }
            }
            Ok(Value::Null)
        });
}

/// Hands a value that was emitted to the host.
pub(crate) fn collect(value: &Value, out: &mut Values) {
    match value {
        Value::Long(v) => out.push_long(*v),
        Value::Bool(v) => out.push_bool(*v),
        Value::Double(v) => out.push_double(*v),
        Value::Str(text) => out.push_str(text.as_str()),
        other => {
            if let Some(point) = other.as_obj::<GeoPoint>() {
                out.push_point(point.lat, point.lon);
            }
        }
    }
}

/// Puts what a composite field emitted together by name.
pub(crate) fn composite(emitted: Vec<Value>) -> Result<Vec<(String, Vec<Json>)>> {
    let mut fields: Vec<(String, Vec<Json>)> = Vec::new();
    for pair in &emitted {
        let Value::List(pair) = pair else { continue };
        let (name, value) = (pair.get(0).unwrap_or_default(), pair.get(1).unwrap_or_default());
        let (name, value) = (name.as_str()?, json::to_json(&value)?);
        match fields.iter_mut().find(|(known, _)| known == name) {
            Some((_, values)) => values.push(value),
            None => fields.push((name.to_string(), vec![value])),
        }
    }
    Ok(fields)
}

// Grok and dissect.

fn extract(_: &mut Vm, a: &[Value]) -> Result {
    let Some(extractor) = a[0].as_obj::<Extractor>() else {
        return Err(wrong_class(&a[0], ty::class(types::GROUP_EXTRACTOR)));
    };
    let map = Map::new(MapKind::Linked);
    match extractor {
        Extractor::Dissect(dissect) => {
            if a[1].is_null() {
                return Ok(Value::Null);
            }
            let text = chars(&a[1])?;
            meter::work(text.as_str().len());
            meter::reserve(text.as_str().len() * 2)?;
            let Some(found) = dissect.extract(text.as_str()) else { return Ok(Value::Null) };
            for (name, value) in found {
                map.put(Value::str(name), Value::str(value));
            }
        }
        Extractor::Grok(grok) => {
            let text = chars(&a[1]).map_err(|_| {
                null_pointer(
                    "Cannot invoke \"String.getBytes(java.nio.charset.Charset)\" because \"text\" is null",
                )
            })?;
            meter::work(text.as_str().len() * 8);
            meter::reserve(text.as_str().len() * 2)?;
            let found = grok
                .extract(text.as_str())
                .map_err(|_| throw(types::RUNTIME_EXCEPTION, "grok pattern matching took too many steps"))?;
            let Some((_, found)) = found else { return Ok(Value::Null) };
            // A name that captures several times has a list.
            let mut fields: Vec<(&str, Vec<Value>)> = Vec::new();
            for Found { name, text, kind } in found {
                let value = converted(text, kind)?;
                match fields.iter_mut().find(|(known, _)| *known == name) {
                    Some((_, values)) => values.push(value),
                    None => fields.push((name, vec![value])),
                }
            }
            for (name, mut values) in fields {
                let value = if values.len() == 1 { values.remove(0) } else { Value::list(values) };
                map.put(Value::str(name), value);
            }
        }
    }
    Ok(Value::Map(map))
}

fn converted(text: &str, kind: Kind) -> Result {
    let value = match kind {
        Kind::Text => Some(Value::str(text)),
        Kind::Int => text.parse().ok().map(Value::Int),
        Kind::Long => text.parse().ok().map(Value::Long),
        Kind::Float => text.parse().ok().map(Value::Float),
        Kind::Double => text.parse().ok().map(Value::Double),
        Kind::Boolean => Some(Value::Bool(text.eq_ignore_ascii_case("true"))),
    };
    value.ok_or_else(|| crate::error::number_format(format!("For input string: \"{text}\"")))
}
