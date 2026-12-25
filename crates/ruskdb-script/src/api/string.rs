//! `String`, `CharSequence`, and what Elasticsearch adds to them.

use std::rc::Rc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::Digest;

use super::collections::elements;
use super::{Builder, printf, regex, stream};
use crate::error::{Result, class_cast, illegal_argument, null_pointer, string_index, throw_bare};
use crate::meter;
use crate::text::Out;
use crate::types::{self, ty};
use crate::value::{List, Text, Value};

/// The text of any `CharSequence`.
pub(crate) fn chars(value: &Value) -> Result<Rc<Text>> {
    match value {
        Value::Str(text) => Ok(text.clone()),
        Value::Null => {
            Err(null_pointer("Cannot invoke \"java.lang.CharSequence.toString()\" because \"s\" is null"))
        }
        _ => Ok(Text::new(value.to_text()?)),
    }
}

pub(crate) fn units(text: &Text) -> Vec<u16> {
    meter::work(text.as_str().len() / 16);
    text.as_str().encode_utf16().collect()
}

/// A position that has to be one of a unit.
pub(crate) fn unit_index(at: &Value, len: usize) -> Result<usize> {
    let at = at.to_i32();
    usize::try_from(at)
        .ok()
        .filter(|i| *i < len)
        .ok_or_else(|| string_index(format!("Index {at} out of bounds for length {len}")))
}

/// Two positions that have to be in order and within a length.
pub(crate) fn unit_range(from: i32, to: i32, len: usize) -> Result<(usize, usize)> {
    if from < 0 || to < from || to as usize > len {
        return Err(string_index(format!("Range [{from}, {to}) out of bounds for length {len}")));
    }
    Ok((from as usize, to as usize))
}

pub(crate) fn part(text: &Text, from: i32, to: i32) -> Result {
    let (from, to) = unit_range(from, to, text.len())?;
    Ok(Value::str(text.slice(from, to)))
}

/// Where a text begins in another, looking from a position onwards.
pub(crate) fn index_of(text: &Text, find: &str, from: i32) -> i32 {
    let from = usize::try_from(from).unwrap_or(0).min(text.len());
    meter::work(text.as_str().len() / 64);
    let start = text.byte_of(from);
    text.as_str()[start..].find(find).map_or(-1, |at| text.unit_of(start + at) as i32)
}

/// Where a text begins last, at a position or before it.
pub(crate) fn last_index_of(text: &Text, find: &str, from: i32) -> i32 {
    let Ok(from) = usize::try_from(from) else { return -1 };
    meter::work(text.as_str().len() / 64);
    let end = (text.byte_of(from) + find.len()).min(text.as_str().len());
    let mut end = end.max(find.len().min(end));
    while !text.as_str().is_char_boundary(end) {
        end += 1;
    }
    text.as_str()[..end].rfind(find).map_or(-1, |at| text.unit_of(at) as i32)
}

pub(crate) fn code_point_at(units: &[u16], at: usize) -> i32 {
    let first = units[at] as i32;
    match units.get(at + 1) {
        Some(low) if (0xD800..0xDC00).contains(&first) && (0xDC00..0xE000).contains(low) => {
            0x10000 + ((first - 0xD800) << 10) + (*low as i32 - 0xDC00)
        }
        _ => first,
    }
}

pub(crate) fn code_point_before(units: &[u16], at: usize) -> i32 {
    match at.checked_sub(2) {
        Some(start) if code_point_at(units, start) > 0xFFFF => code_point_at(units, start),
        _ => units[at - 1] as i32,
    }
}

pub(crate) fn code_points(units: &[u16]) -> usize {
    char::decode_utf16(units.iter().copied()).count()
}

/// The position so many code points further on.
pub(crate) fn offset_by_code_points(units: &[u16], from: i32, count: i32) -> Result<i32> {
    let mut at = from;
    if from < 0 || from as usize > units.len() {
        return Err(throw_bare(types::INDEX_OUT_OF_BOUNDS));
    }
    for _ in 0..count.unsigned_abs() {
        let wide = |at: i32| {
            usize::try_from(at).is_ok_and(|at| at < units.len() && code_point_at(units, at) > 0xFFFF)
        };
        if count > 0 {
            at += if wide(at) { 2 } else { 1 }
        } else {
            at -= if wide(at - 2) { 2 } else { 1 }
        }
        if at < 0 || at as usize > units.len() {
            return Err(throw_bare(types::INDEX_OUT_OF_BOUNDS));
        }
    }
    Ok(at)
}

