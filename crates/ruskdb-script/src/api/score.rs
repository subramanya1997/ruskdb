//! Functions for scoring: decay, comparisons of vectors, random scores.

use std::borrow::Cow;
use std::rc::Rc;

use super::{Bound, Builder, Make};
use crate::docs::{DocField, FieldKind, NewField};
use crate::elastic::GeoPoint;
use crate::error::{Result, class_cast, illegal_argument, null_pointer, throw};
use crate::ops::wrong_class;
use crate::time::Temporal;
use crate::types::{self, ty};
use crate::value::{List, Object, Value};
use crate::vm::Vm;

pub(super) fn install(b: &mut Builder) {
    b.class(types::SCORE_FUNCTIONS)
        .f2("double saturation(double, double)", |value, k| value / (k + value))
        .fixed("double sigmoid(double, double, double)", |_, a| {
            let (value, k, power) = (a[0].to_f64(), a[1].to_f64(), a[2].to_f64());
            Ok(Value::Double(value.powf(power) / (k.powf(power) + value.powf(power))))
        })
        .bound("double cosineSimilarity(Object, String)", 2, |vm, a| compared(vm, a, cosine))
        .bound("double dotProduct(Object, String)", 2, |vm, a| compared(vm, a, dot))
        .bound("double l1norm(Object, String)", 2, |vm, a| compared(vm, a, l1))
        .bound("double l2norm(Object, String)", 2, |vm, a| compared(vm, a, l2))
        .bound("double hamming(Object, String)", 2, |vm, a| compared(vm, a, hamming))
        .bound("double randomScore(int)", 1, random)
        .bound("double randomScore(int, String)", 2, random)
        .bound("double decayNumericLinear(double, double, double, double, double)", 4, DECAY[0])
        .bound("double decayNumericExp(double, double, double, double, double)", 4, DECAY[1])
        .bound("double decayNumericGauss(double, double, double, double, double)", 4, DECAY[2])
        .bound("double decayGeoLinear(String, String, String, double, GeoPoint)", 4, DECAY[3])
        .bound("double decayGeoExp(String, String, String, double, GeoPoint)", 4, DECAY[4])
        .bound("double decayGeoGauss(String, String, String, double, GeoPoint)", 4, DECAY[5])
        .bound("double decayDateLinear(String, String, String, double, ZonedDateTime)", 4, DECAY[6])
        .bound("double decayDateExp(String, String, String, double, ZonedDateTime)", 4, DECAY[7])
        .bound("double decayDateGauss(String, String, String, double, ZonedDateTime)", 4, DECAY[8]);
}

// Vectors.

/// The vector of a script and that of a document, equally long.
pub(crate) struct Vectors<'a> {
    pub query: &'a [f32],
    /// The magnitude of the query.
    pub length: f32,
    pub own: &'a [f32],
    /// Bytes are added up exactly, not in single precision.
    pub bytes: bool,
}

type Compare = fn(Vectors) -> Result<f64>;

/// The sum over both vectors, in lanes that the compiler can do at once.
#[inline(always)]
fn sum(a: &[f32], b: &[f32], add: impl Fn(f32, f32) -> f32) -> f32 {
    const LANES: usize = 16;
    let mut lanes = [0f32; LANES];
    let (a, b) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let rest: f32 = a.remainder().iter().zip(b.remainder()).map(|(x, y)| add(*x, *y)).sum();
    for (a, b) in a.zip(b) {
        for lane in 0..LANES {
            lanes[lane] += add(a[lane], b[lane]);
        }
    }
    lanes.iter().sum::<f32>() + rest
}

/// The same in double precision, so that sums of bytes stay exact.
#[inline(always)]
fn exact(a: &[f32], b: &[f32], add: impl Fn(f64, f64) -> f64) -> f64 {
    const LANES: usize = 8;
    let mut lanes = [0f64; LANES];
    let (a, b) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let rest: f64 = a.remainder().iter().zip(b.remainder()).map(|(x, y)| add(*x as f64, *y as f64)).sum();
    for (a, b) in a.zip(b) {
        for lane in 0..LANES {
            lanes[lane] += add(a[lane] as f64, b[lane] as f64);
        }
    }
    lanes.iter().sum::<f64>() + rest
}

