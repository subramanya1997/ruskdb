//! What every object can do, exceptions, and small helpers of the Java
//! library and of Painless itself.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::net::IpAddr;
use std::time::{Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use md5::Digest;

use super::collections::elements;
use super::string::{array, chars};
use super::{Builder, big, list};
use crate::elastic::Bytes;
use crate::error::{
    Explained, Result, array_index, illegal_argument, null_pointer, throw, throw_bare, unsupported,
};
use crate::json;
use crate::meter;
use crate::ops::wrong_class;
use crate::text::Out;
use crate::time::{Field, Temporal, Unit};
use crate::types::{self, ClassId, Ty, ty};
use crate::value::{ListKind, Object, Value, hash_long};
use crate::vm::{Caught, Vm, order};

pub(super) fn install(b: &mut Builder) {
    b.class(types::OBJECT)
        .method("boolean equals(Object)", |_, a| Ok(Value::Bool(a[0].equals(&a[1]))))
        .method("int hashCode()", |_, a| Ok(Value::Int(a[0].hash_code())))
        .method("String toString()", |_, a| a[0].to_text().map(Value::str));
    b.class(types::COMPARABLE).method("int compareTo(def)", compare_to);
    b.class(types::ENUM)
        .method("int compareTo(Enum)", |_, a| match (enum_parts(&a[0]), enum_parts(&a[1])) {
            (Some((_, own)), Some((_, other))) => Ok(Value::Int(own - other)),
            _ => Err(wrong_class(&a[1], ty::class(types::ENUM))),
        })
        .method("String name()", |_, a| {
            Ok(enum_parts(&a[0]).map_or(Value::Null, |(name, _)| Value::str(name)))
        })
        .method("int ordinal()", |_, a| Ok(Value::Int(enum_parts(&a[0]).map_or(0, |(_, at)| at))));
    install_exceptions(b);
    install_objects(b);
    install_system(b);
    install_text_helpers(b);
    install_uuid(b);
    install_base64(b);
    install_locale(b);
    install_bytes(b);
    install_painless(b);
}

pub(super) fn compare_to(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Int(a[0].compare(&a[1])? as i32))
}

/// `valueOf` of an enum.
pub(super) fn enum_value(
    class: ClassId,
    names: impl IntoIterator<Item = &'static str>,
    name: &Value,
    make: impl Fn(usize) -> Value,
) -> Result {
    if name.is_null() {
        return Err(null_pointer("Name is null"));
    }
    let name = name.as_str()?;
    let at = names.into_iter().position(|own| own == name);
    at.map(make).ok_or_else(|| illegal_argument(format!("No enum constant {}.{name}", class.name())))
}

/// Name and position of a constant of an enum.
fn enum_parts(value: &Value) -> Option<(&'static str, i32)> {
    if let Some(field) = value.as_obj::<Field>() {
        return Some((field.constant(), *field as i32));
    }
    if let Some(unit) = value.as_obj::<Unit>() {
        return Some((unit.constant(), *unit as i32));
    }
    match value.as_obj::<Temporal>() {
        Some(Temporal::Weekday(day)) => {
            return Some((crate::time::calendar::WEEKDAYS[*day as usize - 1], *day as i32 - 1));
        }
        Some(Temporal::Month(month)) => {
            return Some((crate::time::calendar::MONTHS[*month as usize - 1], *month as i32 - 1));
        }
        _ => {}
    }
    big::rounding_name(value).or_else(|| super::time::style_name(value))
}

// Exceptions.

fn install_exceptions(b: &mut Builder) {
    // A constructor does not learn its class, so each class has its own. They
    // take nothing or a message.
    macro_rules! constructors {
        ($($class:ident)*) => {
            $(b.class(types::$class)
                .create("()", |_, _| Ok(exception(types::$class, &[])))
                .create("(String)", |_, a| Ok(exception(types::$class, a)));)*
        };
    }
    constructors! {
        EXCEPTION RUNTIME_EXCEPTION ILLEGAL_ARGUMENT ILLEGAL_STATE CLASS_CAST NULL_POINTER ARITHMETIC
        INDEX_OUT_OF_BOUNDS STRING_INDEX ARRAY_INDEX NEGATIVE_ARRAY_SIZE ARRAY_STORE NUMBER_FORMAT UNSUPPORTED
        CLONE_NOT_SUPPORTED INTERRUPTED REFLECTIVE_OPERATION CLASS_NOT_FOUND NO_SUCH_FIELD NO_SUCH_METHOD
        CONCURRENT_MODIFICATION NO_SUCH_ELEMENT DATE_TIME
    }
    b.class(types::EMPTY_STACK).create("()", |_, _| Ok(exception(types::EMPTY_STACK, &[])));
    b.class(types::EXCEPTION)
        .method("String getLocalizedMessage()", message)
        .method("String getMessage()", message)
        // There is no stack to speak of.
        .method("Object[] getStackTrace()", |_, _| Ok(Value::array(ty::OBJECT, Vec::new())));
}

