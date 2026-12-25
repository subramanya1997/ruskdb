//! `String.format`.

use crate::error::{Result, null_pointer, throw};
use crate::meter;
use crate::text::{Out, java_double};
use crate::time::Temporal;
use crate::time::calendar::Instant;
use crate::time::format::Formatter;
use crate::time::zone::Zone;
use crate::types;
use crate::value::Value;

use super::big;
use super::misc::Locale;
use super::numbers::hex_double;
use super::string::from_units;

/// One `%...`, taken apart.
struct Spec<'a> {
    text: &'a str,
    flags: &'a str,
    width: Option<usize>,
    precision: Option<usize>,
    /// The letter after `t`, for dates.
    part: Option<char>,
    conversion: char,
}

/// Which argument a `%...` is about.
enum Which {
    Next,
    Last,
    At(usize),
}

pub(crate) fn format(locale: &Value, pattern: &Value, args: &[Value]) -> Result {
    let pattern = pattern.as_str().map_err(|_| null_pointer("the format of a string is null"))?;
    let locale = locale.as_obj::<Locale>();
    let mut out = Out::new();
    let (mut rest, mut next, mut last) = (pattern, 0, None);
    while let Some(at) = rest.find('%') {
        out.push(&rest[..at])?;
        let (which, spec) = read(&rest[at..])?;
        rest = &rest[at + spec.text.len()..];
        match spec.conversion {
            'n' => {
                out.push("\n")?;
                continue;
            }
            '%' => {
                pad(&spec, "%", &mut out)?;
                continue;
            }
            _ => {}
        }
        let place = match which {
            Which::At(place) => Some(place),
            Which::Last => last,
            Which::Next => {
                next += 1;
                Some(next - 1)
            }
        };
        last = place;
        let Some(value) = place.and_then(|at| args.get(at)) else {
            return Err(throw(types::MISSING_FORMAT_ARGUMENT, format!("Format specifier '{}'", spec.text)));
        };
        let text = convert(&spec, value, locale)?;
        let upper = spec.conversion.is_ascii_uppercase();
        pad(&spec, &if upper { text.to_uppercase() } else { text }, &mut out)?;
        meter::work(1);
        meter::check(None)?;
    }
    out.push(rest)?;
    Ok(Value::str(out.finish()))
}

fn unknown(conversion: char) -> crate::error::Thrown {
    throw(types::UNKNOWN_FORMAT, format!("Conversion = '{conversion}'"))
}

/// Reads the `%...` a text begins with.
fn read(text: &str) -> Result<(Which, Spec<'_>)> {
    let digits = |from: usize| text[from..].bytes().take_while(u8::is_ascii_digit).count() + from;
    let mut at = 1;
    let mut which = Which::Next;
    let index = digits(at);
    if text[index..].starts_with('$') && index > at {
        which = Which::At(text[at..index].parse::<usize>().unwrap_or(0).wrapping_sub(1));
        at = index + 1;
    } else if text[at..].starts_with('<') {
        which = Which::Last;
        at += 1;
    }
    let flags_end = at + text[at..].bytes().take_while(|b| b"-#+ 0,(<".contains(b)).count();
    let flags = &text[at..flags_end];
    at = digits(flags_end);
    let width = text[flags_end..at].parse().ok();
    let mut precision = None;
    if text[at..].starts_with('.') {
        let end = digits(at + 1);
        precision = text[at + 1..end].parse().ok();
        at = if end > at + 1 { end } else { at };
    }
    let Some(mut conversion) = text[at..].chars().next() else { return Err(unknown('%')) };
    let mut part = None;
    at += conversion.len_utf8();
    if matches!(conversion, 't' | 'T') {
        part = text[at..].chars().next();
        let Some(letter) = part else { return Err(unknown(conversion)) };
        at += letter.len_utf8();
        conversion = if conversion == 'T' { 'T' } else { 't' };
    }
    if part.is_none() && !"bBhHsScCdoxXeEfgGaA%n".contains(conversion) {
        return Err(unknown(conversion));
    }
    let spec = Spec { text: &text[..at], flags, width, precision, part, conversion };
    if width.is_none() && (spec.has('-') || spec.has('0') && !matches!(conversion, 'n')) {
        return Err(throw(types::MISSING_FORMAT_WIDTH, spec.text));
    }
    if spec.has('+') && spec.has(' ') || spec.has('-') && spec.has('0') {
        return Err(throw(types::ILLEGAL_FORMAT_FLAGS, format!("Flags = '{flags}'")));
    }
    if precision.is_some() && matches!(conversion, 'c' | 'C' | 'd' | 'o' | 'x' | 'X' | 't' | 'T' | '%' | 'n')
    {
        return Err(throw(types::ILLEGAL_FORMAT_PRECISION, precision.unwrap_or(0).to_string()));
    }
    Ok((which, spec))
}

