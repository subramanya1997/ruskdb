//! The documents a script reads: what the host has to provide, and `doc` and
//! `field` on top of it.
//!
//! A field is resolved to a column of the host once. Its values are read once
//! per document, into buffers that are used again for the next one.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use crate::api::vectors::{Elements, Own};
use crate::elastic::{Bytes, GeoPoint, IpAddress, Vector};
use crate::error::{Refusal, Result, illegal_argument, illegal_state, throw};
use crate::ir::Program;
use crate::map::MapKind;
use crate::text::Out;
use crate::time::Temporal;
use crate::time::calendar::Instant;
use crate::time::zone::Zone;
use crate::types::{self, ClassId, MAP};
use crate::value::{Object, Value};
use crate::vm::Vm;

/// What a column holds. It decides which method of `Values` the host calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Whole numbers: `push_long`. In `doc` all of them are `long`; only
    /// `field(...)` tells their sizes apart.
    Long,
    Integer,
    Short,
    Byte,
    /// `unsigned_long`: `push_long` with the bits of the number.
    UnsignedLong,
    /// Fractions: `push_double`. In `doc` all of them are `double`.
    Double,
    Float,
    HalfFloat,
    ScaledFloat,
    /// `push_bool`.
    Boolean,
    /// Milliseconds since 1970: `push_long`.
    Date,
    /// Nanoseconds since 1970: `push_long`.
    DateNanos,
    /// Keywords and everything else that is text: `push_str`.
    Keyword,
    /// Addresses as text, in their shortest form: `push_str`.
    Ip,
    /// `push_point`.
    GeoPoint,
    /// `push_bytes`.
    Binary,
    /// Numbers of a dense vector: `push_vector`.
    DenseVector,
    /// The same, for vectors of bytes.
    ByteVector,
    /// The same, with eight bits in each number.
    BitVector,
}

impl FieldKind {
    fn is_fraction(self) -> bool {
        use FieldKind::*;
        matches!(self, Double | Float | HalfFloat | ScaledFloat)
    }

    fn is_whole(self) -> bool {
        use FieldKind::*;
        matches!(self, Long | Integer | Short | Byte | UnsignedLong)
    }
}

/// A field of the host, resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    /// The host's own number for it, passed back to `read`.
    pub id: usize,
    pub kind: FieldKind,
}

/// Gives scripts access to the documents of one segment.
pub trait Host {
    /// Resolves a field: `None` if the mapping has no such field, or an error
    /// if its values cannot be read this way, as with most `text` fields.
    fn column(&self, field: &str) -> std::result::Result<Option<Column>, String>;

    /// The same for `field('name')`, which may know more fields than `doc`
    /// does, or have other values for them.
    fn given(&self, field: &str) -> std::result::Result<Option<Column>, String> {
        self.column(field)
    }

    /// Adds the values a document has in a column, sorted as doc values are.
    fn read(&self, column: usize, doc: u32, out: &mut Values) -> std::result::Result<(), Refusal>;

    /// The `_source` of a document as JSON.
    fn source(&self, _doc: u32) -> std::result::Result<Option<Cow<'_, str>>, String> {
        Ok(None)
    }

    /// Values for `params._fields`, as JSON.
    fn stored(&self, _field: &str, _doc: u32) -> Option<Vec<serde_json::Value>> {
        None
    }

    /// Reads a date for `parse(...)` in the script of a runtime field, by the
    /// format of the field.
    fn parse_date(&self, text: &str) -> std::result::Result<i64, String> {
        default_date(text)
    }

    /// Makes `randomScore` differ between indices and shards.
    fn salt(&self) -> i32 {
        0
    }

    /// How many documents the shard has in segments before this one.
    fn first_doc(&self) -> u32 {
        0
    }
}

