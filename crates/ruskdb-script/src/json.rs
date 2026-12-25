//! JSON to values and back. Objects keep the order of their keys, which a
//! detour through `serde_json::Value` would lose.

use std::cell::{Cell, RefCell};
use std::fmt;

use base64::Engine;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserializer, Serialize, Serializer};

use crate::docs::DocValues;
use crate::elastic::{Bytes, GeoBox, GeoPoint, Vector};
use crate::error::{Result, Thrown, illegal_argument, throw, throw_bare};
use crate::map::{Map, MapKind};
use crate::meter;
use crate::ops::wrong_class;
use crate::types::{self, ty};
use crate::value::{List, ListKind, Value, compare_doubles};

/// Objects and arrays nested deeper than this are refused. `serde_json` has
/// a bound of its own when it reads, which is lower.
const DEEP: u32 = 200;

/// Reads JSON text. The kind is that of the maps it makes.
pub(crate) fn read(text: &str, kind: MapKind) -> std::result::Result<Value, String> {
    let mut reader = serde_json::Deserializer::from_str(text);
    let value = Reader(kind).deserialize(&mut reader).map_err(|e| e.to_string())?;
    reader.end().map_err(|e| e.to_string())?;
    Ok(value)
}

/// Reads JSON for a script. What follows the first value is ignored unless
/// `strict` says that nothing may.
pub(crate) fn load(text: &str, strict: bool) -> Result {
    meter::work(text.len());
    meter::reserve(text.len() * 4)?;
    let mut reader = serde_json::Deserializer::from_str(text);
    let value = Reader(MapKind::Hash).deserialize(&mut reader).map_err(|error| unreadable(&error))?;
    if strict && let Err(error) = reader.end() {
        let message =
            format!("The input {text} is not valid JSON and the strict_json_parsing parameter is true");
        return Err(illegal_argument(message).because(&unreadable(&error)));
    }
    Ok(value)
}

fn unreadable(error: &serde_json::Error) -> Thrown {
    let place = format!("[{}:{}]", error.line(), error.column());
    if error.is_eof() {
        return throw(types::X_CONTENT_EOF, format!("{place} Unexpected end of file"))
            .because(&throw_bare(types::JSON_EOF));
    }
    let text = error.to_string();
    let why = text.rsplit_once(" at line ").map_or(text.as_str(), |(why, _)| why);
    throw(types::X_CONTENT_PARSE, format!("{place} {why}")).because(&throw(types::JSON_PARSE, why))
}

pub(crate) fn from_json(json: &serde_json::Value, kind: MapKind) -> Value {
    Reader(kind).deserialize(json).unwrap_or_default()
}

#[derive(Clone, Copy)]
struct Reader(MapKind);

