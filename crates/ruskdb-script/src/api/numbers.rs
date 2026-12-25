//! `Math`, and the classes that wrap numbers, characters and booleans.

use std::sync::LazyLock;

use regex::Regex;

use super::string::{
    chars, code_point_at, code_point_before, code_points, offset_by_code_points, unit_index, units,
};
use super::string_builder::point_units;
use super::{Builder, big};
use crate::error::{Result, null_pointer, number_format, throw_bare};
use crate::ops::{convert, wrong_class};
use crate::text::{java_double, java_float};
use crate::types::{self, Base, ty};
use crate::value::{Value, compare_doubles, double_bits, hash_long};

pub(super) fn install(b: &mut Builder) {
    install_math(b);
    install_whole(b);
    install_wrapped(b);
    install_character(b);
    b.class(types::NUMBER)
        .method("byte byteValue()", |_, a| to_type(&a[0], Base::Byte))
        .method("double doubleValue()", |_, a| to_type(&a[0], Base::Double))
        .method("float floatValue()", |_, a| to_type(&a[0], Base::Float))
        .method("int intValue()", |_, a| to_type(&a[0], Base::Int))
        .method("long longValue()", |_, a| to_type(&a[0], Base::Long))
        .method("short shortValue()", |_, a| to_type(&a[0], Base::Short));
}

/// `longValue()` and its like, for all numbers.
fn to_type(value: &Value, to: Base) -> Result {
    if value.is_number() {
        return Ok(convert(to, value));
    }
    match (to, big::to_f64(value)) {
        (Base::Float | Base::Double, Some(number)) => Ok(convert(to, &Value::Double(number))),
        (_, Some(_)) => Ok(convert(to, &Value::Long(big::low_bits(value)))),
        _ => Err(wrong_class(value, ty::class(types::NUMBER))),
    }
}

// Math.

/// `Math.round`: halves go up, and what does not fit stops at the ends.
pub(crate) fn round(v: f64) -> i64 {
    let floor = v.floor();
    (if v - floor >= 0.5 { floor + 1.0 } else { floor }) as i64
}

fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if compare_doubles(a, b).is_ge() {
        a
    } else {
        b
    }
}

fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if compare_doubles(a, b).is_le() {
        a
    } else {
        b
    }
}

fn signum(v: f64) -> f64 {
    if v == 0.0 || v.is_nan() { v } else { v.signum() }
}

fn next_up(v: f64) -> f64 {
    v.next_up()
}

fn next_down(v: f64) -> f64 {
    v.next_down()
}

fn next_after(v: f64, towards: f64) -> f64 {
    match v.partial_cmp(&towards) {
        Some(std::cmp::Ordering::Less) => v.next_up(),
        Some(std::cmp::Ordering::Greater) => v.next_down(),
        Some(std::cmp::Ordering::Equal) => towards,
        None => f64::NAN,
    }
}

fn ulp(v: f64) -> f64 {
    let v = v.abs();
    if v.is_infinite() || v.is_nan() {
        v
    } else if v == f64::MAX {
        v - v.next_down()
    } else {
        v.next_up() - v
    }
}

/// `pow` as in Java, where 1 to the power of infinity is not a number.
pub(crate) fn pow(a: f64, b: f64) -> f64 {
    if b.is_nan() || a.abs() == 1.0 && b.is_infinite() { f64::NAN } else { a.powf(b) }
}

fn remainder(a: f64, b: f64) -> f64 {
    if a.is_infinite() || b == 0.0 || a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if b.is_infinite() {
        return a;
    }
    // Exact, as both steps are.
    let (size, step) = (a.abs(), b.abs());
    let mut rest = if step <= f64::MAX / 2.0 { size % (step + step) } else { size };
    let more =
        |rest: f64| if step < f64::MIN_POSITIVE * 2.0 { rest + rest > step } else { rest > step * 0.5 };
    let half =
        |rest: f64| if step < f64::MIN_POSITIVE * 2.0 { rest + rest >= step } else { rest >= step * 0.5 };
    if more(rest) {
        rest -= step;
        if half(rest) {
            rest -= step;
        }
    }
    if a.is_sign_negative() { -rest } else { rest }
}

fn scalb(v: f64, by: i32) -> f64 {
    let (mut v, mut by) = (v, by.clamp(-2200, 2200));
    while by.abs() > 1000 {
        let step = by.signum() * 1000;
        v *= 2f64.powi(step);
        by -= step;
    }
    v * 2f64.powi(by)
}