/// `strict_date_optional_time||epoch_millis`
pub(crate) fn default_date(text: &str) -> std::result::Result<i64, String> {
    let read = crate::time::parse::optional_time(text).and_then(|time| time.millis().ok());
    let read = read.or_else(|| text.parse().ok());
    read.ok_or_else(|| {
        format!("failed to parse date field [{text}] with format [strict_date_optional_time||epoch_millis]")
    })
}

/// The values of one document in one column.
#[derive(Debug, Default)]
pub struct Values {
    longs: Vec<i64>,
    doubles: Vec<f64>,
    points: Vec<(f64, f64)>,
    vector: Vec<f32>,
    /// How long it is, if the numbers do not say it exactly.
    length: Option<f32>,
    /// Strings and binary values, one after the other, and where each ends.
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Values {
    pub fn push_long(&mut self, value: i64) {
        self.longs.push(value);
    }

    pub fn push_double(&mut self, value: f64) {
        self.doubles.push(value);
    }

    pub fn push_bool(&mut self, value: bool) {
        self.longs.push(value as i64);
    }

    pub fn push_str(&mut self, value: &str) {
        self.push_bytes(value.as_bytes());
    }

    pub fn push_bytes(&mut self, value: &[u8]) {
        self.bytes.extend_from_slice(value);
        self.ends.push(self.bytes.len());
    }

    pub fn push_point(&mut self, lat: f64, lon: f64) {
        self.points.push((lat, lon));
    }

    /// Runtime fields count their booleans, and give the false ones first.
    pub(crate) fn sort_longs(&mut self) {
        self.longs.sort_unstable();
    }

    /// The numbers of the vector, and how long it is if they are rounded and
    /// that is known better. A document has at most one.
    pub fn push_vector(&mut self, value: &[f32], length: Option<f32>) {
        self.vector.extend_from_slice(value);
        self.length = length;
    }

    pub fn clear(&mut self) {
        self.longs.clear();
        self.doubles.clear();
        self.points.clear();
        self.vector.clear();
        self.length = None;
        self.bytes.clear();
        self.ends.clear();
    }

    // For reading what `emit` collected.

    pub fn longs(&self) -> &[i64] {
        &self.longs
    }

    pub fn doubles(&self) -> &[f64] {
        &self.doubles
    }

    pub fn points(&self) -> &[(f64, f64)] {
        &self.points
    }

    pub fn strings(&self) -> impl Iterator<Item = Cow<'_, str>> {
        (0..self.ends.len()).filter_map(|at| self.piece(at)).map(String::from_utf8_lossy)
    }

    fn piece(&self, at: usize) -> Option<&[u8]> {
        let end = *self.ends.get(at)?;
        let start = if at == 0 { 0 } else { self.ends[at - 1] };
        self.bytes.get(start..end)
    }
}

/// The values of a field as expressions see them: all as doubles.
pub(crate) struct Numbers<'a> {
    values: &'a Values,
    kind: Option<FieldKind>,
}

impl Numbers<'_> {
    pub fn len(&self) -> usize {
        if self.kind.is_some_and(FieldKind::is_fraction) {
            self.values.doubles.len()
        } else {
            self.values.longs.len()
        }
    }

    pub fn at(&self, at: usize) -> Option<f64> {
        if self.kind.is_some_and(FieldKind::is_fraction) {
            return self.values.doubles.get(at).copied();
        }
        let value = *self.values.longs.get(at)?;
        Some(match self.kind {
            Some(FieldKind::UnsignedLong) => value as u64 as f64,
            Some(FieldKind::DateNanos) => value.div_euclid(1_000_000) as f64,
            _ => value as f64,
        })
    }

    pub fn first(&self) -> Option<f64> {
        self.at(0)
    }
}

/// A field of the mapping, with what the current document has in it.
pub(crate) struct DocField {
    pub name: Box<str>,
    /// None for fields that do not exist, which `field(...)` allows.
    pub kind: Option<FieldKind>,
    column: usize,
    /// The turn the values are from.
    loaded: Cell<u64>,
    pub values: RefCell<Values>,
}