fn exception(class: ClassId, a: &[Value]) -> Value {
    let message = a.first().and_then(|m| m.to_text().ok().filter(|_| !m.is_null()));
    Value::obj(Caught(crate::error::Exception {
        class,
        message,
        pos: None,
        cause: None,
        explained: None,
        inner: None,
    }))
}

fn message(_: &mut Vm, a: &[Value]) -> Result {
    let message = a[0].as_obj::<Caught>().and_then(|caught| caught.0.message.as_deref());
    Ok(message.map_or(Value::Null, Value::str))
}

// Objects and System.

fn install_objects(b: &mut Builder) {
    b.class(types::OBJECTS)
        .fixed("String toString(Object)", |_, a| a[0].to_text().map(Value::str))
        .fixed("String toString(Object, String)", |_, a| {
            if a[0].is_null() { Ok(a[1].clone()) } else { a[0].to_text().map(Value::str) }
        })
        .fixed("boolean deepEquals(Object, Object)", |_, a| Ok(Value::Bool(list::deep_equals(&a[0], &a[1]))))
        .fixed("boolean equals(Object, Object)", |_, a| Ok(Value::Bool(a[0].equals(&a[1]))))
        .fixed("boolean isNull(Object)", |_, a| Ok(Value::Bool(a[0].is_null())))
        .fixed("boolean nonNull(Object)", |_, a| Ok(Value::Bool(!a[0].is_null())))
        .fixed("def requireNonNull(def)", |_, a| match &a[0] {
            Value::Null => Err(throw_bare(types::NULL_POINTER)),
            value => Ok(value.clone()),
        })
        .fixed("def requireNonNull(def, String)", |_, a| match &a[0] {
            Value::Null => Err(null_pointer(a[1].to_text()?)),
            value => Ok(value.clone()),
        })
        .fixed("int compare(def, def, Comparator)", |vm, a| {
            Ok(Value::Int(if a[0].same(&a[1]) { 0 } else { order(vm, &a[2], &a[0], &a[1])? as i32 }))
        })
        .fixed("int hash(Object[])", |vm, a| {
            let values = elements(vm, &a[0])?;
            Ok(Value::Int(values.iter().fold(1i32, |h, v| h.wrapping_mul(31).wrapping_add(v.hash_code()))))
        })
        .fixed("int hashCode(Object)", |_, a| Ok(Value::Int(a[0].hash_code())));
}

fn install_system(b: &mut Builder) {
    b.class(types::SYSTEM)
        .fixed("long currentTimeMillis()", |_, _| Ok(Value::Long(millis_now())))
        .fixed("long nanoTime()", |_, _| {
            // Counted from the first call, as the origin has no meaning.
            static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
            Ok(Value::Long(START.elapsed().as_nanos() as i64 + 1))
        })
        .fixed("void arraycopy(Object, int, Object, int, int)", array_copy);
}

pub(crate) fn millis_now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn array_copy(_: &mut Vm, a: &[Value]) -> Result {
    let (from, to) = (array(&a[0])?, array(&a[2])?);
    let (ListKind::Array(own), ListKind::Array(other)) = (from.kind, to.kind) else {
        return Err(throw(types::ARRAY_STORE, "arraycopy: source or destination is not an array"));
    };
    if own != other && (own.is_primitive() || other.is_primitive()) {
        return Err(throw(
            types::ARRAY_STORE,
            format!("arraycopy: type mismatch: can not copy {own}[] into {other}[]"),
        ));
    }
    let (at, into, len) = (a[1].to_i64(), a[3].to_i64(), a[4].to_i64());
    if len < 0 {
        return Err(array_index(format!("arraycopy: length {len} is negative")));
    }
    for (name, first, list, ty) in [("source", at, from, own), ("destination", into, to, other)] {
        let shown = if ty.is_primitive() {
            format!("{ty}[{}]", list.len())
        } else {
            format!("object array[{}]", list.len())
        };
        if first < 0 {
            return Err(array_index(format!("arraycopy: {name} index {first} out of bounds for {shown}")));
        }
        if first + len > list.len() as i64 {
            let last = first + len;
            return Err(array_index(format!(
                "arraycopy: last {name} index {last} out of bounds for {shown}"
            )));
        }
    }
    let moved: Vec<Value> = from.with(|items| items[at as usize..(at + len) as usize].to_vec());
    meter::work(moved.len() / 8);
    for (i, value) in moved.into_iter().enumerate() {
        to.set(into as usize + i, value);
    }
    Ok(Value::Null)
}