pub(crate) fn magnitude(vector: &[f32]) -> f64 {
    exact(vector, vector, |x, y| x * y).sqrt() as f32 as f64
}

pub(crate) fn dot(v: Vectors) -> Result<f64> {
    Ok(if v.bytes { exact(v.query, v.own, |x, y| x * y) } else { sum(v.query, v.own, |x, y| x * y) as f64 })
}

pub(crate) fn cosine(v: Vectors) -> Result<f64> {
    let (query, own) = (v.length, magnitude(v.own) as f32);
    if v.bytes && v.query.iter().all(|x| *x as i8 as f32 == *x) {
        return Ok(dot(v)? / (query * own) as f64);
    }
    Ok(sum(v.query, v.own, |x, y| x / query * y) as f64 / own as f64)
}

pub(crate) fn l1(v: Vectors) -> Result<f64> {
    Ok(if v.bytes {
        exact(v.query, v.own, |x, y| (x - y).abs())
    } else {
        sum(v.query, v.own, |x, y| (x - y).abs()) as f64
    })
}

pub(crate) fn l2(v: Vectors) -> Result<f64> {
    let square = if v.bytes {
        exact(v.query, v.own, |x, y| (x - y) * (x - y))
    } else {
        sum(v.query, v.own, |x, y| (x - y) * (x - y)) as f64
    };
    Ok(square.sqrt())
}

pub(crate) fn hamming(v: Vectors) -> Result<f64> {
    if !v.bytes {
        return Err(illegal_argument("hamming distance is only supported for byte or bit vectors"));
    }
    Ok(exact(v.query, v.own, |x, y| ((x as i8 ^ y as i8) as u8).count_ones() as f64))
}

/// The vector a script gives, as a list of numbers or, for bytes, in hex.
/// Without `dims` any length will do.
pub(crate) fn query(value: &Value, dims: Option<usize>, bytes: bool) -> Result<Vec<f32>> {
    let numbers = match value {
        Value::List(list) if !list.is_array() => List::with(list, |items| {
            let number = |item: &Value| {
                if item.is_number() {
                    Ok(item.to_f64() as f32)
                } else {
                    Err(wrong_class(item, ty::class(types::NUMBER)))
                }
            };
            items.iter().map(number).collect::<Result<Vec<_>>>()
        })?,
        Value::Null => {
            return Err(null_pointer("Cannot invoke \"Object.getClass()\" because \"queryVector\" is null"));
        }
        Value::Str(text) if bytes => {
            let numbers = from_hex(text.as_str())?;
            return match dims {
                Some(dims) if dims != numbers.len() => Err(illegal_argument(format!(
                    "vector dimensions incompatible: {}!= {dims}",
                    numbers.len()
                ))),
                _ => Ok(numbers),
            };
        }
        other => {
            let kind = if bytes { "byte" } else { "float" };
            return Err(illegal_argument(format!(
                "Unsupported input object for {kind} vectors: {}",
                other.java_class()
            )));
        }
    };
    match dims {
        Some(dims) if dims != numbers.len() => Err(wrong_length(numbers.len(), dims)),
        _ => Ok(numbers),
    }
}

fn wrong_length(own: usize, dims: usize) -> crate::error::Thrown {
    illegal_argument(format!(
        "The query vector has a different number of dimensions [{own}] than the document vectors [{dims}]."
    ))
}

fn from_hex(text: &str) -> Result<Vec<f32>> {
    let digit = |c: char| {
        let not_one = || format!("not a hexadecimal digit: \"{c}\" = {}", c as u32);
        c.to_digit(16).ok_or_else(|| crate::error::number_format(not_one()))
    };
    let digits = text.chars().map(digit).collect::<Result<Vec<u32>>>()?;
    if digits.len() % 2 != 0 {
        return Err(illegal_argument(format!("string is not an even number of hex digits: {text}")));
    }
    Ok(digits.chunks(2).map(|pair| ((pair[0] * 16 + pair[1]) as u8 as i8) as f32).collect())
}

struct Compared {
    query: Vec<f32>,
    /// The length of the query, by which cosines are divided.
    length: f32,
    name: Box<str>,
    compare: Compare,
}