impl DocField {
    pub fn len(&self) -> usize {
        let values = self.values.borrow();
        match self.kind {
            None => 0,
            Some(kind) => match kind {
                kind if kind.is_fraction() => values.doubles.len(),
                FieldKind::GeoPoint => values.points.len(),
                FieldKind::Keyword | FieldKind::Ip | FieldKind::Binary => values.ends.len(),
                FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector => {
                    usize::from(!values.vector.is_empty())
                }
                _ => values.longs.len(),
            },
        }
    }

    /// A value as `doc['name']` gives it.
    pub fn get(&self, at: usize) -> Option<Value> {
        let values = self.values.borrow();
        let long = || values.longs.get(at).copied();
        Some(match self.kind? {
            kind if kind.is_whole() => Value::Long(long()?),
            kind if kind.is_fraction() => Value::Double(*values.doubles.get(at)?),
            FieldKind::Boolean => Value::Bool(long()? != 0),
            FieldKind::Date => zoned(Instant::from_millis(long()?)),
            FieldKind::DateNanos => zoned(Instant::from_nanos(long()?)),
            FieldKind::Keyword | FieldKind::Ip => {
                Value::str(String::from_utf8_lossy(values.piece(at)?).into_owned())
            }
            FieldKind::Binary => Value::obj(Bytes(values.piece(at)?.into())),
            FieldKind::GeoPoint => {
                let (lat, lon) = *values.points.get(at)?;
                Value::obj(GeoPoint { lat, lon })
            }
            FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector => {
                let elements = Elements::of(self.kind);
                (at == 0 && !values.vector.is_empty()).then(|| {
                    Value::obj(Vector {
                        numbers: values.vector.as_slice().into(),
                        elements,
                        length: values.length,
                    })
                })?
            }
            _ => return None,
        })
    }

    /// A value as `field('name')` gives it, which has classes of its own for
    /// addresses and bytes.
    pub fn get_new(&self, at: usize) -> Option<Value> {
        let value = self.get(at)?;
        Some(match self.kind? {
            FieldKind::Integer => Value::Int(value.to_i32()),
            FieldKind::Short => Value::Short(value.to_i32() as i16),
            FieldKind::Byte => Value::Byte(value.to_i32() as i8),
            FieldKind::Float | FieldKind::HalfFloat => Value::Float(value.to_f64() as f32),
            FieldKind::Ip => match value.as_str().ok()?.parse() {
                Ok(address) => Value::obj(IpAddress(address)),
                Err(_) => value,
            },
            FieldKind::Binary => match value.as_obj::<Bytes>() {
                Some(bytes) => crate::api::buffer(&bytes.0),
                None => value,
            },
            _ => value,
        })
    }

    pub fn all(&self) -> Vec<Value> {
        (0..self.len()).filter_map(|at| self.get(at)).collect()
    }

    pub fn all_new(&self) -> Vec<Value> {
        (0..self.len()).filter_map(|at| self.get_new(at)).collect()
    }

    pub fn point(&self, at: usize) -> Option<(f64, f64)> {
        self.values.borrow().points.get(at).copied()
    }