fn install_math(b: &mut Builder) {
    for class in [types::MATH, types::STRICT_MATH] {
        b.class(class)
            .f2("double IEEEremainder(double, double)", remainder)
            .f1("double abs(double)", f64::abs)
            .f1("double acos(double)", f64::acos)
            .f1("double asin(double)", f64::asin)
            .f1("double atan(double)", f64::atan)
            .f2("double atan2(double, double)", f64::atan2)
            .f1("double cbrt(double)", f64::cbrt)
            .f1("double ceil(double)", f64::ceil)
            .f2("double copySign(double, double)", f64::copysign)
            .f1("double cos(double)", f64::cos)
            .f1("double cosh(double)", f64::cosh)
            .f1("double exp(double)", f64::exp)
            .f1("double expm1(double)", f64::exp_m1)
            .f1("double floor(double)", f64::floor)
            .f2("double hypot(double, double)", f64::hypot)
            .f1("double log(double)", f64::ln)
            .f1("double log10(double)", f64::log10)
            .f1("double log1p(double)", f64::ln_1p)
            .f2("double max(double, double)", max)
            .f2("double min(double, double)", min)
            .f2("double nextAfter(double, double)", next_after)
            .f1("double nextDown(double)", next_down)
            .f1("double nextUp(double)", next_up)
            .f2("double pow(double, double)", pow)
            .fixed("double random()", |_, _| Ok(Value::Double(super::random::any())))
            .f1("double rint(double)", f64::round_ties_even)
            .fixed("double scalb(double, int)", |_, a| Ok(Value::Double(scalb(a[0].to_f64(), a[1].to_i32()))))
            .f1("double signum(double)", signum)
            .f1("double sin(double)", f64::sin)
            .f1("double sinh(double)", f64::sinh)
            .f1("double sqrt(double)", f64::sqrt)
            .f1("double tan(double)", f64::tan)
            .f1("double tanh(double)", f64::tanh)
            .f1("double toDegrees(double)", |v| v * (180.0 / std::f64::consts::PI))
            .f1("double toRadians(double)", |v| v * (std::f64::consts::PI / 180.0))
            .f1("double ulp(double)", ulp)
            .fixed("long round(double)", |_, a| Ok(Value::Long(round(a[0].to_f64()))))
            .constant("double E", || Value::Double(std::f64::consts::E))
            .constant("double PI", || Value::Double(std::f64::consts::PI));
    }
}

// Whole numbers.

fn wrong_number(text: &str, radix: u32) -> crate::error::Thrown {
    let under = if radix == 10 { String::new() } else { format!(" under radix {radix}") };
    number_format(format!("For input string: \"{text}\"{under}"))
}

/// Reads a whole number that has to be within bounds.
fn read(text: &Value, radix: i32, low: i64, high: i64) -> Result<i64> {
    if text.is_null() {
        return Err(number_format("Cannot parse null string"));
    }
    if radix < 2 {
        return Err(number_format(format!("radix {radix} less than Character.MIN_RADIX")));
    }
    if radix > 36 {
        return Err(number_format(format!("radix {radix} greater than Character.MAX_RADIX")));
    }
    let text = text.as_str()?;
    i64::from_str_radix(text, radix as u32)
        .ok()
        .filter(|v| (low..=high).contains(v))
        .ok_or_else(|| wrong_number(text, radix as u32))
}

/// The same for bytes and shorts, which say so when a number is too large.
fn read_small(text: &Value, radix: i32, low: i64, high: i64) -> Result<i64> {
    let value = read(text, radix, i32::MIN as i64, i32::MAX as i64)?;
    if (low..=high).contains(&value) {
        return Ok(value);
    }
    Err(number_format(format!("Value out of range. Value:\"{}\" Radix:{radix}", text.as_str()?)))
}

fn read_unsigned(text: &Value, radix: i32, high: u64, kind: &str) -> Result<u64> {
    if text.is_null() {
        return Err(number_format("Cannot parse null string"));
    }
    let digits = text.as_str()?;
    if digits.starts_with('-') {
        return Err(number_format(format!("Illegal leading minus sign on unsigned string {digits}.")));
    }
    if !(2..=36).contains(&radix) {
        return read(text, radix, 0, 0).map(|_| 0);
    }
    match u128::from_str_radix(digits, radix as u32) {
        Ok(value) if value <= high as u128 => Ok(value as u64),
        Ok(_) => Err(number_format(format!("String value {digits} exceeds range of unsigned {kind}."))),
        Err(_) => Err(wrong_number(digits, radix as u32)),
    }
}

/// `0x1f`, `#1f`, `017` or `15`.
fn decode(text: &Value, low: i64, high: i64) -> Result<i64> {
    let text = text.as_str()?;
    if text.is_empty() {
        return Err(number_format("Zero length string"));
    }
    let (sign, rest) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.strip_prefix('+').unwrap_or(text)),
    };
    let hex = ["0x", "0X", "#"].iter().find_map(|prefix| rest.strip_prefix(prefix));
    let (digits, radix) = match hex {
        Some(digits) => (digits, 16),
        None if rest.len() > 1 && rest.starts_with('0') => (&rest[1..], 8),
        None => (rest, 10),
    };
    if digits.starts_with(['-', '+']) {
        return Err(number_format("Sign character in wrong position"));
    }
    i64::from_str_radix(&format!("{sign}{digits}"), radix)
        .ok()
        .filter(|v| (low..=high).contains(v))
        .ok_or_else(|| wrong_number(digits, radix))
}