impl<'de> DeserializeSeed<'de> for Reader {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, from: D) -> std::result::Result<Value, D::Error> {
        from.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Reader {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Value, E> {
        Ok(whole(v))
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Value, E> {
        Ok(match i64::try_from(v) {
            Ok(v) => whole(v),
            Err(_) => Value::obj(crate::api::big::Whole(v.into())),
        })
    }

    fn visit_f64<E>(self, v: f64) -> std::result::Result<Value, E> {
        Ok(Value::Double(v))
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Value, E> {
        Ok(Value::str(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut from: A) -> std::result::Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = from.next_element_seed(self)? {
            items.push(item);
        }
        let kind = if self.0 == MapKind::Frozen { ListKind::Frozen } else { ListKind::ArrayList };
        Ok(Value::List(List::new(kind, items)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut from: A) -> std::result::Result<Value, A::Error> {
        let map = Map::new(self.0);
        while let Some(key) = from.next_key::<String>()? {
            if map.get_str(&key).is_some() {
                return Err(serde::de::Error::custom(format!("Duplicate field '{key}'")));
            }
            map.put(Value::str(key), from.next_value_seed(self)?);
        }
        Ok(Value::Map(map))
    }
}

/// Whole numbers are as small as they can be, like Java's JSON reader has them.
fn whole(v: i64) -> Value {
    i32::try_from(v).map_or(Value::Long(v), Value::Int)
}

pub(crate) fn to_json(value: &Value) -> Result<serde_json::Value> {
    let state = State::default();
    serde_json::to_value(Written { value, depth: 0, state: &state }).map_err(|error| state.failure(error))
}

/// The same, with words in place of what cannot be written.
pub(crate) fn to_json_or_say_so(value: &Value) -> Result<serde_json::Value> {
    let state = State { says_so: true, ..State::default() };
    serde_json::to_value(Written { value, depth: 0, state: &state }).map_err(|error| state.failure(error))
}

pub(crate) fn write(value: &Value) -> Result<String> {
    let mut bounded = Bounded(Vec::new());
    let state = State::default();
    serde_json::to_writer(&mut bounded, &Written { value, depth: 0, state: &state })
        .map_err(|error| state.failure(error))?;
    String::from_utf8(bounded.0).map_err(|e| illegal_argument(e.to_string()))
}

/// What the parts of a value being written share.
#[derive(Default)]
struct State {
    /// Values so far. One value can stand in many places.
    count: Cell<usize>,
    failed: RefCell<Option<Thrown>>,
    /// Whether something that cannot be written is no failure.
    says_so: bool,
}

impl State {
    fn failure(&self, error: serde_json::Error) -> Thrown {
        self.failed.take().unwrap_or_else(|| illegal_argument(error.to_string()))
    }

    /// Fails with an exception, which serde's errors cannot carry.
    fn fail<E: serde::ser::Error>(&self, thrown: Thrown) -> E {
        *self.failed.borrow_mut() = Some(thrown);
        E::custom("failed")
    }
}

/// Text that may not outgrow the memory of the run.
struct Bounded(Vec<u8>);

impl std::io::Write for Bounded {
    fn write(&mut self, more: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + more.len() > self.0.capacity() {
            meter::reserve((self.0.len() + more.len()) * 2).map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        }
        self.0.extend_from_slice(more);
        Ok(more.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Written<'a> {
    value: &'a Value,
    depth: u32,
    state: &'a State,
}

impl Written<'_> {
    fn below<'b>(&'b self, value: &'b Value) -> Written<'b> {
        Written { value, depth: self.depth + 1, state: self.state }
    }

    fn list<S: Serializer>(&self, items: &[Value], to: S) -> std::result::Result<S::Ok, S::Error> {
        let mut seq = to.serialize_seq(Some(items.len()))?;
        for value in items {
            seq.serialize_element(&self.below(value))?;
        }
        seq.end()
    }
}

impl Serialize for Written<'_> {
    fn serialize<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        if self.depth > DEEP {
            return Err(self.state.fail(illegal_argument("Iterable object is self-referencing itself")));
        }
        self.state.count.set(self.state.count.get() + 1);
        if self.state.count.get().is_multiple_of(1024) {
            meter::work(1024);
            let size = self.state.count.get() * size_of::<serde_json::Value>();
            meter::reserve(size)
                .and_then(|()| meter::check(None))
                .map_err(|thrown| self.state.fail(thrown))?;
        }
        match self.value {
            Value::Null => to.serialize_unit(),
            Value::Bool(v) => to.serialize_bool(*v),
            Value::Byte(_) | Value::Short(_) | Value::Int(_) | Value::Long(_) => {
                to.serialize_i64(self.value.to_i64())
            }
            Value::Float(v) if v.is_finite() => to.serialize_f64(short(*v)),
            Value::Double(v) if v.is_finite() => to.serialize_f64(*v),
            Value::Str(text) => to.serialize_str(text.as_str()),
            Value::List(list) if matches!(list.kind, ListKind::Array(ty::BYTE)) => {
                let bytes =
                    List::with(list, |items| items.iter().map(|v| v.to_i32() as u8).collect::<Vec<u8>>());
                to.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
            }
            Value::List(list) if matches!(list.kind, ListKind::Array(ty::CHAR)) => self.unknown(to),
            Value::List(list) => self.list(&list.to_vec(), to),
            Value::Map(map) if map.set => {
                let items: Vec<Value> = map.entries().map(|(key, _)| key).collect();
                self.list(&items, to)
            }
            Value::Map(map) => {
                let entries = map.entries();
                let mut out = to.serialize_map(Some(entries.len()))?;
                for (key, value) in entries.iter() {
                    let key = match key {
                        Value::Str(key) => key.as_str(),
                        Value::Null => {
                            return Err(self.state.fail(illegal_argument("Field name cannot be null")));
                        }
                        other => return Err(self.state.fail(wrong_class(other, ty::STRING))),
                    };
                    out.serialize_entry(key, &self.below(value))?;
                }
                out.end()
            }
            Value::Obj(_) => self.object(to),
            Value::Float(_) | Value::Double(_) => to.serialize_str(&self.value.to_text().unwrap_or_default()),
            Value::Char(_) => self.unknown(to),
        }
    }
}

impl Written<'_> {
    fn object<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        let value = self.value;
        if let Some(DocValues(field)) = value.as_obj() {
            return self.list(&field.all(), to);
        }
        if let Some(point) = value.as_obj::<GeoPoint>() {
            let mut out = to.serialize_map(Some(2))?;
            out.serialize_entry("lat", &point.lat)?;
            out.serialize_entry("lon", &point.lon)?;
            return out.end();
        }
        if let Some(found) = value.as_obj::<GeoBox>() {
            let corner = |point: GeoPoint| serde_json::json!({ "lat": point.lat, "lon": point.lon });
            let mut out = to.serialize_map(Some(2))?;
            out.serialize_entry("top_left", &corner(found.top_left))?;
            out.serialize_entry("bottom_right", &corner(found.bottom_right))?;
            return out.end();
        }
        if let Some(Bytes(bytes)) = value.as_obj() {
            return to.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
        }
        if let Some(vector) = value.as_obj::<Vector>() {
            return to.collect_seq(vector.numbers.iter().map(|v| short(*v)));
        }
        if let Some(number) = crate::api::big::to_json(value) {
            return number.serialize(to);
        }
        if let Some(view) = crate::api::collections::as_list(value) {
            return self.list(&view, to);
        }
        match crate::api::text_for_json(value) {
            Some(text) => to.serialize_str(&text),
            None => self.unknown(to),
        }
    }

    fn unknown<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        let class = self.value.class_name();
        // Of these the entries are asked for, which they do not tell.
        if self.value.class().is_some_and(|class| class.is_a(types::MAP)) {
            return Err(self.state.fail(throw_bare(types::UNSUPPORTED)));
        }
        if self.state.says_so {
            return to.serialize_str("<unserializable>");
        }
        let why = format!("cannot write xcontent for unknown value of type class {class}");
        Err(self.state.fail(illegal_argument(why)))
    }
}

/// The shortest number that reads back as this float, not its exact value.
fn short(v: f32) -> f64 {
    let read: f64 = v.to_string().parse().unwrap_or(v as f64);
    if compare_doubles(read, v as f64).is_eq() { v as f64 } else { read }
}