fn vector_field(vm: &mut Vm, name: &str) -> Result<Rc<DocField>> {
    let field = vm.docs.find(name)?;
    if field.is_vector() {
        return Ok(field);
    }
    let class = NewField(field).class();
    let (own, wanted) = (class.name(), types::DENSE_VECTOR_FIELD.name());
    Err(class_cast(format!(
        "class {own} cannot be cast to class {wanted} \
         ({own} and {wanted} are in module org.elasticsearch.server@9.6.0 of loader 'app')"
    )))
}

fn compared(vm: &mut Vm, a: &[Value], compare: Compare) -> Result<Rc<dyn Bound>> {
    if a[0].is_null() {
        return Err(null_pointer("Cannot invoke \"Object.getClass()\" because \"queryVector\" is null"));
    }
    let Ok(name) = a[1].as_str() else { return Err(no_name()) };
    let field = vector_field(vm, name)?;
    // How long the vectors are is known from the first document with one.
    let dims = field.with_vector(<[f32]>::len).ok();
    let query = query(&a[0], dims, field.kind == Some(FieldKind::ByteVector))?;
    Ok(Rc::new(Compared { length: magnitude(&query) as f32, query, name: name.into(), compare }))
}

pub(super) fn no_name() -> crate::error::Thrown {
    null_pointer("Cannot invoke \"Object.toString()\" because \"key\" is null")
}

impl Bound for Compared {
    fn call(&self, vm: &mut Vm, _: &[Value]) -> Result<f64> {
        let field = vector_field(vm, &self.name)?;
        crate::meter::work(self.query.len() / 16);
        let bytes = field.kind == Some(FieldKind::ByteVector);
        field.with_vector(|own| {
            if own.len() != self.query.len() {
                return Err(wrong_length(self.query.len(), own.len()));
            }
            (self.compare)(Vectors { query: &self.query, length: self.length, own, bytes })
        })?
    }
}

// Decay.

#[derive(Clone, Copy)]
enum Curve {
    Linear,
    Exp,
    Gauss,
}

/// Falls from one at `offset` to `decay` at `offset + scale`.
#[derive(Clone, Copy)]
struct Decay {
    curve: Curve,
    offset: f64,
    /// The scale, prepared for the curve.
    factor: f64,
}

impl Decay {
    fn new(curve: Curve, scale: f64, offset: f64, decay: f64) -> Decay {
        let factor = match curve {
            Curve::Linear => scale / (1.0 - decay),
            Curve::Exp => decay.ln() / scale,
            Curve::Gauss => 0.5 * scale.powi(2) / decay.ln(),
        };
        Decay { curve, offset, factor }
    }

    fn at(&self, distance: f64) -> f64 {
        let distance = (distance - self.offset).max(0.0);
        match self.curve {
            Curve::Linear => ((self.factor - distance) / self.factor).max(0.0),
            Curve::Exp => (self.factor * distance).exp(),
            Curve::Gauss => (0.5 * distance.powi(2) / self.factor).exp(),
        }
    }
}

/// For numbers, points and dates, by the curves in turn.
const DECAY: [Make; 9] = [
    |_, a| numeric(a, Curve::Linear),
    |_, a| numeric(a, Curve::Exp),
    |_, a| numeric(a, Curve::Gauss),
    |_, a| geo(a, Curve::Linear),
    |_, a| geo(a, Curve::Exp),
    |_, a| geo(a, Curve::Gauss),
    |_, a| date(a, Curve::Linear),
    |_, a| date(a, Curve::Exp),
    |_, a| date(a, Curve::Gauss),
];

struct FromNumber(f64, Decay);

impl Bound for FromNumber {
    fn call(&self, _: &mut Vm, a: &[Value]) -> Result<f64> {
        Ok(self.1.at((a[0].to_f64() - self.0).abs()))
    }
}

fn numeric(a: &[Value], curve: Curve) -> Result<Rc<dyn Bound>> {
    let decay = Decay::new(curve, a[1].to_f64(), a[2].to_f64(), a[3].to_f64());
    Ok(Rc::new(FromNumber(a[0].to_f64(), decay)))
}

struct FromPoint(GeoPoint, Decay);

impl Bound for FromPoint {
    fn call(&self, _: &mut Vm, a: &[Value]) -> Result<f64> {
        let Some(point) = a[0].as_obj::<GeoPoint>() else {
            return Err(null_pointer(
                "Cannot invoke \"org.elasticsearch.common.geo.GeoPoint.lat()\" because \"docValue\" is null",
            ));
        };
        Ok(self.1.at(self.0.arc_distance(*point)))
    }
}