/// Digits of a number in any base. Java falls back to 10 for unknown ones.
pub(crate) fn in_radix(value: i128, radix: i32) -> String {
    let radix = if (2..=36).contains(&radix) { radix as u128 } else { 10 };
    let mut rest = value.unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((rest % radix) as u32, radix as u32).unwrap_or('0'));
        rest /= radix;
        if rest == 0 {
            break;
        }
    }
    if value < 0 {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

fn int(v: i32) -> Result {
    Ok(Value::Int(v))
}

fn long(v: i64) -> Result {
    Ok(Value::Long(v))
}

fn text(v: String) -> Result {
    Ok(Value::str(v))
}

fn order(v: std::cmp::Ordering) -> Result {
    Ok(Value::Int(v as i32))
}

fn divisor(zero: bool) -> Result<()> {
    if zero { Err(crate::error::arithmetic("/ by zero")) } else { Ok(()) }
}

/// What `Integer` and `Long` have in common.
macro_rules! whole_class {
    ($b:ident, $class:ident, $name:literal, $ty:literal, $rust:ident, $unsigned:ident, $value:ident, $suffix:literal) => {
        $b.class(types::$class)
            .fixed(concat!($name, " decode(String)"), |_, a| {
                Ok(Value::$value(decode(&a[0], $rust::MIN as i64, $rust::MAX as i64)? as $rust))
            })
            .fixed(concat!($name, " valueOf(String, int)"), |_, a| {
                let value = read(&a[0], a[1].to_i32(), $rust::MIN as i64, $rust::MAX as i64)?;
                Ok(Value::$value(value as $rust))
            })
            .fixed(concat!($name, " valueOf(", $ty, ")"), |_, a| Ok(a[0].clone()))
            .fixed(concat!("String toBinaryString(", $ty, ")"), |_, a| {
                text(format!("{:b}", a[0].to_i64() as $rust))
            })
            .fixed(concat!("String toHexString(", $ty, ")"), |_, a| {
                text(format!("{:x}", a[0].to_i64() as $rust))
            })
            .fixed(concat!("String toOctalString(", $ty, ")"), |_, a| {
                text(format!("{:o}", a[0].to_i64() as $rust))
            })
            .fixed(concat!("String toString(", $ty, ")"), |_, a| text(a[0].to_i64().to_string()))
            .fixed(concat!("String toString(", $ty, ", int)"), |_, a| {
                text(in_radix(a[0].to_i64() as i128, a[1].to_i32()))
            })
            .fixed(concat!("String toUnsignedString(", $ty, ")"), |_, a| {
                text((a[0].to_i64() as $unsigned).to_string())
            })
            .fixed(concat!("String toUnsignedString(", $ty, ", int)"), |_, a| {
                text(in_radix((a[0].to_i64() as $unsigned) as i128, a[1].to_i32()))
            })
            .fixed(concat!("int bitCount(", $ty, ")"), |_, a| {
                int((a[0].to_i64() as $rust).count_ones() as i32)
            })
            .fixed(concat!("int compare(", $ty, ", ", $ty, ")"), |_, a| {
                order(a[0].to_i64().cmp(&a[1].to_i64()))
            })
            .fixed(concat!("int compareUnsigned(", $ty, ", ", $ty, ")"), |_, a| {
                order((a[0].to_i64() as $unsigned).cmp(&(a[1].to_i64() as $unsigned)))
            })
            .fixed(concat!($ty, " divideUnsigned(", $ty, ", ", $ty, ")"), |_, a| {
                let by = a[1].to_i64() as $unsigned;
                divisor(by == 0)?;
                Ok(Value::$value((a[0].to_i64() as $unsigned / by) as $rust))
            })
            .fixed(concat!($ty, " remainderUnsigned(", $ty, ", ", $ty, ")"), |_, a| {
                let by = a[1].to_i64() as $unsigned;
                divisor(by == 0)?;
                Ok(Value::$value((a[0].to_i64() as $unsigned % by) as $rust))
            })
            .fixed(concat!("int hashCode(", $ty, ")"), |_, a| int(a[0].hash_code()))
            .fixed(concat!($ty, " highestOneBit(", $ty, ")"), |_, a| {
                let v = a[0].to_i64() as $unsigned;
                Ok(Value::$value(if v == 0 { 0 } else { (1 as $unsigned) << v.ilog2() } as $rust))
            })
            .fixed(concat!($ty, " lowestOneBit(", $ty, ")"), |_, a| {
                let v = a[0].to_i64() as $rust;
                Ok(Value::$value(v & v.wrapping_neg()))
            })
            .fixed(concat!($ty, " max(", $ty, ", ", $ty, ")"), |_, a| {
                Ok(Value::$value(a[0].to_i64().max(a[1].to_i64()) as $rust))
            })
            .fixed(concat!($ty, " min(", $ty, ", ", $ty, ")"), |_, a| {
                Ok(Value::$value(a[0].to_i64().min(a[1].to_i64()) as $rust))
            })
            .fixed(concat!("int numberOfLeadingZeros(", $ty, ")"), |_, a| {
                int((a[0].to_i64() as $rust).leading_zeros() as i32)
            })
            .fixed(concat!("int numberOfTrailingZeros(", $ty, ")"), |_, a| {
                int((a[0].to_i64() as $rust).trailing_zeros() as i32)
            })
            .fixed(concat!($ty, " parse", $suffix, "(String)"), |_, a| {
                Ok(Value::$value(read(&a[0], 10, $rust::MIN as i64, $rust::MAX as i64)? as $rust))
            })
            .fixed(concat!($ty, " parse", $suffix, "(String, int)"), |_, a| {
                let value = read(&a[0], a[1].to_i32(), $rust::MIN as i64, $rust::MAX as i64)?;
                Ok(Value::$value(value as $rust))
            })
            .fixed(concat!($ty, " parseUnsigned", $suffix, "(String)"), |_, a| {
                Ok(Value::$value(read_unsigned(&a[0], 10, $unsigned::MAX as u64, $ty)? as $rust))
            })
            .fixed(concat!($ty, " parseUnsigned", $suffix, "(String, int)"), |_, a| {
                let value = read_unsigned(&a[0], a[1].to_i32(), $unsigned::MAX as u64, $ty)?;
                Ok(Value::$value(value as $rust))
            })
            .fixed(concat!($ty, " reverse(", $ty, ")"), |_, a| {
                Ok(Value::$value((a[0].to_i64() as $rust).reverse_bits()))
            })
            .fixed(concat!($ty, " reverseBytes(", $ty, ")"), |_, a| {
                Ok(Value::$value((a[0].to_i64() as $rust).swap_bytes()))
            })
            .fixed(concat!($ty, " rotateLeft(", $ty, ", int)"), |_, a| {
                Ok(Value::$value((a[0].to_i64() as $rust).rotate_left(a[1].to_i32() as u32 % $rust::BITS)))
            })
            .fixed(concat!($ty, " rotateRight(", $ty, ", int)"), |_, a| {
                Ok(Value::$value((a[0].to_i64() as $rust).rotate_right(a[1].to_i32() as u32 % $rust::BITS)))
            })
            .fixed(concat!("int signum(", $ty, ")"), |_, a| int(a[0].to_i64().signum() as i32))
            .method(concat!("int compareTo(", $name, ")"), compare_to)
            .constant("int BYTES", || Value::Int(size_of::<$rust>() as i32))
            .constant("int SIZE", || Value::Int($rust::BITS as i32))
            .constant(concat!($ty, " MAX_VALUE"), || Value::$value($rust::MAX))
            .constant(concat!($ty, " MIN_VALUE"), || Value::$value($rust::MIN));
    };
}

/// The same for `Byte` and `Short`, which have less.
macro_rules! small_class {
    ($b:ident, $class:ident, $name:literal, $ty:literal, $rust:ident, $unsigned:ident, $value:ident) => {
        $b.class(types::$class)
            .fixed(concat!($name, " decode(String)"), |_, a| {
                let value = decode(&a[0], i32::MIN as i64, i32::MAX as i64)?;
                match $rust::try_from(value) {
                    Ok(value) => Ok(Value::$value(value)),
                    Err(_) => Err(number_format(format!(
                        "Value {value} out of range from input {}",
                        a[0].as_str()?
                    ))),
                }
            })
            .fixed(concat!($name, " valueOf(String, int)"), |_, a| {
                let value = read_small(&a[0], a[1].to_i32(), $rust::MIN as i64, $rust::MAX as i64)?;
                Ok(Value::$value(value as $rust))
            })
            .fixed(concat!($name, " valueOf(", $ty, ")"), |_, a| Ok(a[0].clone()))
            .fixed(concat!("String toString(", $ty, ")"), |_, a| text(a[0].to_i64().to_string()))
            .fixed(concat!($ty, " parse", $name, "(String)"), |_, a| {
                Ok(Value::$value(read_small(&a[0], 10, $rust::MIN as i64, $rust::MAX as i64)? as $rust))
            })
            .fixed(concat!($ty, " parse", $name, "(String, int)"), |_, a| {
                let value = read_small(&a[0], a[1].to_i32(), $rust::MIN as i64, $rust::MAX as i64)?;
                Ok(Value::$value(value as $rust))
            })
            .fixed(concat!("int compare(", $ty, ", ", $ty, ")"), |_, a| int(a[0].to_i32() - a[1].to_i32()))
            .fixed(concat!("int hashCode(", $ty, ")"), |_, a| int(a[0].to_i32()))
            .fixed(concat!("int toUnsignedInt(", $ty, ")"), |_, a| int((a[0].to_i64() as $unsigned) as i32))
            .fixed(concat!("long toUnsignedLong(", $ty, ")"), |_, a| {
                long((a[0].to_i64() as $unsigned) as i64)
            })
            .method(concat!("int compareTo(", $name, ")"), |_, a| match a[1].is_null() {
                true => compare_to_null(),
                false => int(a[0].to_i32() - a[1].to_i32()),
            })
            .constant("int BYTES", || Value::Int(size_of::<$rust>() as i32))
            .constant("int SIZE", || Value::Int($rust::BITS as i32))
            .constant(concat!($ty, " MAX_VALUE"), || Value::$value($rust::MAX))
            .constant(concat!($ty, " MIN_VALUE"), || Value::$value($rust::MIN));
    };
}

fn compare_to(_: &mut crate::vm::Vm, a: &[Value]) -> Result {
    order(a[0].compare(&a[1])?)
}

fn compare_to_null() -> Result {
    Err(null_pointer("Cannot read a number because it is null"))
}

fn install_whole(b: &mut Builder) {
    whole_class!(b, INTEGER, "Integer", "int", i32, u32, Int, "Int");
    whole_class!(b, LONG, "Long", "long", i64, u64, Long, "Long");
    b.class(types::INTEGER).fixed("long toUnsignedLong(int)", |_, a| long(a[0].to_i32() as u32 as i64));
    b.class(types::LONG)
        .fixed("long sum(long, long)", |_, a| long(a[0].to_i64().wrapping_add(a[1].to_i64())));
    small_class!(b, BYTE, "Byte", "byte", i8, u8, Byte);
    small_class!(b, SHORT, "Short", "short", i16, u16, Short);
    b.class(types::SHORT)
        .fixed("short reverseBytes(short)", |_, a| Ok(Value::Short((a[0].to_i64() as i16).swap_bytes())));
}

// Fractions and booleans.

/// `Double.parseDouble`, which knows more forms than Rust does.
pub(crate) fn read_double(value: &Value) -> Result<f64> {
    if value.is_null() {
        return Err(null_pointer("Cannot invoke \"String.trim()\" because \"in\" is null"));
    }
    let text = value.as_str()?.trim_matches(|c| c <= ' ');
    if text.is_empty() {
        return Err(number_format("empty String"));
    }
    let bare = text.trim_start_matches(['+', '-']);
    let sign = if text.starts_with('-') { -1.0 } else { 1.0 };
    let digits = bare.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(bare);
    let found = match bare {
        _ if text.len() - bare.len() > 1 => None,
        "NaN" => Some(f64::NAN),
        "Infinity" => Some(f64::INFINITY),
        _ if bare.starts_with("0x") || bare.starts_with("0X") => read_hex(&digits[2..]),
        // Rust reads `inf` and the like as well.
        _ if digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') => digits.parse().ok(),
        _ => None,
    };
    found
        .map(|v| sign * v)
        .ok_or_else(|| wrong_number(value.as_str().unwrap_or_default().trim_matches(|c| c <= ' '), 10))
}

/// `1.8p3` with hexadecimal digits before the `p`.
fn read_hex(text: &str) -> Option<f64> {
    let (digits, exponent) = text.split_once(['p', 'P'])?;
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let digits = format!("{whole}{fraction}");
    // More than fits exactly is refused.
    let value = u64::from_str_radix(&digits, 16).ok().filter(|_| digits.len() <= 13)?;
    let exponent: i32 = exponent.parse().ok()?;
    Some(scalb(value as f64, exponent.checked_sub(4 * fraction.len() as i32)?))
}

/// `Double.toHexString`.
pub(crate) fn hex_double(v: f64) -> String {
    if !v.is_finite() {
        return java_double(v);
    }
    let sign = if v.is_sign_negative() { "-" } else { "" };
    let bits = v.to_bits();
    let (exponent, mantissa) = ((bits >> 52 & 0x7ff) as i32, bits & ((1 << 52) - 1));
    let digits = format!("{mantissa:013x}");
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    match exponent {
        0 if mantissa == 0 => format!("{sign}0x0.0p0"),
        0 => format!("{sign}0x0.{digits}p-1022"),
        _ => format!("{sign}0x1.{digits}p{}", exponent - 1023),
    }
}

fn install_wrapped(b: &mut Builder) {
    b.class(types::DOUBLE)
        .fixed("Double valueOf(double)", |_, a| Ok(a[0].clone()))
        .fixed("String toHexString(double)", |_, a| text(hex_double(a[0].to_f64())))
        .fixed("String toString(double)", |_, a| text(java_double(a[0].to_f64())))
        .fixed("boolean isFinite(double)", |_, a| Ok(Value::Bool(a[0].to_f64().is_finite())))
        .fixed("boolean isInfinite(double)", |_, a| Ok(Value::Bool(a[0].to_f64().is_infinite())))
        .fixed("boolean isNaN(double)", |_, a| Ok(Value::Bool(a[0].to_f64().is_nan())))
        .fixed("double longBitsToDouble(long)", |_, a| {
            Ok(Value::Double(f64::from_bits(a[0].to_i64() as u64)))
        })
        .f2("double max(double, double)", max)
        .f2("double min(double, double)", min)
        .fixed("double parseDouble(String)", |_, a| read_double(&a[0]).map(Value::Double))
        .f2("double sum(double, double)", |a, b| a + b)
        .fixed("int compare(double, double)", |_, a| order(compare_doubles(a[0].to_f64(), a[1].to_f64())))
        .fixed("int hashCode(double)", |_, a| int(hash_long(double_bits(a[0].to_f64()) as i64)))
        .fixed("long doubleToLongBits(double)", |_, a| long(double_bits(a[0].to_f64()) as i64))
        .fixed("long doubleToRawLongBits(double)", |_, a| long(a[0].to_f64().to_bits() as i64))
        .method("int compareTo(Double)", compare_to)
        .method("boolean isInfinite()", |_, a| Ok(Value::Bool(a[0].to_f64().is_infinite())))
        .method("boolean isNaN()", |_, a| Ok(Value::Bool(a[0].to_f64().is_nan())))
        .constant("int BYTES", || Value::Int(8))
        .constant("int SIZE", || Value::Int(64))
        .constant("int MAX_EXPONENT", || Value::Int(1023))
        .constant("int MIN_EXPONENT", || Value::Int(-1022))
        .constant("double MAX_VALUE", || Value::Double(f64::MAX))
        .constant("double MIN_VALUE", || Value::Double(f64::from_bits(1)))
        .constant("double MIN_NORMAL", || Value::Double(f64::MIN_POSITIVE))
        .constant("double NEGATIVE_INFINITY", || Value::Double(f64::NEG_INFINITY))
        .constant("double POSITIVE_INFINITY", || Value::Double(f64::INFINITY))
        .constant("double NaN", || Value::Double(f64::NAN));
    b.class(types::FLOAT)
        .fixed("Float valueOf(float)", |_, a| Ok(a[0].clone()))
        .fixed("String toHexString(float)", |_, a| text(hex_double(a[0].to_f64())))
        .fixed("String toString(float)", |_, a| text(java_float(a[0].to_f64() as f32)))
        .fixed("boolean isFinite(float)", |_, a| Ok(Value::Bool(a[0].to_f64().is_finite())))
        .fixed("boolean isInfinite(float)", |_, a| Ok(Value::Bool(a[0].to_f64().is_infinite())))
        .fixed("boolean isNaN(float)", |_, a| Ok(Value::Bool(a[0].to_f64().is_nan())))
        .fixed("float intBitsToFloat(int)", |_, a| Ok(Value::Float(f32::from_bits(a[0].to_i32() as u32))))
        .fixed("float max(float, float)", |_, a| Ok(Value::Float(max(a[0].to_f64(), a[1].to_f64()) as f32)))
        .fixed("float min(float, float)", |_, a| Ok(Value::Float(min(a[0].to_f64(), a[1].to_f64()) as f32)))
        .fixed("float parseFloat(String)", |_, a| {
            // Read at once where possible, as rounding twice may differ.
            let wide = read_double(&a[0])?;
            Ok(Value::Float(a[0].as_str()?.trim().parse::<f32>().unwrap_or(wide as f32)))
        })
        .fixed("float sum(float, float)", |_, a| {
            Ok(Value::Float(a[0].to_f64() as f32 + a[1].to_f64() as f32))
        })
        .fixed("int compare(float, float)", |_, a| order(compare_doubles(a[0].to_f64(), a[1].to_f64())))
        .fixed("int floatToIntBits(float)", |_, a| int(a[0].hash_code()))
        .fixed("int floatToRawIntBits(float)", |_, a| int((a[0].to_f64() as f32).to_bits() as i32))
        .fixed("int hashCode(float)", |_, a| int(a[0].hash_code()))
        .method("int compareTo(Float)", compare_to)
        .method("boolean isInfinite()", |_, a| Ok(Value::Bool(a[0].to_f64().is_infinite())))
        .method("boolean isNaN()", |_, a| Ok(Value::Bool(a[0].to_f64().is_nan())))
        .constant("int BYTES", || Value::Int(4))
        .constant("int SIZE", || Value::Int(32))
        .constant("int MAX_EXPONENT", || Value::Int(127))
        .constant("int MIN_EXPONENT", || Value::Int(-126))
        .constant("float MAX_VALUE", || Value::Float(f32::MAX))
        .constant("float MIN_VALUE", || Value::Float(f32::from_bits(1)))
        .constant("float MIN_NORMAL", || Value::Float(f32::MIN_POSITIVE))
        .constant("float NEGATIVE_INFINITY", || Value::Float(f32::NEG_INFINITY))
        .constant("float POSITIVE_INFINITY", || Value::Float(f32::INFINITY))
        .constant("float NaN", || Value::Float(f32::NAN));
    b.class(types::BOOLEAN)
        .fixed("Boolean valueOf(boolean)", |_, a| Ok(a[0].clone()))
        .fixed("String toString(boolean)", |_, a| a[0].to_text().map(Value::str))
        .fixed("boolean logicalAnd(boolean, boolean)", |_, a| Ok(Value::Bool(a[0].truth() & a[1].truth())))
        .fixed("boolean logicalOr(boolean, boolean)", |_, a| Ok(Value::Bool(a[0].truth() | a[1].truth())))
        .fixed("boolean logicalXor(boolean, boolean)", |_, a| Ok(Value::Bool(a[0].truth() ^ a[1].truth())))
        .fixed("boolean parseBoolean(String)", |_, a| {
            Ok(Value::Bool(a[0].as_str().is_ok_and(|text| text.eq_ignore_ascii_case("true"))))
        })
        .fixed("int compare(boolean, boolean)", |_, a| order(a[0].truth().cmp(&a[1].truth())))
        .fixed("int hashCode(boolean)", |_, a| int(a[0].hash_code()))
        .method("boolean booleanValue()", |_, a| Ok(a[0].clone()))
        .method("int compareTo(Boolean)", compare_to)
        .constant("Boolean FALSE", || Value::Bool(false))
        .constant("Boolean TRUE", || Value::Bool(true));
}

// Characters.

/// Whether a code point is in a class of characters. Halves of surrogate
/// pairs are in none.
fn is(point: &Value, class: &Regex) -> Result {
    let c = u32::try_from(point.to_i32()).ok().and_then(char::from_u32);
    Ok(Value::Bool(c.is_some_and(|c| class.is_match(c.encode_utf8(&mut [0; 4])))))
}

macro_rules! character_classes {
    ($($name:ident $pattern:literal;)*) => {
        // The patterns are fixed, and a test uses each of them.
        $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("a valid pattern"));)*
    };
}