/// Copies units into an array of characters.
pub(crate) fn get_chars(units: &[u16], a: &[Value]) -> Result {
    let (from, to) = unit_range(a[1].to_i32(), a[2].to_i32(), units.len())?;
    let into = array(&a[3])?;
    let (at, len) = (a[4].to_i32(), into.len());
    let count = to - from;
    if at < 0 || at as usize + count > len {
        return Err(string_index(format!("Range [{at}, {at} + {count}) out of bounds for length {len}")));
    }
    into.edit(|items| {
        for (slot, unit) in items[at as usize..].iter_mut().zip(&units[from..to]) {
            *slot = Value::Char(*unit);
        }
    });
    Ok(Value::Null)
}

pub(crate) fn array(value: &Value) -> Result<&Rc<List>> {
    match value {
        Value::List(list) => Ok(list),
        _ => Err(null_pointer("Cannot read the array length because the array is null")),
    }
}

pub(crate) fn from_units(units: &[u16]) -> Value {
    Value::str(String::from_utf16_lossy(units))
}

fn char_array(value: &Value) -> Result<Vec<u16>> {
    Ok(array(value)?.with(|items| items.iter().map(|c| c.to_i32() as u16).collect()))
}

/// Compares two texts part by part, as `regionMatches` does.
fn region_matches(ignore_case: bool, own: &Text, a: &[Value]) -> Result {
    let other = a[1].text()?;
    let (from, other_from, len) = (a[0].to_i64(), a[2].to_i64(), a[3].to_i64());
    let fits = |text: &Text, from: i64| from >= 0 && from + len <= text.len() as i64;
    if !fits(own, from) || !fits(other, other_from) {
        return Ok(Value::Bool(false));
    }
    if len <= 0 {
        return Ok(Value::Bool(true));
    }
    let own = own.slice(from as usize, (from + len) as usize);
    let other = other.slice(other_from as usize, (other_from + len) as usize);
    Ok(Value::Bool(own == other || ignore_case && fold(&own) == fold(&other)))
}

/// Case folding the way `equalsIgnoreCase` goes about it.
fn fold(text: &str) -> String {
    let single = |c: char| {
        let mut upper = c.to_uppercase();
        let c = upper.next().filter(|_| upper.next().is_none()).unwrap_or(c);
        let mut lower = c.to_lowercase();
        lower.next().filter(|_| lower.next().is_none()).unwrap_or(c)
    };
    text.chars().map(single).collect()
}

fn replace(text: &Text, from: &str, to: &str) -> Result {
    let parts = text.as_str().matches(from).count();
    meter::work(text.as_str().len() / 32);
    if parts == 0 {
        return Ok(Value::str(text.as_str()));
    }
    meter::reserve(text.as_str().len() + parts * to.len())?;
    Ok(Value::str(text.as_str().replace(from, to)))
}

/// `splitOnToken`: without a limit, all parts are kept, empty ones as well.
fn split_on(text: &str, token: &str, limit: i32) -> Result {
    if token.is_empty() {
        return Ok(strings(vec![text]));
    }
    meter::reserve(text.matches(token).count() * size_of::<&str>())?;
    Ok(strings(if limit > 0 {
        text.splitn(limit as usize, token).collect()
    } else {
        text.split(token).collect()
    }))
}