impl Spec<'_> {
    fn has(&self, flag: char) -> bool {
        self.flags.contains(flag)
    }

    fn wrong(&self, value: &Value) -> crate::error::Thrown {
        let conversion = self.part.unwrap_or(self.conversion);
        throw(types::ILLEGAL_FORMAT_CONVERSION, format!("{conversion} != {}", value.class_name()))
    }

    /// Fails if a flag has no meaning for the conversion.
    fn only(&self, allowed: &str) -> Result<()> {
        match self.flags.chars().find(|flag| !allowed.contains(*flag)) {
            Some(flag) => Err(throw(
                types::FORMAT_FLAGS_MISMATCH,
                format!("Conversion = {}, Flags = {flag}", self.conversion),
            )),
            None => Ok(()),
        }
    }
}

fn pad(spec: &Spec, text: &str, out: &mut Out) -> Result<()> {
    let missing = spec.width.unwrap_or(0).saturating_sub(text.encode_utf16().count());
    meter::reserve(missing)?;
    if spec.has('-') {
        out.push(text)?;
        return out.push(&" ".repeat(missing));
    }
    out.push(&" ".repeat(missing))?;
    out.push(text)
}

fn convert(spec: &Spec, value: &Value, locale: Option<&Locale>) -> Result<String> {
    let lower = spec.conversion.to_ascii_lowercase();
    if let Some(part) = spec.part {
        return if value.is_null() { Ok("null".to_string()) } else { date(spec, part, value) };
    }
    let cut = |text: String| match spec.precision {
        Some(most) => from_units(&text.encode_utf16().take(most).collect::<Vec<_>>()).to_text(),
        None => Ok(text),
    };
    match lower {
        'b' => {
            return cut(if let Value::Bool(v) = value {
                v.to_string()
            } else {
                (!value.is_null()).to_string()
            });
        }
        's' => {
            spec.only("-")?;
            return cut(value.to_text()?);
        }
        _ if value.is_null() => return cut("null".to_string()),
        'h' => return cut(format!("{:x}", value.hash_code())),
        'c' => return character(spec, value),
        _ => {}
    }
    match lower {
        'd' | 'o' | 'x' => whole(spec, value, locale),
        'a' => match value {
            Value::Double(v) => Ok(hex_double(*v)),
            Value::Float(v) => Ok(hex_double(*v as f64)),
            _ => Err(spec.wrong(value)),
        },
        _ => fraction(spec, value, locale),
    }
}

fn character(spec: &Spec, value: &Value) -> Result<String> {
    match value {
        Value::Char(unit) => Ok(String::from_utf16_lossy(&[*unit])),
        Value::Byte(_) | Value::Short(_) | Value::Int(_) => {
            let point = value.to_i32();
            match u32::try_from(point).ok().and_then(char::from_u32) {
                Some(c) => Ok(c.to_string()),
                None => Err(throw(types::ILLEGAL_FORMAT, format!("Code point = 0x{point:x}"))),
            }
        }
        _ => Err(spec.wrong(value)),
    }
}

fn whole(spec: &Spec, value: &Value, locale: Option<&Locale>) -> Result<String> {
    let large = big::as_whole(value).ok();
    if large.is_none() && !matches!(value, Value::Byte(_) | Value::Short(_) | Value::Int(_) | Value::Long(_))
    {
        return Err(spec.wrong(value));
    }
    if spec.conversion == 'd' {
        spec.only("-+ 0,(")?;
        let text = match large {
            Some(number) => number.to_string(),
            None => value.to_i64().to_string(),
        };
        return Ok(signed(spec, text.starts_with('-'), text.trim_start_matches('-'), locale));
    }
    let hex = spec.conversion != 'o';
    let digits = match (large, value) {
        (Some(number), _) => number.to_str_radix(if hex { 16 } else { 8 }),
        // Negative numbers show the bits they have at their size.
        (_, Value::Byte(v)) if hex => format!("{v:x}"),
        (_, Value::Short(v)) if hex => format!("{v:x}"),
        (_, Value::Int(v)) if hex => format!("{v:x}"),
        (_, Value::Byte(v)) => format!("{v:o}"),
        (_, Value::Short(v)) => format!("{v:o}"),
        (_, Value::Int(v)) => format!("{v:o}"),
        _ if hex => format!("{:x}", value.to_i64()),
        _ => format!("{:o}", value.to_i64()),
    };
    let prefix = if !spec.has('#') {
        ""
    } else if hex {
        "0x"
    } else {
        "0"
    };
    let zeros = zeros(spec, prefix.len() + digits.len())?;
    Ok(format!("{prefix}{zeros}{digits}"))
}

fn zeros(spec: &Spec, len: usize) -> Result<String> {
    if !spec.has('0') {
        return Ok(String::new());
    }
    let missing = spec.width.unwrap_or(0).saturating_sub(len);
    meter::reserve(missing)?;
    Ok("0".repeat(missing))
}