character_classes! {
    ALPHABETIC r"\p{Alphabetic}";
    ASSIGNED r"\P{Cn}";
    DIGIT r"\p{Nd}";
    IDEOGRAPHIC r"\p{Ideographic}";
    IDENTIFIER_START r"[\p{L}\p{Nl}\p{Sc}\p{Pc}]";
    IDENTIFIER_PART r"[\p{L}\p{Nl}\p{Sc}\p{Pc}\p{Nd}\p{Mc}\p{Mn}\p{Cf}\x00-\x08\x0E-\x1B\x7F-\x{9F}]";
    IDENTIFIER_IGNORABLE r"[\p{Cf}\x00-\x08\x0E-\x1B\x7F-\x{9F}]";
    UNICODE_START r"\p{ID_Start}";
    UNICODE_PART r"[\p{ID_Continue}\p{Cf}\x00-\x08\x0E-\x1B\x7F-\x{9F}]";
    LETTER r"\p{L}";
    LETTER_OR_DIGIT r"[\p{L}\p{Nd}]";
    LOWER r"\p{Lowercase}";
    UPPER r"\p{Uppercase}";
    TITLE r"\p{Lt}";
    SPACE_CHAR r"[\p{Zs}\p{Zl}\p{Zp}]";
    WHITESPACE r"[[[\p{Zs}\p{Zl}\p{Zp}]--[\x{A0}\x{2007}\x{202F}]]\t-\r\x1C-\x1F]";
}