/// An array of strings.
pub(crate) fn strings<T: Into<Box<str>>>(parts: Vec<T>) -> Value {
    Value::array(ty::STRING, parts.into_iter().map(Value::str).collect())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Text for hashing or encoding, counted by its length.
fn bytes(value: &Value) -> Result<&[u8]> {
    let text = value.as_str()?;
    meter::work(text.len() / 8);
    Ok(text.as_bytes())
}

pub(crate) fn decode_base64(text: &str) -> Result<Vec<u8>> {
    meter::work(text.len() / 16);
    // Java takes text without the padding, too.
    base64::engine::general_purpose::STANDARD_NO_PAD.decode(text.trim_end_matches('=')).map_err(|e| match e {
        base64::DecodeError::InvalidByte(_, byte) => {
            illegal_argument(format!("Illegal base64 character {byte:x}"))
        }
        _ => illegal_argument("Input byte[] should at least have 2 bytes for base64 bytes"),
    })
}

fn join(separator: &Value, items: &[Value]) -> Result {
    let separator = chars(separator)?;
    let mut out = Out::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(separator.as_str())?;
        }
        if !item.is_null() && !item.is_a(ty::class(types::CHAR_SEQUENCE)) {
            return Err(class_cast(format!(
                "class {} cannot be cast to class java.lang.CharSequence ({0} and java.lang.CharSequence \
                 are in module java.base of loader 'bootstrap')",
                item.class_name()
            )));
        }
        item.show(&mut out)?;
    }
    Ok(Value::str(out.finish()))
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::STRING)
        .create("()", |_, _| Ok(Value::str("")))
        .fixed("String copyValueOf(char[])", |_, a| Ok(from_units(&char_array(&a[0])?)))
        .fixed("String copyValueOf(char[], int, int)", |_, a| {
            let units = char_array(&a[0])?;
            let (from, count, len) = (a[1].to_i32(), a[2].to_i32(), units.len());
            if from < 0 || count < 0 || from as i64 + count as i64 > len as i64 {
                return Err(string_index(format!("offset {from}, count {count}, length {len}")));
            }
            Ok(from_units(&units[from as usize..(from + count) as usize]))
        })
        .fixed("String format(Locale, String, def[])", |vm, a| {
            let args = elements(vm, &a[2])?;
            printf::format(&a[0], &a[1], &args)
        })
        .fixed("String format(String, def[])", |vm, a| {
            let args = elements(vm, &a[1])?;
            printf::format(&Value::Null, &a[0], &args)
        })
        .fixed("String join(CharSequence, Iterable)", |vm, a| {
            let items = elements(vm, &a[1])?;
            join(&a[0], &items)
        })
        .fixed("String valueOf(def)", |_, a| a[0].to_text().map(Value::str))
        .method("int codePointAt(int)", |_, a| {
            let units = units(a[0].text()?);
            let at = unit_index(&a[1], units.len())?;
            Ok(Value::Int(code_point_at(&units, at)))
        })
        .method("int codePointBefore(int)", |_, a| {
            let units = units(a[0].text()?);
            let at = unit_index(&Value::Int(a[1].to_i32().wrapping_sub(1)), units.len())?;
            Ok(Value::Int(code_point_before(&units, at + 1)))
        })
        .method("int codePointCount(int, int)", |_, a| {
            let units = units(a[0].text()?);
            let (from, to) = unit_range(a[1].to_i32(), a[2].to_i32(), units.len())
                .map_err(|_| throw_bare(types::INDEX_OUT_OF_BOUNDS))?;
            Ok(Value::Int(code_points(&units[from..to]) as i32))
        })
        .method("int compareTo(String)", |_, a| compare(a[0].as_str()?, a[1].as_str()?))
        .method("int compareToIgnoreCase(String)", |_, a| {
            compare(&fold(a[0].as_str()?), &fold(a[1].as_str()?))
        })
        .method("String concat(String)", |_, a| {
            let mut out = Out::new();
            out.push(a[0].as_str()?)?;
            out.push(a[1].as_str()?)?;
            Ok(Value::str(out.finish()))
        })
        .method("boolean contains(CharSequence)", |_, a| {
            let (own, find) = (a[0].as_str()?, chars(&a[1])?);
            meter::work(own.len() / 64);
            Ok(Value::Bool(own.contains(find.as_str())))
        })
        .method("boolean contentEquals(CharSequence)", |_, a| {
            Ok(Value::Bool(a[0].as_str()? == chars(&a[1])?.as_str()))
        })
        .method("boolean endsWith(String)", |_, a| Ok(Value::Bool(a[0].as_str()?.ends_with(a[1].as_str()?))))
        .method("boolean equalsIgnoreCase(String)", |_, a| {
            Ok(Value::Bool(!a[1].is_null() && fold(a[0].as_str()?) == fold(a[1].as_str()?)))
        })
        .method("void getChars(int, int, char[], int)", |_, a| get_chars(&units(a[0].text()?), a))
        .method("int indexOf(String)", |_, a| Ok(Value::Int(index_of(a[0].text()?, a[1].as_str()?, 0))))
        .method("int indexOf(String, int)", |_, a| {
            Ok(Value::Int(index_of(a[0].text()?, a[1].as_str()?, a[2].to_i32())))
        })
        .method("boolean isEmpty()", |_, a| Ok(Value::Bool(a[0].as_str()?.is_empty())))
        .method("int lastIndexOf(String)", |_, a| {
            Ok(Value::Int(last_index_of(a[0].text()?, a[1].as_str()?, i32::MAX)))
        })
        .method("int lastIndexOf(String, int)", |_, a| {
            Ok(Value::Int(last_index_of(a[0].text()?, a[1].as_str()?, a[2].to_i32())))
        })
        .method("int offsetByCodePoints(int, int)", |_, a| {
            offset_by_code_points(&units(a[0].text()?), a[1].to_i32(), a[2].to_i32()).map(Value::Int)
        })
        .method("boolean regionMatches(int, String, int, int)", |_, a| {
            region_matches(false, a[0].text()?, &a[1..])
        })
        .method("boolean regionMatches(boolean, int, String, int, int)", |_, a| {
            region_matches(a[1].truth(), a[0].text()?, &a[2..])
        })
        .method("String replace(CharSequence, CharSequence)", |_, a| {
            replace(a[0].text()?, chars(&a[1])?.as_str(), chars(&a[2])?.as_str())
        })
        .method("boolean startsWith(String)", |_, a| {
            Ok(Value::Bool(a[0].as_str()?.starts_with(a[1].as_str()?)))
        })
        .method("boolean startsWith(String, int)", |_, a| {
            let (own, at) = (a[0].text()?, a[2].to_i32());
            let within = usize::try_from(at).ok().filter(|at| *at <= own.len());
            let rest = within.map(|at| own.slice(at, own.len()));
            Ok(Value::Bool(rest.is_some_and(|rest| a[1].as_str().is_ok_and(|find| rest.starts_with(find)))))
        })
        .method("String substring(int)", |_, a| {
            let text = a[0].text()?;
            part(text, a[1].to_i32(), text.len() as i32)
        })
        .method("String substring(int, int)", |_, a| part(a[0].text()?, a[1].to_i32(), a[2].to_i32()))
        .method("char[] toCharArray()", |_, a| {
            let text = a[0].text()?;
            meter::reserve(text.len() * size_of::<Value>())?;
            Ok(Value::array(ty::CHAR, units(text).into_iter().map(Value::Char).collect()))
        })
        .method("String toLowerCase()", |_, a| Ok(Value::str(a[0].as_str()?.to_lowercase())))
        .method("String toLowerCase(Locale)", |_, a| Ok(Value::str(a[0].as_str()?.to_lowercase())))
        .method("String toUpperCase()", |_, a| Ok(Value::str(a[0].as_str()?.to_uppercase())))
        .method("String toUpperCase(Locale)", |_, a| Ok(Value::str(a[0].as_str()?.to_uppercase())))
        .method("String trim()", |_, a| Ok(Value::str(a[0].as_str()?.trim_matches(|c| c <= ' '))));
    install_additions(b);
    b.class(types::CHAR_SEQUENCE)
        .method("char charAt(int)", |_, a| {
            let text = chars(&a[0])?;
            let at = unit_index(&a[1], text.len())?;
            Ok(Value::Char(text.unit(at).unwrap_or_default()))
        })
        .method("IntStream chars()", |_, a| {
            let units = units(&*chars(&a[0])?);
            Ok(stream::numbers(types::INT_STREAM, units.into_iter().map(|c| Value::Int(c as i32)).collect()))
        })
        .method("IntStream codePoints()", |_, a| {
            let text = chars(&a[0])?;
            let points = text.as_str().chars().map(|c| Value::Int(c as i32)).collect();
            Ok(stream::numbers(types::INT_STREAM, points))
        })
        .method("int length()", |_, a| Ok(Value::Int(chars(&a[0])?.len() as i32)))
        .method("CharSequence subSequence(int, int)", |_, a| {
            part(&*chars(&a[0])?, a[1].to_i32(), a[2].to_i32())
        })
        .method("String replaceAll(Pattern, Function)", |vm, a| regex::replace(vm, a, usize::MAX))
        .method("String replaceFirst(Pattern, Function)", |vm, a| regex::replace(vm, a, 1))
        .method("String toString()", |_, a| Ok(Value::Str(chars(&a[0])?)));
}