// StringJoiner and StringTokenizer.

struct StringJoiner {
    separator: String,
    prefix: String,
    suffix: String,
    /// None as long as nothing was added.
    joined: RefCell<Option<String>>,
    empty: RefCell<Option<String>>,
}

impl StringJoiner {
    fn text(&self) -> String {
        match (&*self.joined.borrow(), &*self.empty.borrow()) {
            (None, Some(empty)) => empty.clone(),
            (joined, _) => format!("{}{}{}", self.prefix, joined.as_deref().unwrap_or(""), self.suffix),
        }
    }

    fn add(&self, more: &str) -> Result<()> {
        let mut joined = self.joined.borrow_mut();
        let len = joined.as_ref().map_or(0, String::len);
        meter::reserve((len + more.len() + self.separator.len()) * 2)?;
        match &mut *joined {
            Some(text) => {
                text.push_str(&self.separator);
                text.push_str(more);
            }
            None => *joined = Some(more.to_string()),
        }
        Ok(())
    }
}

impl Object for StringJoiner {
    fn class(&self) -> ClassId {
        types::STRING_JOINER
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.text())
    }
}

struct StringTokenizer {
    text: Vec<char>,
    state: RefCell<(usize, Vec<char>)>,
    /// Whether the separators are tokens, too.
    all: bool,
}

impl Object for StringTokenizer {
    fn class(&self) -> ClassId {
        types::STRING_TOKENIZER
    }
}

impl StringTokenizer {
    fn make(a: &[Value]) -> Result {
        let separators =
            a.get(1).map_or(Ok(" \t\n\r\u{c}".to_string()), |s| s.as_str().map(str::to_string))?;
        let text = a[0].as_str()?;
        meter::reserve(text.len() * 4)?;
        let state = RefCell::new((0, separators.chars().collect()));
        Ok(Value::obj(StringTokenizer {
            text: text.chars().collect(),
            state,
            all: a.get(2).is_some_and(Value::truth),
        }))
    }

    /// The next token from a place on, and where it ends.
    fn token(&self, mut at: usize, separators: &[char]) -> Option<(usize, usize)> {
        let separates = |at: usize| self.text.get(at).is_some_and(|c| separators.contains(c));
        while !self.all && separates(at) {
            at += 1;
        }
        if at >= self.text.len() {
            return None;
        }
        let mut end = at;
        while end < self.text.len() && !separates(end) {
            end += 1;
        }
        Some((at, end.max(at + 1)))
    }

    fn next(&self) -> Result {
        let mut state = self.state.borrow_mut();
        let Some((from, to)) = self.token(state.0, &state.1) else {
            return Err(throw_bare(types::NO_SUCH_ELEMENT));
        };
        state.0 = to;
        meter::work((to - from) / 16);
        Ok(Value::str(self.text[from..to].iter().collect::<String>()))
    }
}

fn joiner(value: &Value) -> Result<&StringJoiner> {
    value.as_obj::<StringJoiner>().ok_or_else(|| wrong_class(value, ty::class(types::STRING_JOINER)))
}

fn tokenizer(value: &Value) -> Result<&StringTokenizer> {
    value.as_obj::<StringTokenizer>().ok_or_else(|| wrong_class(value, ty::class(types::STRING_TOKENIZER)))
}

fn new_joiner(_: &mut Vm, a: &[Value]) -> Result {
    let part = |at: usize| a.get(at).map_or(Ok(String::new()), |v| chars(v).map(|t| t.as_str().to_string()));
    Ok(Value::obj(StringJoiner {
        separator: part(0)?,
        prefix: part(1)?,
        suffix: part(2)?,
        joined: RefCell::default(),
        empty: RefCell::default(),
    }))
}