/// Changes the case of one unit, if the result is one unit, too.
fn change_case(unit: &Value, change: fn(char) -> Option<char>) -> Result {
    let own = unit.to_i32() as u16;
    let changed = char::from_u32(own as u32).and_then(change).and_then(|c| u16::try_from(c as u32).ok());
    Ok(Value::Char(changed.unwrap_or(own)))
}

fn single(mut chars: impl Iterator<Item = char>) -> Option<char> {
    chars.next().filter(|_| chars.next().is_none())
}

/// The value of a digit of any script, as blocks of ten digits begin at zero.
fn decimal(point: i32) -> Option<i32> {
    let c = u32::try_from(point).ok().and_then(char::from_u32)?;
    if c.is_ascii_digit() {
        return Some(c as i32 - '0' as i32);
    }
    let digit =
        |point: u32| char::from_u32(point).is_some_and(|c| DIGIT.is_match(c.encode_utf8(&mut [0; 4])));
    if !digit(c as u32) {
        return None;
    }
    let before = (1..50).take_while(|back| digit(c as u32 - back)).count();
    Some(before as i32 % 10)
}

fn digit_value(point: i32) -> Option<i32> {
    decimal(point).or_else(|| {
        let c = u32::try_from(point).ok().and_then(char::from_u32)?;
        // Full width letters count as well.
        let c = match c {
            '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}' => char::from_u32(c as u32 - 0xFEE0)?,
            c => c,
        };
        c.is_ascii_alphabetic().then(|| c.to_ascii_lowercase() as i32 - 'a' as i32 + 10)
    })
}