    /// Reads the vector, or fails if the document has none.
    pub fn with_vector<T>(&self, read: impl FnOnce(Own<'_>) -> T) -> Result<T> {
        let values = self.values.borrow();
        if values.vector.is_empty() {
            return Err(no_vector());
        }
        Ok(read(Own { numbers: &values.vector, elements: Elements::of(self.kind), length: values.length }))
    }

    pub fn with_numbers<T>(&self, read: impl FnOnce(Numbers) -> T) -> T {
        read(Numbers { values: &self.values.borrow(), kind: self.kind })
    }

    pub fn is_vector(&self) -> bool {
        matches!(self.kind, Some(FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector))
    }
}

fn zoned(at: Instant) -> Value {
    // Values of a column are always within the years there are.
    Temporal::at_zone(at, Zone::UTC).map_or(Value::Null, Value::obj)
}

pub(crate) fn no_vector() -> crate::error::Thrown {
    illegal_argument(
        "Dense vector value missing for a field, use isEmpty() to check for a missing vector value",
    )
}

pub(crate) fn missing() -> crate::error::Thrown {
    illegal_state(
        "A document doesn't have a value for a field! \
         Use doc[<field>].size()==0 to check if a document is missing a field!",
    )
}

/// `doc['name']`: a list that cannot be changed.
pub(crate) struct DocValues(pub Rc<DocField>);

impl Object for DocValues {
    fn class(&self) -> ClassId {
        match self.0.kind {
            Some(kind) if kind.is_fraction() => types::DOC_DOUBLES,
            Some(FieldKind::Boolean) => types::DOC_BOOLEANS,
            Some(FieldKind::Date | FieldKind::DateNanos) => types::DOC_DATES,
            Some(FieldKind::Keyword | FieldKind::Ip) => types::DOC_STRINGS,
            Some(FieldKind::GeoPoint) => types::DOC_GEO_POINTS,
            Some(FieldKind::Binary) => types::DOC_BYTES,
            Some(FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector) => types::DOC_VECTOR,
            _ => types::DOC_LONGS,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        Value::list(self.0.all()).show(out)
    }

    fn equals(&self, other: &Value) -> bool {
        let own = Value::list(self.0.all());
        match other.as_obj::<DocValues>() {
            Some(other) => own.equals(&Value::list(other.0.all())),
            None => own.equals(other),
        }
    }

    fn hash_code(&self) -> i32 {
        Value::list(self.0.all()).hash_code()
    }
}

/// `field('name')`.
pub(crate) struct NewField(pub Rc<DocField>);

impl Object for NewField {
    fn class(&self) -> ClassId {
        match self.0.kind {
            None => types::EMPTY_FIELD,
            Some(kind) => match kind {
                FieldKind::Integer => types::INTEGER_FIELD,
                FieldKind::Short => types::SHORT_FIELD,
                FieldKind::Byte => types::BYTE_FIELD,
                FieldKind::UnsignedLong => types::UNSIGNED_LONG_FIELD,
                FieldKind::Double => types::DOUBLE_FIELD,
                FieldKind::Float => types::FLOAT_FIELD,
                FieldKind::HalfFloat => types::HALF_FLOAT_FIELD,
                FieldKind::ScaledFloat => types::SCALED_FLOAT_FIELD,
                FieldKind::Boolean => types::BOOLEAN_FIELD,
                FieldKind::Date => types::DATE_FIELD,
                FieldKind::DateNanos => types::DATE_NANOS_FIELD,
                FieldKind::Keyword => types::KEYWORD_FIELD,
                FieldKind::Ip => types::IP_FIELD,
                FieldKind::GeoPoint => types::GEO_POINT_FIELD,
                FieldKind::Binary => types::BINARY_FIELD,
                FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector => {
                    types::DENSE_VECTOR_FIELD
                }
                FieldKind::Long => types::LONG_FIELD,
            },
        }
    }
}

/// `doc` itself.
pub(crate) struct Lookup;

impl Object for Lookup {
    fn class(&self) -> ClassId {
        types::DOC_LOOKUP
    }
}

/// `params._fields`.
pub(crate) struct StoredLookup;

impl Object for StoredLookup {
    fn class(&self) -> ClassId {
        types::FIELDS_LOOKUP
    }
}

/// `params._fields.name`.
pub(crate) struct Stored(pub Value);

impl Object for Stored {
    fn class(&self) -> ClassId {
        types::FIELD_LOOKUP
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        visit(&self.0);
    }
}

/// The current document of the current segment.
#[derive(Default)]
pub(crate) struct Docs {
    host: Option<Rc<dyn Host>>,
    pub doc: u32,
    /// Grows with every document, so that old values are recognised.
    turn: u64,
    /// Fields the script names by constants, by their number in the program.
    known: Vec<Option<(Rc<DocField>, Value)>>,
    /// All fields looked up so far, by name.
    named: HashMap<Box<str>, Rc<DocField>>,
    /// Those that `field('name')` has looked up.
    given: HashMap<Box<str>, Rc<DocField>>,
    program: Option<Arc<Program>>,
    /// The `_source` last read, and the turn it is from.
    source: Option<(u64, Value)>,
}

impl Docs {
    pub fn new(program: Arc<Program>) -> Docs {
        Docs { known: vec![None; program.fields.len()], program: Some(program), ..Docs::default() }
    }

