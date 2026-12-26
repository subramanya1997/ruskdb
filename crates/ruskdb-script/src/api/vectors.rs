//! Comparing the vector of a script with that of a document.

use std::rc::Rc;

use super::Bound;
use crate::docs::{DocField, DocValues, FieldKind, NewField};
use crate::error::{Result, Thrown, class_cast, illegal_argument, null_pointer, throw};
use crate::ops::wrong_class;
use crate::text::java_float;
use crate::types::{self, ty};
use crate::value::{List, Object, Value};
use crate::vm::Vm;

/// What the numbers of a vector are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Elements {
    Floats,
    Bytes,
    /// Eight in each number.
    Bits,
}

impl Elements {
    pub fn of(kind: Option<FieldKind>) -> Self {
        match kind {
            Some(FieldKind::ByteVector) => Self::Bytes,
            Some(FieldKind::BitVector) => Self::Bits,
            _ => Self::Floats,
        }
    }

    /// The dimensions that so many numbers stand for.
    pub fn dims(self, numbers: usize) -> usize {
        if self == Self::Bits { numbers * 8 } else { numbers }
    }

    fn name(self) -> &'static str {
        if self == Self::Floats { "float" } else { "byte" }
    }

    pub fn magnitude(self, vector: &[f32]) -> f32 {
        match self {
            Self::Bits => ones(vector.iter().map(|n| byte(*n))).sqrt() as f32,
            _ => exact(vector, vector, |x, y| x * y).sqrt() as f32,
        }
    }
}

/// The vector of a document.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Own<'a> {
    pub numbers: &'a [f32],
    pub elements: Elements,
    /// How long it is, if its numbers are rounded and do not say it exactly.
    pub length: Option<f32>,
}

impl Own<'_> {
    pub fn magnitude(&self) -> f32 {
        self.length.unwrap_or_else(|| self.elements.magnitude(self.numbers))
    }
}

/// What is asked about two vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Measure {
    Cosine,
    Dot,
    L1,
    L2,
    Hamming,
}