/// Puts sign, grouping and leading zeros around plain digits.
fn signed(spec: &Spec, negative: bool, digits: &str, locale: Option<&Locale>) -> String {
    let (group, point) = locale.map_or((',', '.'), Locale::separators);
    let (whole, fraction) = digits.split_once('.').map_or((digits, None), |(w, f)| (w, Some(f)));
    let mut text = if spec.has(',') { grouped(whole, group) } else { whole.to_string() };
    if let Some(fraction) = fraction {
        text.push(point);
        text.push_str(fraction);
    }
    let (before, after) = match negative {
        true if spec.has('(') => ("(", ")"),
        true => ("-", ""),
        false if spec.has('+') => ("+", ""),
        false if spec.has(' ') => (" ", ""),
        false => ("", ""),
    };
    let zeros = zeros(spec, before.len() + text.chars().count() + after.len()).unwrap_or_default();
    format!("{before}{zeros}{text}{after}")
}

/// Puts a sign between every three digits.
pub(crate) fn grouped(digits: &str, separator: char) -> String {
    let mut text = String::with_capacity(digits.len() * 4 / 3 + 1);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(separator);
        }
        text.push(digit);
    }
    text
}

/// `%f`, `%e` and `%g`. Java rounds halves up, looking at the digits a
/// number is written with rather than at its exact value.
fn fraction(spec: &Spec, value: &Value, locale: Option<&Locale>) -> Result<String> {
    if matches!(value, Value::Double(v) if !v.is_finite())
        || matches!(value, Value::Float(v) if !v.is_finite())
    {
        let number = value.to_f64();
        let text = java_double(number.abs());
        return Ok(if number == f64::INFINITY || number.is_nan() {
            let plus = if spec.has('+') && !number.is_nan() { "+" } else { "" };
            format!("{plus}{text}")
        } else if spec.has('(') {
            format!("({text})")
        } else {
            format!("-{text}")
        });
    }
    let exact = match value {
        Value::Double(_) | Value::Float(_) => big::read_shown(&value.to_text()?),
        _ if big::is_decimal(value) => big::as_decimal(value),
        _ => None,
    };
    let Some(number) = exact else { return Err(spec.wrong(value)) };
    let negative = number.is_negative() || matches!(value, Value::Double(v) if v.is_sign_negative());
    let places = spec.precision.unwrap_or(6);
    meter::reserve(places)?;
    let digits = match spec.conversion.to_ascii_lowercase() {
        'f' => number.fixed(places)?,
        'e' => number.scientific(places)?,
        // `%g` counts all digits, and takes the shorter form for most numbers.
        _ => {
            let digits = places.max(1);
            match number.magnitude_after(digits)? {
                Some(size) if size < -4 || size >= digits as i64 => number.scientific(digits - 1)?,
                size => number.fixed((digits as i64 - 1 - size.unwrap_or(0)).max(0) as usize)?,
            }
        }
    };
    Ok(signed(spec, negative, digits.trim_start_matches('-'), locale))
}

/// `%tY` and all the others, as a pattern of `DateTimeFormatter`.
fn date(spec: &Spec, part: char, value: &Value) -> Result<String> {
    let own = match value {
        Value::Long(millis) => Some(Temporal::at_zone(Instant::from_millis(*millis), Zone::UTC)?),
        _ => super::formats::instant_of(value)
            .map(|at| Temporal::at_zone(at, Zone::UTC))
            .transpose()?
            .or_else(|| value.as_obj::<Temporal>().cloned()),
    };
    let Some(at) = own else { return Err(spec.wrong(value)) };
    let pattern = match part {
        'H' => "HH",
        'I' => "hh",
        'k' => "H",
        'l' => "h",
        'M' => "mm",
        'S' => "ss",
        'L' => "SSS",
        'N' => "SSSSSSSSS",
        'p' => "a",
        'z' => "xx",
        'Z' => "z",
        'B' => "MMMM",
        'b' | 'h' => "MMM",
        'A' => "EEEE",
        'a' => "EEE",
        'Y' => "yyyy",
        'y' => "yy",
        'j' => "DDD",
        'm' => "MM",
        'd' => "dd",
        'e' => "d",
        'R' => "HH:mm",
        'T' => "HH:mm:ss",
        'r' => "hh:mm:ss a",
        'D' => "MM/dd/yy",
        'F' => "yyyy-MM-dd",
        'c' => "EEE MMM dd HH:mm:ss z yyyy",
        's' | 'Q' | 'C' => "",
        _ => return Err(unknown(part)),
    };
    let number = |at: Option<i64>| at.map(|v| v.to_string()).ok_or_else(|| spec.wrong(value));
    let text = match part {
        's' => number(at.instant()?.map(|i| i.seconds))?,
        'Q' => number(at.instant()?.map(|i| i.millis()).transpose()?)?,
        'C' => number(at.date().map(|d| (d.year / 100) as i64)).map(|c| format!("{c:0>2}"))?,
        _ => Formatter::pattern(pattern)?.format(&at)?,
    };
    Ok(if part == 'p' { text.to_lowercase() } else { text })
}