fn install_text_helpers(b: &mut Builder) {
    b.class(types::STRING_JOINER)
        .create("(CharSequence)", new_joiner)
        .create("(CharSequence, CharSequence, CharSequence)", new_joiner)
        .method("StringJoiner add(CharSequence)", |_, a| {
            joiner(&a[0])?.add(&a[1].to_text()?)?;
            Ok(a[0].clone())
        })
        .method("int length()", |_, a| Ok(Value::Int(joiner(&a[0])?.text().encode_utf16().count() as i32)))
        .method("StringJoiner merge(StringJoiner)", |_, a| {
            let more = joiner(&a[1])?.joined.borrow().clone();
            if let Some(more) = more {
                joiner(&a[0])?.add(&more)?;
            }
            Ok(a[0].clone())
        })
        .method("StringJoiner setEmptyValue(CharSequence)", |_, a| {
            *joiner(&a[0])?.empty.borrow_mut() = Some(chars(&a[1])?.as_str().to_string());
            Ok(a[0].clone())
        });
    b.class(types::STRING_TOKENIZER)
        .create("(String)", |_, a| StringTokenizer::make(a))
        .create("(String, String)", |_, a| StringTokenizer::make(a))
        .create("(String, String, boolean)", |_, a| StringTokenizer::make(a))
        .method("int countTokens()", |_, a| {
            let tokens = tokenizer(&a[0])?;
            let (mut at, separators) = tokens.state.borrow().clone();
            meter::work(tokens.text.len() / 8);
            let mut count = 0;
            while let Some((_, end)) = tokens.token(at, &separators) {
                at = end;
                count += 1;
            }
            Ok(Value::Int(count))
        })
        .method("boolean hasMoreTokens()", |_, a| {
            let tokens = tokenizer(&a[0])?;
            let state = tokens.state.borrow();
            Ok(Value::Bool(tokens.token(state.0, &state.1).is_some()))
        })
        .method("String nextToken()", |_, a| tokenizer(&a[0])?.next())
        .method("String nextToken(String)", |_, a| {
            let tokens = tokenizer(&a[0])?;
            tokens.state.borrow_mut().1 = a[1].as_str()?.chars().collect();
            tokens.next()
        });
}

// UUIDs.

#[derive(Clone, Copy, PartialEq)]
struct Uuid(u128);