fn geo(a: &[Value], curve: Curve) -> Result<Rc<dyn Bound>> {
    let text = a[0].as_str()?;
    let origin =
        match text.strip_prefix("POINT").and_then(|rest| rest.trim().strip_prefix('(')?.strip_suffix(')')) {
            Some(inner) => {
                let (lon, lat) = inner.trim().split_once(' ').unwrap_or((inner, ""));
                GeoPoint::read(&format!("{lat},{lon}"))?
            }
            None => GeoPoint::read(text)?,
        };
    let decay = Decay::new(curve, metres(a[1].as_str()?)?, metres(a[2].as_str()?)?, a[3].to_f64());
    Ok(Rc::new(FromPoint(origin, decay)))
}

/// `200km`: a length in metres.
fn metres(text: &str) -> Result<f64> {
    const UNITS: [(&str, f64); 20] = [
        ("nauticalmiles", 1852.0),
        ("millimeters", 0.001),
        ("centimeters", 0.01),
        ("kilometers", 1000.0),
        ("meters", 1.0),
        ("inches", 0.0254),
        ("miles", 1609.344),
        ("yards", 0.9144),
        ("inch", 0.0254),
        ("feet", 0.3048),
        ("nmi", 1852.0),
        ("mm", 0.001),
        ("cm", 0.01),
        ("km", 1000.0),
        ("NM", 1852.0),
        ("in", 0.0254),
        ("yd", 0.9144),
        ("ft", 0.3048),
        ("mi", 1609.344),
        ("m", 1.0),
    ];
    let (number, factor) = UNITS
        .iter()
        .find_map(|(unit, factor)| Some((text.strip_suffix(unit)?, *factor)))
        .unwrap_or((text, 1.0));
    let number: f64 = number.trim().parse().map_err(|_| {
        let number = number.trim();
        let message = if number.is_empty() {
            "empty String".to_string()
        } else {
            format!("For input string: \"{number}\"")
        };
        crate::error::number_format(message)
    })?;
    Ok(number * factor)
}

struct FromDate(i64, Decay);

impl Bound for FromDate {
    fn call(&self, _: &mut Vm, a: &[Value]) -> Result<f64> {
        let at = match a[0].as_obj::<Temporal>() {
            Some(at) => {
                at.instant()?.ok_or_else(|| crate::time::Field::InstantSeconds.unsupported())?.millis()?
            }
            None => {
                return Err(null_pointer(
                    "Cannot invoke \"java.time.ZonedDateTime.toInstant()\" because \"docValueDate\" is null",
                ));
            }
        };
        Ok(self.1.at((at as f64 - self.0 as f64).abs()))
    }
}

fn date(a: &[Value], curve: Curve) -> Result<Rc<dyn Bound>> {
    let Ok(text) = a[0].as_str() else {
        return Err(null_pointer("Cannot invoke \"String.startsWith(String)\" because \"text\" is null"));
    };
    if text.starts_with("now") {
        let cause = null_pointer(
            "Cannot invoke \"java.util.function.LongSupplier.getAsLong()\" because \"now\" is null",
        );
        return Err(throw(types::ES_PARSE, "could not read the current timestamp").because(&cause));
    }
    let origin = crate::docs::default_date(text).map_err(|why| {
        let cause = illegal_argument(why.clone())
            .because(&throw(types::DATE_TIME_PARSE, "Failed to parse with all enclosed parsers"));
        throw(types::ES_PARSE, format!("{why}: [{why}]")).because(&cause)
    })?;
    let class = match curve {
        Curve::Linear => "DecayDateLinear",
        Curve::Exp => "DecayDateExp",
        Curve::Gauss => "DecayDateGauss",
    };
    let time = |text: &Value, part: &str| millis(text.as_str()?, class, part);
    let (scale, offset) = (time(&a[1], "scale")?, time(&a[2], "offset")?);
    Ok(Rc::new(FromDate(origin, Decay::new(curve, scale, offset, a[3].to_f64()))))
}