/// The sum over both vectors, in lanes that the compiler can do at once.
#[inline(always)]
fn sum(a: &[f32], b: &[f32], add: impl Fn(f32, f32) -> f32) -> f32 {
    const LANES: usize = 16;
    let mut lanes = [0f32; LANES];
    let ((a, left), (b, right)) = (a.as_chunks::<LANES>(), b.as_chunks::<LANES>());
    let rest: f32 = left.iter().zip(right).map(|(x, y)| add(*x, *y)).sum();
    for (a, b) in a.iter().zip(b) {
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
    let ((a, left), (b, right)) = (a.as_chunks::<LANES>(), b.as_chunks::<LANES>());
    let rest: f64 = left.iter().zip(right).map(|(x, y)| add(*x as f64, *y as f64)).sum();
    for (a, b) in a.iter().zip(b) {
        for lane in 0..LANES {
            lanes[lane] += add(a[lane] as f64, b[lane] as f64);
        }
    }
    lanes.iter().sum::<f64>() + rest
}

/// A number as Java makes a byte of it, dropping what does not fit.
fn byte(number: f32) -> u8 {
    number as i32 as u8
}

fn is_byte(number: f32) -> bool {
    number as i8 as f32 == number
}

fn ones(bytes: impl Iterator<Item = u8>) -> f64 {
    bytes.map(|byte| byte.count_ones()).sum::<u32>() as f64
}

/// The sum of the numbers whose bit is set, the highest bit of a byte first.
fn where_set(numbers: &[f32], bits: &[f32]) -> f64 {
    let of_byte = |(numbers, bits): (&[f32; 8], &f32)| -> f64 {
        let bits = byte(*bits);
        let set = numbers.iter().enumerate().filter(|(at, _)| bits & (0x80 >> at) != 0);
        set.map(|(_, number)| *number as f64).sum()
    };
    numbers.as_chunks::<8>().0.iter().zip(bits).map(of_byte).sum()
}

/// The vector of a script, ready to be compared with others.
#[derive(Debug)]
pub(crate) struct Query {
    numbers: Vec<f32>,
    /// Its length, by which cosines are divided.
    magnitude: f32,
}

impl From<Vec<f32>> for Query {
    fn from(numbers: Vec<f32>) -> Self {
        Self { magnitude: Elements::Floats.magnitude(&numbers), numbers }
    }
}

impl Measure {
    fn name(self) -> &'static str {
        match self {
            Self::Cosine => "cosineSimilarity",
            Self::Dot => "dotProduct",
            Self::L1 => "l1Norm",
            Self::L2 => "l2Norm",
            Self::Hamming => "hamming",
        }
    }

    /// Whether so many numbers can be compared with so many. One that is
    /// not a whole vector of bits may have a number for each.
    fn fits(self, query: usize, own: usize, elements: Elements) -> bool {
        query == own || (self == Self::Dot && elements == Elements::Bits && query == own * 8)
    }

    fn not_for_bits(self) -> Thrown {
        unsupported(format!("{} is not supported for bit vectors.", self.name()))
    }

    pub fn of(self, query: &Query, own: Own<'_>) -> Result<f64> {
        let magnitude = || own.magnitude();
        let (given, Own { numbers: own, elements, .. }) = (query.numbers.as_slice(), own);
        if !self.fits(given.len(), own.len(), elements) {
            return Err(wrong_length(elements.dims(given.len()), elements.dims(own.len())));
        }
        let pairs = || given.iter().zip(own).map(|(x, y)| (byte(*x), byte(*y)));
        Ok(match (self, elements) {
            (Self::Hamming, Elements::Floats) => return Err(only_bytes()),
            (Self::Cosine, Elements::Bits) => return Err(self.not_for_bits()),
            (Self::Hamming, _) | (Self::L1, Elements::Bits) => ones(pairs().map(|(x, y)| x ^ y)),
            (Self::L2, Elements::Bits) => ones(pairs().map(|(x, y)| x ^ y)).sqrt(),
            (Self::Dot, Elements::Bits) if given.len() == own.len() => ones(pairs().map(|(x, y)| x & y)),
            (Self::Dot, Elements::Bits) => where_set(given, own),
            (Self::Dot, Elements::Bytes) => exact(given, own, |x, y| x * y),
            (Self::Dot, Elements::Floats) => sum(given, own, |x, y| x * y) as f64,
            (Self::L1, Elements::Bytes) => exact(given, own, |x, y| (x - y).abs()),
            (Self::L1, Elements::Floats) => sum(given, own, |x, y| (x - y).abs()) as f64,
            (Self::L2, Elements::Bytes) => exact(given, own, |x, y| (x - y) * (x - y)).sqrt(),
            (Self::L2, Elements::Floats) => (sum(given, own, |x, y| (x - y) * (x - y)) as f64).sqrt(),
            (Self::Cosine, _) => {
                let (length, other) = (query.magnitude, magnitude());
                if elements == Elements::Bytes && given.iter().all(|x| is_byte(*x)) {
                    exact(given, own, |x, y| x * y) / (length * other) as f64
                } else {
                    sum(given, own, |x, y| x / length * y) as f64 / other as f64
                }
            }
        })
    }
}

fn unsupported(why: String) -> Thrown {
    throw(types::UNSUPPORTED, why)
}

fn only_bytes() -> Thrown {
    illegal_argument("hamming distance is only supported for byte or bit vectors")
}

fn no_query() -> Thrown {
    null_pointer("Cannot invoke \"Object.getClass()\" because \"queryVector\" is null")
}

fn wrong_length(query: usize, own: usize) -> Thrown {
    illegal_argument(format!(
        "The query vector has a different number of dimensions [{query}] than the document vectors [{own}]."
    ))
}

fn numbers(list: &List) -> Result<Vec<f32>> {
    let number = |item: &Value| match item.is_number() {
        true => Ok(item.to_f64() as f32),
        false => Err(wrong_class(item, ty::class(types::NUMBER))),
    };
    List::with(list, |items| items.iter().map(number).collect())
}