impl Object for Uuid {
    fn class(&self) -> ClassId {
        types::UUID
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let hex = format!("{:032x}", self.0);
        out.push(&[&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-"))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Uuid>() == Some(self)
    }

    fn hash_code(&self) -> i32 {
        hash_long(self.high() ^ self.0 as i64)
    }

    fn compare(&self, other: &Value) -> Option<Ordering> {
        // Java compares the halves as signed numbers.
        let other = other.as_obj::<Uuid>()?;
        Some(self.high().cmp(&other.high()).then((self.0 as i64).cmp(&(other.0 as i64))))
    }
}

impl Uuid {
    fn high(self) -> i64 {
        (self.0 >> 64) as i64
    }

    fn version(self) -> i32 {
        (self.0 >> 76 & 0xF) as i32
    }

    /// Marks random or hashed bits as a UUID of a version.
    fn stamped(bits: u128, version: u128) -> Uuid {
        Uuid(bits & !(0xF << 76) & !(0b11 << 62) | version << 76 | 0b10 << 62)
    }

    fn read(text: &str) -> Option<Uuid> {
        let parts: Vec<&str> = text.split('-').collect();
        let [a, b, c, d, e] = parts[..] else { return None };
        let mut bits = 0;
        // Shorter parts count as if they had zeros in front.
        for (part, size) in [(a, 32), (b, 16), (c, 16), (d, 16), (e, 48)] {
            if part.is_empty() || part.starts_with(['+', '-']) {
                return None;
            }
            bits = bits << size | u128::from_str_radix(part, 16).ok()? & ((1 << size) - 1);
        }
        (text.len() <= 36).then_some(Uuid(bits))
    }
}

fn uuid(value: &Value) -> Result<Uuid> {
    value.as_obj::<Uuid>().copied().ok_or_else(|| wrong_class(value, ty::class(types::UUID)))
}

fn timed(value: &Value) -> Result<Uuid> {
    let own = uuid(value)?;
    if own.version() == 1 { Ok(own) } else { Err(unsupported("Not a time-based UUID")) }
}

fn install_uuid(b: &mut Builder) {
    b.class(types::UUID)
        .create("(long, long)", |_, a| {
            Ok(Value::obj(Uuid((a[0].to_i64() as u64 as u128) << 64 | a[1].to_i64() as u64 as u128)))
        })
        .fixed("UUID fromString(String)", |_, a| {
            let text = a[0].as_str()?;
            let read = Uuid::read(text).ok_or_else(|| {
                let long = text.encode_utf16().count() > 36;
                illegal_argument(if long {
                    "UUID string too large".to_string()
                } else {
                    format!("Invalid UUID string: {text}")
                })
            })?;
            Ok(Value::obj(read))
        })
        .fixed("UUID nameUUIDFromBytes(byte[])", |_, a| {
            let hash: [u8; 16] = md5::Md5::digest(byte_array(&a[0])?).into();
            Ok(Value::obj(Uuid::stamped(u128::from_be_bytes(hash), 3)))
        })
        .fixed("UUID randomUUID()", |_, _| {
            let bits = (super::random::any_bits() as u128) << 64 | super::random::any_bits() as u128;
            Ok(Value::obj(Uuid::stamped(bits, 4)))
        })
        .method("int clockSequence()", |_, a| Ok(Value::Int((timed(&a[0])?.0 >> 48 & 0x3FFF) as i32)))
        .method("int compareTo(UUID)", |_, a| Ok(Value::Int(a[0].compare(&a[1])? as i32)))
        .method("long getLeastSignificantBits()", |_, a| Ok(Value::Long(uuid(&a[0])?.0 as i64)))
        .method("long getMostSignificantBits()", |_, a| Ok(Value::Long(uuid(&a[0])?.high())))
        .method("long node()", |_, a| Ok(Value::Long((timed(&a[0])?.0 & 0xFFFF_FFFF_FFFF) as i64)))
        .method("long timestamp()", |_, a| {
            let high = timed(&a[0])?.high();
            Ok(Value::Long((high & 0xFFF) << 48 | (high >> 16 & 0xFFFF) << 32 | (high as u64 >> 32) as i64))
        })
        .method("int variant()", |_, a| {
            let low = uuid(&a[0])?.0 as u64;
            Ok(Value::Int(((low >> (64 - (low >> 62))) & ((low as i64) >> 63) as u64) as i32))
        })
        .method("int version()", |_, a| Ok(Value::Int(uuid(&a[0])?.version())));
}

// Bytes.

pub(crate) fn byte_array(value: &Value) -> Result<Vec<u8>> {
    let list = array(value)?;
    meter::reserve(list.len())?;
    meter::work(list.len() / 16);
    Ok(list.with(|items| items.iter().map(|b| b.to_i32() as u8).collect()))
}

pub(crate) fn from_bytes(bytes: &[u8]) -> Result {
    meter::reserve(bytes.len() * size_of::<Value>())?;
    Ok(Value::array(ty::BYTE, bytes.iter().map(|b| Value::Byte(*b as i8)).collect()))
}

#[derive(Clone, Copy, PartialEq)]
enum Base64Kind {
    Plain,
    Url,
    /// Lines of 76 characters.
    Mime,
}

struct Base64Coder {
    class: ClassId,
    kind: Base64Kind,
    padding: bool,
}

impl Object for Base64Coder {
    fn class(&self) -> ClassId {
        self.class
    }
}

impl Base64Coder {
    fn encode(&self, bytes: &[u8]) -> String {
        match (self.kind, self.padding) {
            (Base64Kind::Url, true) => URL_SAFE.encode(bytes),
            (Base64Kind::Url, false) => URL_SAFE_NO_PAD.encode(bytes),
            (Base64Kind::Plain, true) => STANDARD.encode(bytes),
            (Base64Kind::Plain, false) => STANDARD_NO_PAD.encode(bytes),
            (Base64Kind::Mime, _) => {
                let text = STANDARD.encode(bytes);
                let lines: Vec<&str> =
                    (0..text.len()).step_by(76).map(|at| &text[at..(at + 76).min(text.len())]).collect();
                lines.join("\r\n")
            }
        }
    }

    fn decode(&self, text: &str) -> Result<Vec<u8>> {
        match self.kind {
            Base64Kind::Plain => super::string::decode_base64(text),
            Base64Kind::Url => {
                if let Some(c) = text.chars().find(|c| matches!(c, '+' | '/')) {
                    return Err(illegal_argument(format!("Illegal base64 character {:x}", c as u32)));
                }
                super::string::decode_base64(&text.replace('-', "+").replace('_', "/"))
            }
            Base64Kind::Mime => {
                let known = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=');
                super::string::decode_base64(&text.chars().filter(known).collect::<String>())
            }
        }
    }
}

fn coder(value: &Value) -> Result<&Base64Coder> {
    value.as_obj::<Base64Coder>().ok_or_else(|| wrong_class(value, ty::class(types::BASE64)))
}

fn encoder(kind: Base64Kind) -> Result {
    Ok(Value::obj(Base64Coder { class: types::BASE64_ENCODER, kind, padding: true }))
}

fn decoder(kind: Base64Kind) -> Result {
    Ok(Value::obj(Base64Coder { class: types::BASE64_DECODER, kind, padding: true }))
}

/// Writes bytes into an array that has to be large enough.
fn fill(into: &Value, bytes: &[u8]) -> Result {
    let list = array(into)?;
    if list.len() < bytes.len() {
        return Err(illegal_argument("Output byte array is too small for encoding all input bytes"));
    }
    list.edit(|items| items.iter_mut().zip(bytes).for_each(|(slot, b)| *slot = Value::Byte(*b as i8)));
    Ok(Value::Int(bytes.len() as i32))
}

fn install_base64(b: &mut Builder) {
    b.class(types::BASE64)
        .fixed("Base64.Decoder getDecoder()", |_, _| decoder(Base64Kind::Plain))
        .fixed("Base64.Decoder getMimeDecoder()", |_, _| decoder(Base64Kind::Mime))
        .fixed("Base64.Decoder getUrlDecoder()", |_, _| decoder(Base64Kind::Url))
        .fixed("Base64.Encoder getEncoder()", |_, _| encoder(Base64Kind::Plain))
        .fixed("Base64.Encoder getMimeEncoder()", |_, _| encoder(Base64Kind::Mime))
        .fixed("Base64.Encoder getUrlEncoder()", |_, _| encoder(Base64Kind::Url));
    b.class(types::BASE64_ENCODER)
        .method("int encode(byte[], byte[])", |_, a| {
            fill(&a[2], coder(&a[0])?.encode(&byte_array(&a[1])?).as_bytes())
        })
        .method("String encodeToString(byte[])", |_, a| {
            Ok(Value::str(coder(&a[0])?.encode(&byte_array(&a[1])?)))
        })
        .method("Base64.Encoder withoutPadding()", |_, a| {
            let own = coder(&a[0])?;
            Ok(Value::obj(Base64Coder { class: own.class, kind: own.kind, padding: false }))
        });
    b.class(types::BASE64_DECODER)
        .method("byte[] decode(String)", |_, a| from_bytes(&coder(&a[0])?.decode(a[1].as_str()?)?))
        .method("int decode(byte[], byte[])", |_, a| {
            let text = byte_array(&a[1])?;
            fill(&a[2], &coder(&a[0])?.decode(&String::from_utf8_lossy(&text))?)
        });
}

struct ByteBuffer {
    bytes: Vec<u8>,
    little: bool,
}

impl Object for ByteBuffer {
    fn class(&self) -> ClassId {
        types::BYTE_BUFFER
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let len = self.bytes.len();
        out.push(&format!("java.nio.HeapByteBuffer[pos=0 lim={len} cap={len}]"))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<ByteBuffer>().is_some_and(|other| self.bytes == other.bytes)
    }
}

/// So many bytes from a place on, in the order of the machine.
fn piece<const N: usize>(a: &[Value]) -> Result<[u8; N]> {
    let buffer =
        a[0].as_obj::<ByteBuffer>().ok_or_else(|| wrong_class(&a[0], ty::class(types::BYTE_BUFFER)))?;
    let at = usize::try_from(a[1].to_i32()).ok();
    let found = at.and_then(|at| buffer.bytes.get(at..at.checked_add(N)?)?.try_into().ok());
    let mut bytes: [u8; N] = found.ok_or_else(|| throw_bare(types::INDEX_OUT_OF_BOUNDS))?;
    if !buffer.little {
        bytes.reverse();
    }
    Ok(bytes)
}

fn install_bytes(b: &mut Builder) {
    b.class(types::BYTE_BUFFER)
        .fixed("ByteBuffer wrap(byte[])", |_, a| {
            Ok(Value::obj(ByteBuffer { bytes: byte_array(&a[0])?, little: false }))
        })
        .method("byte get(int)", |_, a| Ok(Value::Byte(i8::from_le_bytes(piece(a)?))))
        .method("char getChar(int)", |_, a| Ok(Value::Char(u16::from_le_bytes(piece(a)?))))
        .method("double getDouble(int)", |_, a| Ok(Value::Double(f64::from_le_bytes(piece(a)?))))
        .method("float getFloat(int)", |_, a| Ok(Value::Float(f32::from_le_bytes(piece(a)?))))
        .method("int getInt(int)", |_, a| Ok(Value::Int(i32::from_le_bytes(piece(a)?))))
        .method("long getLong(int)", |_, a| Ok(Value::Long(i64::from_le_bytes(piece(a)?))))
        .method("short getShort(int)", |_, a| Ok(Value::Short(i16::from_le_bytes(piece(a)?))))
        .method("int limit()", buffer_size)
        .method("int capacity()", buffer_size)
        .method("int remaining()", buffer_size)
        .method("int position()", |_, _| Ok(Value::Int(0)));
    b.class(types::BYTES_REF)
        .method("boolean bytesEquals(BytesRef)", |_, a| Ok(Value::Bool(a[0].equals(&a[1]))))
        .method("String utf8ToString()", |_, a| Ok(Value::str(String::from_utf8_lossy(&own_bytes(&a[0])?.0))))
        .method("byte[] getBytes()", |_, a| from_bytes(&own_bytes(&a[0])?.0))
        .method("int getLength()", |_, a| Ok(Value::Int(own_bytes(&a[0])?.0.len() as i32)))
        .method("int getOffset()", |_, _| Ok(Value::Int(0)));
}

fn buffer_size(_: &mut Vm, a: &[Value]) -> Result {
    Ok(Value::Int(a[0].as_obj::<ByteBuffer>().map_or(0, |buffer| buffer.bytes.len() as i32)))
}

pub(crate) fn buffer(bytes: &[u8]) -> Value {
    Value::obj(ByteBuffer { bytes: bytes.to_vec(), little: false })
}

fn own_bytes(value: &Value) -> Result<&Bytes> {
    value.as_obj::<Bytes>().ok_or_else(|| wrong_class(value, ty::class(types::BYTES_REF)))
}

// Locales.

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Locale {
    language: String,
    country: String,
}

impl Object for Locale {
    fn class(&self) -> ClassId {
        types::LOCALE
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.language)?;
        if !self.country.is_empty() {
            out.push("_")?;
        }
        out.push(&self.country)
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Locale>() == Some(self)
    }
}

impl Locale {
    pub fn new(language: &str, country: &str) -> Locale {
        Locale { language: language.to_ascii_lowercase(), country: country.to_ascii_uppercase() }
    }

