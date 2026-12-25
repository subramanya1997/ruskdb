//! What a script returns for another script, which may run on another thread
//! or another day.

use serde::{Deserialize, Serialize};

use crate::api::big::Whole;
use crate::api::collections::as_list;
use crate::api::{formats, spans};
use crate::elastic::{Bytes, GeoPoint};
use crate::error::Thrown;
use crate::map::{Map, MapKind};
use crate::meter;
use crate::time::calendar::Instant;
use crate::time::zone::Zone;
use crate::time::{Temporal, calendar};
use crate::types::{self, Base, Ty, ty};
use crate::value::{List, ListKind, Value};

/// A value that does not belong to a thread. Tells apart what JSON does not:
/// integers from longs, sets from lists, dates from strings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Sent {
    Null,
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Text(Box<str>),
    /// A `BigInteger`, in decimal digits.
    Whole(Box<str>),
    List(Vec<Sent>),
    Array(Items, Vec<Sent>),
    /// Whether it keeps the order of what is in it, as maps also may.
    Set(bool, Vec<Sent>),
    Map(bool, Vec<(Box<str>, Sent)>),
    Point(f64, f64),
    /// A `ZonedDateTime`: seconds and nanoseconds since 1970, and its zone.
    Moment(i64, u32, Box<str>),
    /// A `Date`, in milliseconds.
    Date(i64),
    Length(spans::Length),
}

/// What an array has in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Items {
    Bytes,
    Ints,
    Longs,
    Floats,
    Doubles,
    Objects,
}

/// Values may be nested as deep as this.
const DEEP: u32 = 200;

/// Why a value cannot be sent.
pub(crate) enum Unfit {
    /// It is of this class, or has something of this class in it.
    Class(String),
    /// A map has a key of this class.
    Key(String),
    /// It is part of itself, or as good as that.
    Endless,
    /// The run is over.
    Thrown(Thrown),
}

impl From<Thrown> for Unfit {
    fn from(thrown: Thrown) -> Self {
        Unfit::Thrown(thrown)
    }
}

/// Copies a value during a run, against whose memory and work it counts.
pub(crate) fn pack(value: &Value) -> Result<Sent, Unfit> {
    Packing::default().pack(value, 0)
}

/// One value may be in many places, each of which gets a copy.
#[derive(Default)]
struct Packing {
    count: usize,
    bytes: usize,
}

impl Packing {
    fn pack(&mut self, value: &Value, depth: u32) -> Result<Sent, Unfit> {
        if depth > DEEP {
            return Err(Unfit::Endless);
        }
        self.count += 1;
        self.bytes += size_of::<Sent>();
        if let Value::Str(text) = value {
            self.bytes += text.as_str().len();
        }
        meter::reserve(self.bytes)?;
        if self.count.is_multiple_of(1024) {
            meter::work(1024);
            meter::check(None)?;
        }
        Ok(match value {
            Value::Null => Sent::Null,
            Value::Bool(v) => Sent::Bool(*v),
            Value::Byte(v) => Sent::Byte(*v),
            Value::Short(v) => Sent::Short(*v),
            Value::Int(v) => Sent::Int(*v),
            Value::Long(v) => Sent::Long(*v),
            Value::Float(v) => Sent::Float(*v),
            Value::Double(v) => Sent::Double(*v),
            Value::Str(text) => Sent::Text(text.as_str().into()),
            Value::Char(_) => return Err(Unfit::Class(value.class_name())),
            Value::List(list) => {
                let unfit = || Unfit::Class(value.class_name());
                match list.kind {
                    ListKind::ArrayDeque | ListKind::PriorityQueue => return Err(unfit()),
                    ListKind::Array(of) => {
                        let kind = Items::of(of).ok_or_else(unfit)?;
                        Sent::Array(kind, self.all(&list.to_vec(), depth)?)
                    }
                    _ => Sent::List(self.all(&list.to_vec(), depth)?),
                }
            }
            Value::Map(map) if map.set => {
                let items: Vec<Value> = map.entries().map(|(key, _)| key).collect();
                Sent::Set(map.kind == MapKind::Linked, self.all(&items, depth)?)
            }
            Value::Map(map) => {
                let mut entries = Vec::with_capacity(map.len());
                for (key, value) in map.entries() {
                    let Value::Str(key) = &key else { return Err(Unfit::Key(key.class_name())) };
                    self.bytes += key.as_str().len();
                    entries.push((key.as_str().into(), self.pack(&value, depth + 1)?));
                }
                let keeps_order = matches!(map.kind, MapKind::Linked | MapKind::Context | MapKind::Frozen);
                Sent::Map(keeps_order, entries)
            }
            Value::Obj(_) => self.object(value, depth)?,
        })
    }

    fn all(&mut self, items: &[Value], depth: u32) -> Result<Vec<Sent>, Unfit> {
        items.iter().map(|item| self.pack(item, depth + 1)).collect()
    }