    /// Turns to another segment. Its columns are not those of the last one.
    pub fn bind(&mut self, host: Rc<dyn Host>) {
        self.host = Some(host);
        self.turn += 1;
        self.known.fill(None);
        self.named.clear();
        self.given.clear();
    }

    pub fn turn_to(&mut self, doc: u32) {
        self.doc = doc;
        self.turn += 1;
    }

    pub fn host(&self) -> Option<Rc<dyn Host>> {
        self.host.clone()
    }

    /// The first value of a field: `doc['name'].value`.
    #[inline]
    pub fn value(&mut self, at: u32) -> Result {
        let (field, _) = self.known(at)?;
        match field.get(0) {
            Some(value) if !field.is_vector() => Ok(value),
            None if !field.is_vector() => Err(missing()),
            _ => Err(illegal_argument("Illegal list shortcut value [value].")),
        }
    }

    #[inline]
    pub fn size(&mut self, at: u32) -> Result<usize> {
        Ok(self.known(at)?.0.len())
    }

    pub fn object(&mut self, at: u32) -> Result {
        Ok(self.known(at)?.1.clone())
    }

    /// A number without a detour, if that is what the field holds.
    #[inline]
    pub fn number(&mut self, at: u32) -> Result<Option<f64>> {
        let (field, _) = self.known(at)?;
        let values = field.values.borrow();
        Ok(match field.kind {
            Some(kind) if kind.is_whole() => values.longs.first().map(|v| *v as f64),
            Some(kind) if kind.is_fraction() => values.doubles.first().copied(),
            _ => None,
        })
    }

    #[inline]
    fn known(&mut self, at: u32) -> Result<&(Rc<DocField>, Value)> {
        if self.known[at as usize].is_none() {
            self.open(at)?;
        }
        match &self.known[at as usize] {
            Some(found) => {
                if found.0.loaded.get() != self.turn {
                    load(self.host.as_deref(), &found.0, self.doc, self.turn)?;
                }
                Ok(found)
            }
            None => Err(missing()),
        }
    }

    #[cold]
    fn open(&mut self, at: u32) -> Result<()> {
        let (name, pos) = self.program.as_ref().map(|p| p.fields[at as usize].clone()).unwrap_or_default();
        let field = self.mapped(&name).map_err(|thrown| thrown.at(pos))?;
        let object = Value::obj(DocValues(field.clone()));
        self.known[at as usize] = Some((field, object));
        Ok(())
    }

    /// The same for expressions, which have errors of their own for fields
    /// that are not there.
    #[inline]
    pub fn linked(&mut self, at: u32) -> Result<&Rc<DocField>> {
        if self.known[at as usize].is_none() {
            let (name, _) = self.program.as_ref().map(|p| p.fields[at as usize].clone()).unwrap_or_default();
            let field = self.find(&name)?;
            self.known[at as usize] = Some((field, Value::Null));
        }
        self.known(at).map(|(field, _)| field)
    }

    /// A field by name, or none if the mapping does not have it.
    pub fn find(&mut self, name: &str) -> Result<Rc<DocField>> {
        self.look_up(name, false)
    }

    /// The same for `field('name')`.
    pub fn given(&mut self, name: &str) -> Result<Rc<DocField>> {
        self.look_up(name, true)
    }