/// The difference of the first two units that differ, or of the lengths.
fn compare(a: &str, b: &str) -> Result {
    meter::work(a.len().min(b.len()) / 64);
    let (mut a, mut b) = (a.encode_utf16(), b.encode_utf16());
    loop {
        let difference = match (a.next(), b.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => x as i32 - y as i32,
            (None, None) => 0,
            (Some(_), None) => 1 + a.count() as i32,
            (None, Some(_)) => -1 - b.count() as i32,
        };
        return Ok(Value::Int(difference));
    }
}

/// What Elasticsearch adds to strings.
fn install_additions(b: &mut Builder) {
    b.class(types::STRING)
        .method("String decodeBase64()", |_, a| {
            let bytes = decode_base64(a[0].as_str()?)?;
            Ok(Value::str(String::from_utf8_lossy(&bytes)))
        })
        .method("String encodeBase64()", |_, a| Ok(Value::str(BASE64.encode(bytes(&a[0])?))))
        .method("String sha1()", |_, a| Ok(Value::str(hex(&sha1::Sha1::digest(bytes(&a[0])?)))))
        .method("String sha256()", |_, a| Ok(Value::str(hex(&sha2::Sha256::digest(bytes(&a[0])?)))))
        .method("String sha512()", |_, a| Ok(Value::str(hex(&sha2::Sha512::digest(bytes(&a[0])?)))))
        .method("String[] splitOnToken(String)", |_, a| split_on(a[0].as_str()?, a[1].as_str()?, -1))
        .method("String[] splitOnToken(String, int)", |_, a| {
            split_on(a[0].as_str()?, a[1].as_str()?, a[2].to_i32())
        });
}