    fn object(&mut self, value: &Value, depth: u32) -> Result<Sent, Unfit> {
        let unfit = || Unfit::Class(value.class_name());
        if let Some(GeoPoint { lat, lon }) = value.as_obj() {
            return Ok(Sent::Point(*lat, *lon));
        }
        if let Some(Whole(number)) = value.as_obj() {
            return Ok(Sent::Whole(number.to_string().into()));
        }
        if let Some(Bytes(bytes)) = value.as_obj() {
            meter::reserve(bytes.len() * size_of::<Sent>())?;
            return Ok(Sent::Array(Items::Bytes, bytes.iter().map(|b| Sent::Byte(*b as i8)).collect()));
        }
        if let Some(moment @ Temporal::Zoned(_, _, zone)) = value.as_obj() {
            let calendar::Instant { seconds, nanos } = moment.instant()?.ok_or_else(unfit)?;
            return Ok(Sent::Moment(seconds, nanos, zone.id().into()));
        }
        if let Some(millis) = formats::millis_of(value) {
            return Ok(Sent::Date(millis));
        }
        if let Some(length) = spans::length_of(value) {
            return Ok(Sent::Length(length));
        }
        let is = |class| value.class().is_some_and(|own| own.is_a(class));
        match as_list(value) {
            Some(items) if is(types::SET) => Ok(Sent::Set(false, self.all(&items, depth)?)),
            Some(items) if is(types::LIST) => Ok(Sent::List(self.all(&items, depth)?)),
            _ => Err(unfit()),
        }
    }
}

impl Items {
    fn of(items: Ty) -> Option<Items> {
        match items {
            ty::BYTE => Some(Items::Bytes),
            ty::INT => Some(Items::Ints),
            ty::LONG => Some(Items::Longs),
            ty::FLOAT => Some(Items::Floats),
            ty::DOUBLE => Some(Items::Doubles),
            ty::BOOL | ty::CHAR | ty::SHORT => None,
            _ => Some(Items::Objects),
        }
    }

    fn ty(self) -> Ty {
        match self {
            Items::Bytes => ty::BYTE,
            Items::Ints => ty::INT,
            Items::Longs => ty::LONG,
            Items::Floats => ty::FLOAT,
            Items::Doubles => ty::DOUBLE,
            Items::Objects => Ty { base: Base::Def, dims: 0 },
        }
    }
}

impl Sent {
    /// About how many bytes it takes.
    pub fn size(&self) -> usize {
        let of_all = |items: &[Sent]| items.iter().map(Sent::size).sum::<usize>();
        size_of::<Sent>()
            + match self {
                Sent::Text(text) | Sent::Whole(text) | Sent::Moment(_, _, text) => text.len(),
                Sent::List(items) | Sent::Array(_, items) | Sent::Set(_, items) => of_all(items),
                Sent::Map(_, entries) => {
                    entries.iter().map(|(key, value)| size_of::<Box<str>>() + key.len() + value.size()).sum()
                }
                _ => 0,
            }
    }

    /// The value on this thread.
    pub(crate) fn unpack(&self) -> Value {
        let all = |items: &[Sent]| items.iter().map(Sent::unpack).collect::<Vec<_>>();
        let kind = |linked: bool| if linked { MapKind::Linked } else { MapKind::Hash };
        match self {
            Sent::Null => Value::Null,
            Sent::Bool(v) => Value::Bool(*v),
            Sent::Byte(v) => Value::Byte(*v),
            Sent::Short(v) => Value::Short(*v),
            Sent::Int(v) => Value::Int(*v),
            Sent::Long(v) => Value::Long(*v),
            Sent::Float(v) => Value::Float(*v),
            Sent::Double(v) => Value::Double(*v),
            Sent::Text(text) => Value::str(text.clone()),
            Sent::Whole(digits) => digits.parse().map_or(Value::Null, |number| Value::obj(Whole(number))),
            Sent::List(items) => Value::list(all(items)),
            Sent::Array(kind, items) => Value::List(List::new(ListKind::Array(kind.ty()), all(items))),
            Sent::Set(linked, items) => {
                let set = Map::new_set(kind(*linked));
                for item in all(items) {
                    set.put(item, Value::Null);
                }
                Value::Map(set)
            }
            Sent::Map(linked, entries) => {
                let map = Map::new(kind(*linked));
                entries.iter().for_each(|(key, value)| map.put_str(key, value.unpack()));
                Value::Map(map)
            }
            Sent::Point(lat, lon) => Value::obj(GeoPoint { lat: *lat, lon: *lon }),
            Sent::Moment(seconds, nanos, zone) => {
                let at = Instant { seconds: *seconds, nanos: *nanos };
                let moment = Zone::named(zone).and_then(|zone| Temporal::at_zone(at, zone));
                moment.map_or(Value::Null, Value::obj)
            }
            Sent::Date(millis) => formats::date_of(*millis),
            Sent::Length(length) => length.value(),
        }
    }
}