    fn look_up(&mut self, name: &str, is_given: bool) -> Result<Rc<DocField>> {
        let fields = if is_given { &mut self.given } else { &mut self.named };
        let field = match fields.get(name) {
            Some(field) => field.clone(),
            None => {
                let host =
                    self.host.as_ref().ok_or_else(|| illegal_state("the script has no documents to read"))?;
                let column = if is_given { host.given(name) } else { host.column(name) };
                let column = column.map_err(illegal_argument)?;
                let field = Rc::new(DocField {
                    name: name.into(),
                    kind: column.map(|c| c.kind),
                    column: column.map_or(0, |c| c.id),
                    loaded: Cell::new(0),
                    values: RefCell::default(),
                });
                fields.insert(name.into(), field.clone());
                field
            }
        };
        if field.loaded.get() != self.turn {
            load(self.host.as_deref(), &field, self.doc, self.turn)?;
        }
        Ok(field)
    }

    /// A field that has to be in the mapping.
    pub fn mapped(&mut self, name: &str) -> Result<Rc<DocField>> {
        let field = self.find(name)?;
        match field.kind {
            Some(_) => Ok(field),
            None => Err(illegal_argument(format!("No field found for [{name}] in mapping"))),
        }
    }

    /// `params._source`, or null if the document has none.
    pub fn source(&mut self) -> Result {
        if let Some((turn, source)) = &self.source
            && *turn == self.turn
        {
            return Ok(source.clone());
        }
        let text = self
            .host
            .as_ref()
            .map(|host| host.source(self.doc))
            .transpose()
            .map_err(illegal_state)?
            .flatten();
        let source = match text {
            Some(text) => crate::json::read(&text, MapKind::Linked).map_err(illegal_argument)?,
            None => Value::Null,
        };
        self.source = Some((self.turn, source.clone()));
        Ok(source)
    }

    pub fn has(&mut self, name: &str) -> bool {
        let Some(host) = &self.host else { return false };
        !matches!(host.column(name), Ok(None))
    }

    pub fn stored(&self, name: &str) -> Vec<serde_json::Value> {
        self.host.as_ref().and_then(|host| host.stored(name, self.doc)).unwrap_or_default()
    }
}

fn load(host: Option<&dyn Host>, field: &DocField, doc: u32, turn: u64) -> Result<()> {
    let mut values = field.values.borrow_mut();
    values.clear();
    if let (Some(host), Some(_)) = (host, field.kind) {
        host.read(field.column, doc, &mut values)?;
    }
    field.loaded.set(turn);
    Ok(())
}

/// `doc.name` and `params._fields.name`, where the object is only known now.
pub(crate) fn field_of(vm: &mut Vm, on: &Value, name: &str) -> Result<Option<Value>> {
    match on.class() {
        Some(class @ (types::DOC_LOOKUP | types::FIELDS_LOOKUP)) if class.is_a(MAP) => {
            crate::api::map::get(vm, on, &Value::str(name)).map(Some)
        }
        _ => Ok(None),
    }
}

/// `doc['name'][at]`, or an element of another list that is not a `List`.
pub(crate) fn element(on: &Value, at: i32) -> Result {
    let Some(DocValues(field)) = on.as_obj() else {
        return Err(illegal_argument(format!(
            "Attempting to address a non-array-like type [{}] as an array.",
            on.class_name()
        )));
    };
    let len = field.len();
    let place = if at < 0 { at as i64 + len as i64 } else { at as i64 };
    value_at(field, place)
}

/// `doc['name'].get(at)`.
pub(crate) fn value_at(field: &DocField, at: i64) -> Result {
    let len = field.len();
    if len == 0 {
        return Err(missing());
    }
    if at >= len as i64 {
        return Err(throw(
            types::INDEX_OUT_OF_BOUNDS,
            format!("A document doesn't have a value for a field at position [{at}]!"),
        ));
    }
    usize::try_from(at)
        .ok()
        .and_then(|at| field.get(at))
        .ok_or_else(|| throw(types::ARRAY_INDEX, format!("Index {at} out of bounds for length {len}")))
}