/// Refuses numbers that are not bytes.
fn check_bytes(numbers: &[f32]) -> Result<()> {
    let Some((at, number)) = numbers.iter().enumerate().find(|(_, number)| !is_byte(**number)) else {
        return Ok(());
    };
    let number_text = java_float(*number);
    let why = match number.fract() == 0.0 {
        true => format!("integers between [-128, 127] but found [{number_text}]"),
        false => format!("non-decimal values but found decimal value [{number_text}]"),
    };
    const SHOWN: usize = 5;
    let mut shown: Vec<String> = numbers.iter().take(SHOWN).map(|number| java_float(*number)).collect();
    if numbers.len() > SHOWN {
        shown.push("...".into());
    }
    Err(illegal_argument(format!(
        "Vector is not a byte vector: element_type [byte] vectors only support {why} at dim [{at}]; Preview of \
         invalid vector: [{}]",
        shown.join(", ")
    )))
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

/// What a function takes for its vector: a list of numbers or, for bytes,
/// hex. `own` is how many numbers the vectors of the field have, if known.
fn of_function(measure: Measure, value: &Value, own: Option<usize>, elements: Elements) -> Result<Query> {
    use {Elements::*, Measure::*};
    let (numbers, is_hex) = match value {
        Value::Null => return Err(no_query()),
        Value::List(list) if !list.is_array() => (numbers(list)?, false),
        Value::Str(_) if (measure, elements) == (Hamming, Floats) => return Err(only_bytes()),
        Value::Str(text) if elements != Floats => (from_hex(text.as_str())?, true),
        other => {
            let class = other.java_class();
            return Err(illegal_argument(format!(
                "Unsupported input object for {} vectors: {class}",
                elements.name()
            )));
        }
    };
    let (len, are_bytes) = (numbers.len(), numbers.iter().all(|number| is_byte(*number)));
    if let Some(own) = own {
        let bits = own * 8;
        match (measure, elements) {
            (Dot, Bits) if len == bits || (len == own && are_bytes) => {}
            (Dot, Bits) if are_bytes => {
                return Err(illegal_argument(format!(
                    "The query vector has an incorrect number of dimensions. Must be [{own}] for bitwise \
                     operations, or [{bits}] for byte wise operations: provided [{len}]."
                )));
            }
            (Dot, Bits) => {
                return Err(illegal_argument(format!(
                    "The query vector has an incorrect number of dimensions. Must be [{bits}] for float wise \
                     operations: provided [{len}]."
                )));
            }
            _ if len == own => {}
            (Cosine, Bits) if is_hex => {}
            (Cosine | Dot, _) if is_hex => {
                return Err(illegal_argument(format!("vector dimensions incompatible: {len}!= {own}")));
            }
            _ if is_hex => return Err(illegal_argument(format!("vector dimensions differ: {len}!={own}"))),
            _ => return Err(wrong_length(elements.dims(len), elements.dims(own))),
        }
    }
    match (measure, elements) {
        (Cosine, Bits) => return Err(measure.not_for_bits()),
        (L1 | L2 | Hamming, Bytes | Bits) => check_bytes(&numbers)?,
        _ => {}
    }
    Ok(numbers.into())
}

/// What a method of a vector takes: a list or an array of numbers.
pub(super) fn of_method(measure: Measure, value: &Value, own: usize, elements: Elements) -> Result<Query> {
    use {Elements::*, Measure::*};
    enum Given {
        Floats,
        Bytes,
        List,
    }
    let list = match value {
        Value::Null => return Err(no_query()),
        Value::List(list) => Some(list),
        _ => None,
    };
    let given = list.and_then(|list| match list.element() {
        None => Some((list, Given::List)),
        Some(ty::FLOAT) => Some((list, Given::Floats)),
        Some(ty::BYTE) => Some((list, Given::Bytes)),
        Some(_) => None,
    });
    let Some((list, given)) = given else {
        return Err(illegal_argument(format!(
            "Cannot use vector [{}] with class [{}] as query vector",
            value.to_text()?,
            value.java_class()
        )));
    };
    let numbers = numbers(list)?;
    if numbers.len() != own {
        return Err(wrong_length(elements.dims(numbers.len()), elements.dims(own)));
    }
    let name = measure.name();
    match (given, elements, measure) {
        (Given::Bytes, Floats, Cosine) => {
            let instead = "cosineSimilarity(float[] queryVector, boolean normalizeQueryVector)";
            return Err(unsupported(format!("use [double {instead}] instead")));
        }
        (Given::Bytes, Floats, _) => {
            return Err(unsupported(format!("use [double {name}(float[] queryVector)] instead")));
        }
        (Given::List, Bits, Dot) | (_, Bits, Cosine) => return Err(measure.not_for_bits()),
        (Given::Floats, Bits, Dot) => {
            return Err(illegal_argument(format!("vector dimensions incompatible: {own}!= 8 x {own}")));
        }
        (Given::Floats, Bytes | Bits, L1 | L2) => {
            let kind = if measure == L1 { "int" } else { "double" };
            return Err(unsupported(format!("use [{kind} {name}(byte[] queryVector)] instead")));
        }
        (Given::List, Bytes | Bits, _) => {
            // Without their decimals, though its length is that of all it was.
            let mut query = Query::from(numbers);
            query.numbers.iter_mut().for_each(|number| *number = number.trunc());
            return Ok(query);
        }
        _ => {}
    }
    Ok(numbers.into())
}

/// A function that compares the vectors of a field with one that stays the
/// same.
struct Compared {
    query: Query,
    name: Box<str>,
    measure: Measure,
}

/// Refuses to go through a field of vectors: the one vector there is has to
/// be asked for.
pub(super) fn may_walk(of: &Value) -> Result<()> {
    let refused = match (of.as_obj::<NewField>(), of.as_obj::<DocValues>()) {
        (Some(NewField(field)), _) if field.is_vector() => {
            "Cannot iterate over single valued dense_vector field, use get() instead"
        }
        (_, Some(DocValues(field))) if field.is_vector() && field.len() > 0 => {
            "accessing a vector field's value through 'get' or 'value' is not supported, use 'vectorValue' or \
             'magnitude' instead."
        }
        _ => return Ok(()),
    };
    Err(throw(types::UNSUPPORTED, refused))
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

pub(super) fn compared(vm: &mut Vm, a: &[Value], measure: Measure) -> Result<Rc<dyn Bound>> {
    if a[0].is_null() {
        return Err(no_query());
    }
    let Ok(name) = a[1].as_str() else { return Err(super::score::no_name()) };
    let field = vector_field(vm, name)?;
    // How long the vectors are is known from the first document with one.
    let own = field.with_vector(|own| own.numbers.len()).ok();
    let query = of_function(measure, &a[0], own, Elements::of(field.kind))?;
    Ok(Rc::new(Compared { query, name: name.into(), measure }))
}

impl Bound for Compared {
    fn call(&self, vm: &mut Vm, _: &[Value]) -> Result<f64> {
        let field = vector_field(vm, &self.name)?;
        crate::meter::work(self.query.numbers.len() / 16);
        field.with_vector(|own| self.measure.of(&self.query, own))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(numbers: &[f32], elements: Elements) -> Own<'_> {
        Own { numbers, elements, length: None }
    }

    #[test]
    fn vectors_are_compared_by_what_they_are_made_of() {
        use {Elements::*, Measure::*};
        let query = || Query::from(vec![1.0, 2.0, 3.0]);
        let numbers = [1.0, -2.0, 3.0];
        let of = |elements| own(&numbers, elements);
        for (measure, elements, wanted) in [
            (Dot, Floats, 6.0),
            (Dot, Bytes, 6.0),
            // 01, 02 and 03 with 01, fe and 03.
            (Dot, Bits, 4.0),
            (L1, Bytes, 4.0),
            (L1, Bits, 6.0),
            (L2, Floats, 4.0),
            (L2, Bits, 6f64.sqrt()),
            (Hamming, Bytes, 6.0),
            (Hamming, Bits, 6.0),
        ] {
            assert_eq!(measure.of(&query(), of(elements)).unwrap(), wanted, "{measure:?} {elements:?}");
        }
        assert!((Cosine.of(&query(), of(Bytes)).unwrap() - 0.428_571).abs() < 1e-5);
        assert!(Cosine.of(&query(), of(Bits)).is_err() && Hamming.of(&query(), of(Floats)).is_err());
        assert!(Dot.of(&query(), own(&numbers[1..], Floats)).is_err());
        assert_eq!(of(Bits).magnitude(), 10f32.sqrt());

        // One that is known to be twice as long as its numbers say.
        let longer = Own { length: Some(56f32.sqrt()), ..of(Floats) };
        assert_eq!(longer.magnitude(), 2.0 * of(Floats).magnitude());
        let (cosine, half) = (Cosine.of(&query(), of(Floats)), Cosine.of(&query(), longer));
        assert!((cosine.unwrap() - 2.0 * half.unwrap()).abs() < 1e-6);
    }

    #[test]
    fn lists_for_bytes_lose_their_decimals() {
        let list = Value::list([1.5, 2.5, 200.0].map(Value::Double).into());
        let query = of_method(Measure::Dot, &list, 3, Elements::Bytes).unwrap();
        assert_eq!(Measure::Dot.of(&query, own(&[1.0, 1.0, 1.0], Elements::Bytes)).unwrap(), 203.0);
        let refused = of_method(Measure::Dot, &list, 3, Elements::Bits).unwrap_err();
        assert!(format!("{refused:?}").contains("not supported for bit vectors"));
    }

    #[test]
    fn numbers_count_where_a_bit_is_set() {
        let query = Query::from((1..=16).map(|n| n as f32 + 0.5).collect::<Vec<_>>());
        // The first two bits, and the last.
        let two = [0xc0u8 as i8 as f32, 1.0];
        assert_eq!(Measure::Dot.of(&query, own(&two, Elements::Bits)).unwrap(), 1.5 + 2.5 + 16.5);
        assert!(Measure::Dot.of(&query, own(&two, Elements::Bytes)).is_err());
    }
}