/// `10d`: a time in milliseconds.
fn millis(text: &str, class: &str, part: &str) -> Result<f64> {
    const UNITS: [(&str, f64); 7] =
        [("nanos", 1e-6), ("micros", 1e-3), ("ms", 1.0), ("s", 1e3), ("m", 6e4), ("h", 3.6e6), ("d", 8.64e7)];
    let trimmed: Cow<str> = text.trim().to_lowercase().into();
    if let "0" | "-1" = &*trimmed {
        return Ok(if trimmed.len() == 1 { 0.0 } else { -1.0 });
    }
    let read = UNITS.iter().find_map(|(unit, factor)| Some((trimmed.strip_suffix(unit)?, *factor)));
    let Some((number, factor)) = read else {
        return Err(illegal_argument(format!(
            "failed to parse setting [{class}.{part}] with value [{text}] as a time value: unit is missing or unrecognized"
        )));
    };
    match number.trim().parse::<i64>() {
        Ok(number) => Ok((number as f64 * factor).trunc()),
        Err(_) => {
            let number = number.trim();
            let why =
                if number.parse::<f64>().is_ok() { ", fractional time values are not supported" } else { "" };
            let cause = crate::error::number_format(format!("For input string: \"{number}\""));
            Err(illegal_argument(format!("failed to parse [{text}]{why}")).because(&cause))
        }
    }
}

// Random scores.

/// Murmur3's last step, which spreads every bit over all others.
fn mix(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^ (h >> 16)
}

/// Murmur3 over bytes, as published by its author.
fn murmur(bytes: &[u8], seed: u32) -> u32 {
    let scramble = |k: u32| k.wrapping_mul(0xcc9e_2d51).rotate_left(15).wrapping_mul(0x1b87_3593);
    let mut h = seed;
    let chunks = bytes.chunks_exact(4);
    let mut last = 0;
    for (at, byte) in chunks.remainder().iter().enumerate() {
        last |= (*byte as u32) << (8 * at);
    }
    for chunk in chunks {
        let k = chunk.iter().rev().fold(0, |k, byte| k << 8 | *byte as u32);
        h = (h ^ scramble(k)).rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    mix(h ^ scramble(last) ^ bytes.len() as u32)
}

struct Random {
    seed: u32,
    /// Documents with the same value here get the same score.
    field: Option<Box<str>>,
}

fn random(vm: &mut Vm, a: &[Value]) -> Result<Rc<dyn Bound>> {
    let salt = match vm.docs.host() {
        Some(host) => host.salt(),
        None => return Err(illegal_argument("index name can not be looked up!")),
    };
    let seed = mix(a[0].to_i32() as u32 ^ mix(salt as u32));
    let field = a.get(1).map(|name| name.as_str().map(Box::from)).transpose()?;
    Ok(Rc::new(Random { seed, field }))
}

impl Bound for Random {
    fn call(&self, vm: &mut Vm, _: &[Value]) -> Result<f64> {
        let hash = match &self.field {
            None => {
                let doc = vm.docs.doc + vm.docs.host().map_or(0, |host| host.first_doc());
                mix(doc ^ self.seed)
            }
            Some(name) => {
                let field = vm.docs.mapped(name)?;
                let value = field.get(0).ok_or_else(crate::docs::missing)?;
                murmur(value.to_text()?.as_bytes(), self.seed)
            }
        };
        // What a float can hold, below one.
        Ok((hash >> 8) as f64 / (1 << 24) as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors() {
        let length = 14f32.sqrt();
        let v = |bytes| Vectors { query: &[1.0, 2.0, 3.0], length, own: &[1.0, -2.0, 3.0], bytes };
        assert_eq!(dot(v(false)).unwrap(), 6.0);
        assert_eq!(l1(v(true)).unwrap(), 4.0);
        assert_eq!(l2(v(false)).unwrap(), 4.0);
        assert_eq!(hamming(v(true)).unwrap(), 6.0);
        assert!((cosine(v(true)).unwrap() - 0.428_571).abs() < 1e-5);
    }

    #[test]
    fn known_hashes() {
        assert_eq!(murmur(b"", 0), 0);
        assert_eq!(murmur(b"", 1), 0x514e_28b7);
        assert_eq!(murmur(b"test", 0), 0xba6b_d213);
        assert_eq!(murmur(b"Hello, world!", 0), 0xc036_3e43);
    }
}