fn array_units(value: &Value, a: &Value) -> Result<Vec<u16>> {
    let all: Vec<u16> =
        super::string::array(value)?.with(|items| items.iter().map(|c| c.to_i32() as u16).collect());
    let limit = usize::try_from(a.to_i32()).unwrap_or(0).min(all.len());
    Ok(all[..limit].to_vec())
}

fn install_character(b: &mut Builder) {
    b.class(types::CHARACTER)
        .fixed("Character valueOf(char)", |_, a| Ok(a[0].clone()))
        .fixed("String toString(char)", |_, a| a[0].to_text().map(Value::str))
        .fixed("boolean isAlphabetic(int)", |_, a| is(&a[0], &ALPHABETIC))
        .fixed("boolean isBmpCodePoint(int)", |_, a| Ok(Value::Bool((0..0x10000).contains(&a[0].to_i32()))))
        .fixed("boolean isDefined(int)", |_, a| is(&a[0], &ASSIGNED))
        .fixed("boolean isDigit(int)", |_, a| is(&a[0], &DIGIT))
        .fixed("boolean isHighSurrogate(char)", |_, a| {
            Ok(Value::Bool((0xD800..0xDC00).contains(&a[0].to_i32())))
        })
        .fixed("boolean isISOControl(int)", |_, a| {
            let point = a[0].to_i32();
            Ok(Value::Bool((0..0x20).contains(&point) || (0x7F..0xA0).contains(&point)))
        })
        .fixed("boolean isIdentifierIgnorable(int)", |_, a| is(&a[0], &IDENTIFIER_IGNORABLE))
        .fixed("boolean isIdeographic(int)", |_, a| is(&a[0], &IDEOGRAPHIC))
        .fixed("boolean isJavaIdentifierPart(int)", |_, a| is(&a[0], &IDENTIFIER_PART))
        .fixed("boolean isJavaIdentifierStart(int)", |_, a| is(&a[0], &IDENTIFIER_START))
        .fixed("boolean isLetter(int)", |_, a| is(&a[0], &LETTER))
        .fixed("boolean isLetterOrDigit(int)", |_, a| is(&a[0], &LETTER_OR_DIGIT))
        .fixed("boolean isLowerCase(int)", |_, a| is(&a[0], &LOWER))
        .fixed("boolean isSpaceChar(int)", |_, a| is(&a[0], &SPACE_CHAR))
        .fixed("boolean isSupplementaryCodePoint(int)", |_, a| {
            Ok(Value::Bool((0x10000..0x110000).contains(&a[0].to_i32())))
        })
        .fixed("boolean isSurrogate(char)", |_, a| Ok(Value::Bool((0xD800..0xE000).contains(&a[0].to_i32()))))
        .fixed("boolean isSurrogatePair(char, char)", |_, a| {
            Ok(Value::Bool(
                (0xD800..0xDC00).contains(&a[0].to_i32()) && (0xDC00..0xE000).contains(&a[1].to_i32()),
            ))
        })
        .fixed("boolean isTitleCase(int)", |_, a| is(&a[0], &TITLE))
        .fixed("boolean isUnicodeIdentifierPart(int)", |_, a| is(&a[0], &UNICODE_PART))
        .fixed("boolean isUnicodeIdentifierStart(int)", |_, a| is(&a[0], &UNICODE_START))
        .fixed("boolean isUpperCase(int)", |_, a| is(&a[0], &UPPER))
        .fixed("boolean isValidCodePoint(int)", |_, a| {
            Ok(Value::Bool((0..0x110000).contains(&a[0].to_i32())))
        })
        .fixed("boolean isWhitespace(int)", |_, a| is(&a[0], &WHITESPACE))
        .fixed("char forDigit(int, int)", |_, a| {
            let radix = u32::try_from(a[1].to_i32()).ok().filter(|r| (2..=36).contains(r));
            let digit = radix.and_then(|r| char::from_digit(u32::try_from(a[0].to_i32()).ok()?, r));
            Ok(Value::Char(digit.map_or(0, |c| c as u16)))
        })
        .fixed("char highSurrogate(int)", |_, a| {
            Ok(Value::Char(((a[0].to_i32() >> 10) + 0xD800 - (0x10000 >> 10)) as u16))
        })
        .fixed("char lowSurrogate(int)", |_, a| Ok(Value::Char(((a[0].to_i32() & 0x3FF) + 0xDC00) as u16)))
        .fixed("char reverseBytes(char)", |_, a| Ok(Value::Char((a[0].to_i32() as u16).swap_bytes())))
        .fixed("char toLowerCase(char)", |_, a| change_case(&a[0], |c| single(c.to_lowercase())))
        .fixed("char toTitleCase(char)", |_, a| change_case(&a[0], |c| single(c.to_uppercase())))
        .fixed("char toUpperCase(char)", |_, a| change_case(&a[0], |c| single(c.to_uppercase())))
        .fixed("char[] toChars(int)", |_, a| {
            Ok(Value::array(ty::CHAR, point_units(a[0].to_i32())?.into_iter().map(Value::Char).collect()))
        })
        .fixed("int toChars(int, char[], int)", |_, a| {
            let units = point_units(a[0].to_i32())?;
            let (into, at) = (super::string::array(&a[1])?, a[2].to_i32());
            if at < 0 || at as usize + units.len() > into.len() {
                return Err(throw_bare(types::ARRAY_INDEX));
            }
            for (i, unit) in units.iter().enumerate() {
                into.set(at as usize + i, Value::Char(*unit));
            }
            int(units.len() as i32)
        })
        .fixed("int charCount(int)", |_, a| int(if a[0].to_i32() >= 0x10000 { 2 } else { 1 }))
        .fixed("int codePointAt(CharSequence, int)", |_, a| {
            let units = units(&*chars(&a[0])?);
            let at = unit_index(&a[1], units.len())?;
            int(code_point_at(&units, at))
        })
        .fixed("int codePointAt(char[], int, int)", |_, a| {
            let units = array_units(&a[0], &a[2])?;
            let at = unit_index(&a[1], units.len()).map_err(|_| throw_bare(types::INDEX_OUT_OF_BOUNDS))?;
            int(code_point_at(&units, at))
        })
        .fixed("int codePointBefore(CharSequence, int)", |_, a| {
            let units = units(&*chars(&a[0])?);
            let at = unit_index(&Value::Int(a[1].to_i32().wrapping_sub(1)), units.len())?;
            int(code_point_before(&units, at + 1))
        })
        .fixed("int codePointCount(CharSequence, int, int)", |_, a| {
            let units = units(&*chars(&a[0])?);
            let (from, to) = super::string::unit_range(a[1].to_i32(), a[2].to_i32(), units.len())
                .map_err(|_| throw_bare(types::INDEX_OUT_OF_BOUNDS))?;
            int(code_points(&units[from..to]) as i32)
        })
        .fixed("int compare(char, char)", |_, a| int(a[0].to_i32() - a[1].to_i32()))
        .fixed("int digit(int, int)", |_, a| {
            let radix = a[1].to_i32();
            let value = digit_value(a[0].to_i32()).filter(|v| (2..=36).contains(&radix) && *v < radix);
            int(value.unwrap_or(-1))
        })
        .fixed("int getNumericValue(int)", |_, a| int(digit_value(a[0].to_i32()).unwrap_or(-1)))
        .fixed("int hashCode(char)", |_, a| int(a[0].to_i32()))
        .fixed("int offsetByCodePoints(CharSequence, int, int)", |_, a| {
            int(offset_by_code_points(&units(&*chars(&a[0])?), a[1].to_i32(), a[2].to_i32())?)
        })
        .fixed("int toCodePoint(char, char)", |_, a| {
            int(((a[0].to_i32() - 0xD800) << 10) + (a[1].to_i32() - 0xDC00) + 0x10000)
        })
        .method("char charValue()", |_, a| Ok(a[0].clone()))
        .method("int compareTo(Character)", |_, a| {
            if a[1].is_null() { compare_to_null() } else { int(a[0].to_i32() - a[1].to_i32()) }
        })
        .constant("int BYTES", || Value::Int(2))
        .constant("int SIZE", || Value::Int(16))
        .constant("int MAX_CODE_POINT", || Value::Int(0x10FFFF))
        .constant("int MIN_CODE_POINT", || Value::Int(0))
        .constant("int MIN_SUPPLEMENTARY_CODE_POINT", || Value::Int(0x10000))
        .constant("int MAX_RADIX", || Value::Int(36))
        .constant("int MIN_RADIX", || Value::Int(2))
        .constant("char MAX_VALUE", || Value::Char(0xFFFF))
        .constant("char MIN_VALUE", || Value::Char(0))
        .constant("char MAX_HIGH_SURROGATE", || Value::Char(0xDBFF))
        .constant("char MIN_HIGH_SURROGATE", || Value::Char(0xD800))
        .constant("char MAX_LOW_SURROGATE", || Value::Char(0xDFFF))
        .constant("char MIN_LOW_SURROGATE", || Value::Char(0xDC00))
        .constant("char MAX_SURROGATE", || Value::Char(0xDFFF))
        .constant("char MIN_SURROGATE", || Value::Char(0xD800));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_classes_compile() {
        for class in [
            &ALPHABETIC,
            &ASSIGNED,
            &DIGIT,
            &IDEOGRAPHIC,
            &IDENTIFIER_START,
            &IDENTIFIER_PART,
            &IDENTIFIER_IGNORABLE,
            &UNICODE_START,
            &UNICODE_PART,
            &LETTER,
            &LETTER_OR_DIGIT,
            &LOWER,
            &UPPER,
            &TITLE,
            &SPACE_CHAR,
            &WHITESPACE,
        ] {
            assert!(!class.is_match(""));
        }
        assert!(is(&Value::Int(9), &WHITESPACE).unwrap().truth());
        assert!(!is(&Value::Int(0xA0), &WHITESPACE).unwrap().truth());
    }

    #[test]
    fn remainders_round_to_even() {
        assert_eq!(remainder(5.0, 3.0), -1.0);
        assert_eq!(remainder(3.0, 2.0), -1.0);
        assert_eq!(remainder(1.0, 2.0), 1.0);
    }

    #[test]
    fn digits_of_other_scripts_count() {
        assert_eq!(decimal('٣' as i32), Some(3));
        assert_eq!(digit_value('f' as i32), Some(15));
        assert_eq!(digit_value('-' as i32), None);
    }
}