    /// What stands between thousands and before the fraction.
    pub fn separators(&self) -> (char, char) {
        match self.language.as_str() {
            "de" | "es" | "it" | "nl" | "pt" | "id" | "tr" | "da" | "el" | "ro" | "hr" | "sl"
                if self.country != "CH" =>
            {
                ('.', ',')
            }
            "fr" => ('\u{202F}', ','),
            "ru" | "uk" | "pl" | "cs" | "sk" | "bg" | "hu" | "fi" | "sv" | "nb" | "no" => ('\u{A0}', ','),
            _ => (',', '.'),
        }
    }
}

impl Locale {
    /// The day weeks begin with, and the days the first week of a year needs.
    pub fn weeks(&self) -> (i64, i64) {
        const SUNDAY: [&str; 14] =
            ["US", "CA", "MX", "BR", "JP", "KR", "TW", "IN", "IL", "ZA", "CO", "PE", "VE", "PH"];
        const FOUR: [&str; 20] = [
            "AT", "BE", "CH", "CZ", "DE", "DK", "ES", "FI", "FR", "GB", "GR", "HU", "IE", "IT", "LT", "NL",
            "NO", "PL", "PT", "SE",
        ];
        let country = self.country.as_str();
        if country.is_empty() || SUNDAY.contains(&country) {
            // Languages without a country follow the one that speaks them.
            let monday = country.is_empty() && !matches!(self.language.as_str(), "en" | "ja" | "ko");
            return if monday { (1, 1) } else { (7, 1) };
        }
        (1, if FOUR.contains(&country) { 4 } else { 1 })
    }
}

fn locale(value: &Value) -> Result<&Locale> {
    value.as_obj::<Locale>().ok_or_else(|| wrong_class(value, ty::class(types::LOCALE)))
}

fn install_locale(b: &mut Builder) {
    let make: super::Native = |_, a| {
        let country = a.get(1).map_or(Ok(""), Value::as_str)?;
        Ok(Value::obj(Locale::new(a[0].as_str()?, country)))
    };
    let mut members = b
        .class(types::LOCALE)
        .create("(String)", make)
        .create("(String, String)", make)
        .create("(String, String, String)", make)
        .fixed("Locale forLanguageTag(String)", |_, a| {
            let tag = a[0].as_str()?;
            let mut parts = tag.split('-');
            let language = parts.next().filter(|l| *l != "und").unwrap_or("");
            let country = parts
                .find(|part| part.len() == 2 || part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()));
            Ok(Value::obj(Locale::new(language, country.unwrap_or(""))))
        })
        .fixed("Locale getDefault()", |_, _| Ok(Value::obj(Locale::new("en", ""))))
        .method("String getCountry()", |_, a| Ok(Value::str(locale(&a[0])?.country.as_str())))
        .method("String getLanguage()", |_, a| Ok(Value::str(locale(&a[0])?.language.as_str())))
        .method("String getVariant()", |_, _| Ok(Value::str("")))
        .method("String getScript()", |_, _| Ok(Value::str("")))
        .method("String toLanguageTag()", |_, a| {
            let own = locale(&a[0])?;
            let language = if own.language.is_empty() { "und" } else { &own.language };
            let country = if own.country.is_empty() { String::new() } else { format!("-{}", own.country) };
            Ok(Value::str(format!("{language}{country}")))
        });
    macro_rules! constants {
        ($($name:literal $language:literal $country:literal;)*) => {
            $(members = members.constant(concat!("Locale ", $name), || Value::obj(Locale::new($language, $country)));)*
        };
    }
    constants! {
        "ROOT" "" ""; "ENGLISH" "en" ""; "US" "en" "US"; "UK" "en" "GB"; "CANADA" "en" "CA";
        "FRENCH" "fr" ""; "FRANCE" "fr" "FR"; "CANADA_FRENCH" "fr" "CA";
        "GERMAN" "de" ""; "GERMANY" "de" "DE"; "ITALIAN" "it" ""; "ITALY" "it" "IT";
        "JAPANESE" "ja" ""; "JAPAN" "ja" "JP"; "KOREAN" "ko" ""; "KOREA" "ko" "KR";
        "CHINESE" "zh" ""; "CHINA" "zh" "CN"; "PRC" "zh" "CN"; "SIMPLIFIED_CHINESE" "zh" "CN";
        "TAIWAN" "zh" "TW"; "TRADITIONAL_CHINESE" "zh" "TW";
    }
    let _ = members;
}

// Painless's own.

struct Cidr {
    network: IpAddr,
    bits: u32,
}

impl Object for Cidr {
    fn class(&self) -> ClassId {
        types::CIDR
    }
}

fn ip(text: &str) -> Result<IpAddr> {
    text.parse::<IpAddr>()
        .map(|ip| ip.to_canonical())
        .map_err(|_| illegal_argument(format!("'{text}' is not an IP string literal.")))
}

/// The first bits of an address.
fn network(ip: IpAddr, bits: u32) -> u128 {
    let (value, size) = match ip {
        IpAddr::V4(ip) => (u32::from(ip) as u128, 32),
        IpAddr::V6(ip) => (u128::from(ip), 128),
    };
    value.checked_shr(size - bits.min(size)).unwrap_or(0)
}

fn install_painless(b: &mut Builder) {
    b.class(types::CIDR)
        .create("(String)", |_, a| {
            let text = a[0].as_str()?;
            let (address, bits) = match text.split_once('/') {
                Some((address, bits)) => (address, Some(bits)),
                None => (text, None),
            };
            let network = ip(address)?;
            let size = if network.is_ipv4() { 32 } else { 128 };
            let bits = match bits {
                Some(bits) => bits.parse().ok().filter(|b| *b <= size).ok_or_else(|| {
                    illegal_argument(format!("Illegal prefix length [{bits}] in [{text}]. Must be 0-32 for IPv4 ranges, 0-128 for IPv6 ranges"))
                })?,
                None => size,
            };
            Ok(Value::obj(Cidr { network, bits }))
        })
        .method("boolean contains(String)", |_, a| {
            let own = a[0].as_obj::<Cidr>().ok_or_else(|| wrong_class(&a[0], ty::class(types::CIDR)))?;
            if a[1].is_null() || a[1].as_str()?.is_empty() {
                return Ok(Value::Bool(false));
            }
            let ip = ip(a[1].as_str()?)?;
            let same = ip.is_ipv4() == own.network.is_ipv4();
            Ok(Value::Bool(same && network(ip, own.bits) == network(own.network, own.bits)))
        });
    b.class(types::JSON)
        .fixed("String dump(def)", |_, a| json::write(&a[0]).map(Value::str))
        .fixed("String dump(def, boolean)", |_, a| {
            if !a[1].truth() {
                return json::write(&a[0]).map(Value::str);
            }
            let value = json::to_json(&a[0])?;
            serde_json::to_string_pretty(&value)
                .map(|text| Value::str(text.replace("\": ", "\" : ")))
                .map_err(|e| illegal_argument(e.to_string()))
        })
        .fixed("def load(String)", |_, a| json::load(a[0].as_str()?, false));
    b.class(types::DEBUG).fixed("void explain(Object)", |_, a| {
        let known = a[0].runtime_type().is_none_or(Ty::is_nameable);
        let java_class = (!a[0].is_null()).then(|| a[0].java_class());
        let painless_class = java_class.clone().filter(|_| known);
        let mut thrown = throw_bare(types::PAINLESS_EXPLAIN);
        thrown.explained = Some(Explained { painless_class, java_class, text: a[0].to_text()? });
        Err(thrown)
    });
}
