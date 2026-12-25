//! `convert`: values of one type to another.

use std::net::IpAddr;

use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::Document;
use crate::error::{Result, class_cast, illegal, not_a_number, thrown};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::Value;

#[derive(Debug)]
struct Convert {
    field: Path,
    target: Path,
    to: Type,
    ignore_missing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Type {
    Integer,
    Long,
    Double,
    Float,
    Boolean,
    Ip,
    Text,
    Auto,
}

const TYPES: [(&str, Type); 8] = [
    ("integer", Type::Integer),
    ("long", Type::Long),
    ("double", Type::Double),
    ("float", Type::Float),
    ("boolean", Type::Boolean),
    ("ip", Type::Ip),
    ("string", Type::Text),
    ("auto", Type::Auto),
];

pub fn convert(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let name = options.text("type")?;
    let target = options.text_if_any("target_field")?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let to = TYPES.iter().find(|(known, _)| known.eq_ignore_ascii_case(&name)).map(|(_, to)| *to);
    let to =
        to.ok_or_else(|| wrong("type", format!("type [{name}] not supported, cannot convert field.")))?;
    let target = Path::new(target.as_deref().unwrap_or(&field))?;
    Ok(Box::new(Convert { field: Path::new(&field)?, target, to, ignore_missing }))
}

impl Type {
    fn name(self) -> &'static str {
        TYPES.iter().find(|(_, to)| *to == self).map_or("", |(name, _)| name)
    }

    fn convert(self, value: &Value) -> Result<Value> {
        if value.is_null() && self != Type::Auto {
            return Err(thrown("null_pointer_exception", "there is a null among the values to convert"));
        }
        let failed =
            |why| illegal(format!("unable to convert [{}] to {}", value.show(), self.name())).because(why);
        match self {
            Type::Integer => whole(&value.show(), 32).map(|n| Value::Int(n as i32)).map_err(failed),
            Type::Long => whole(&value.show(), 64).map(Value::Long).map_err(failed),
            Type::Double => decimal(&value.show()).map(Value::Double).map_err(failed),
            Type::Float => single(&value.show()).map(Value::Float).map_err(failed),
            Type::Text => Ok(Value::Str(value.show())),
            Type::Boolean => match value.show() {
                text if text.eq_ignore_ascii_case("true") => Ok(Value::Bool(true)),
                text if text.eq_ignore_ascii_case("false") => Ok(Value::Bool(false)),
                text => Err(illegal(format!("[{text}] is not a boolean value, cannot convert to boolean"))),
            },
            Type::Ip => match value {
                Value::Str(text) => read_ip(text).map(|_| value.clone()),
                other => Err(class_cast(other.class(), "java.lang.String")),
            },
            Type::Auto => {
                let Value::Str(text) = value else { return Ok(value.clone()) };
                // The first type that takes it. A `float` takes everything
                // that a `double` does, only less exactly.
                let first = [Type::Boolean, Type::Integer, Type::Long, Type::Float];
                let found = first.into_iter().find_map(|to| match to {
                    Type::Boolean => to.convert(value).ok(),
                    Type::Integer => whole(text, 32).ok().map(|n| Value::Int(n as i32)),
                    Type::Long => whole(text, 64).ok().map(Value::Long),
                    _ => single(text).ok().map(Value::Float),
                });
                Ok(found.unwrap_or_else(|| value.clone()))
            }
        }
    }
}

/// An address the way Java reads it: without leading zeroes, and possibly
/// with a zone.
pub fn read_ip(text: &str) -> Result<IpAddr> {
    let plain = match text.split_once('%') {
        Some((address, zone)) if !zone.is_empty() && address.contains(':') => address,
        _ => text,
    };
    plain.parse().map_err(|_| illegal(format!("'{text}' is not an IP string literal.")))
}

/// A whole number, also in the form `0x1f`.
fn whole(text: &str, bits: u32) -> Result<i64> {
    let (negative, digits) = text.strip_prefix('-').map_or((false, text), |rest| (true, rest));
    let fits = |number: &i64| bits == 64 || i32::try_from(*number).is_ok();
    if let Some(digits) = digits.strip_prefix("0x") {
        let signed = if negative { format!("-{digits}") } else { digits.to_string() };
        let valid = !digits.is_empty() && !digits.starts_with(['+', '-']);
        let number = valid.then(|| i64::from_str_radix(&signed, 16).ok()).flatten().filter(fits);
        return number.ok_or_else(|| {
            let mut problem = not_a_number(&signed);
            problem.reason.push_str(" under radix 16");
            problem
        });
    }
    text.parse().ok().filter(fits).ok_or_else(|| not_a_number(text))
}

/// The digits of a decimal number, as Rust reads them, of what Java would
/// read: with space around it, and possibly a letter behind.
fn decimal_text(text: &str) -> Option<&str> {
    let text = super::text::trimmed(text);
    let digits = text.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(text);
    let plain = digits.trim_start_matches(['+', '-']);
    if text.len() - plain.len() > 2 {
        return None;
    }
    match plain {
        "NaN" | "Infinity" if digits.len() == text.len() => Some(text),
        _ if plain.bytes().all(|b| b.is_ascii_digit() || b".eE+-".contains(&b)) => Some(digits),
        _ => None,
    }
}

pub fn decimal(text: &str) -> Result<f64> {
    let hexadecimal = || hexadecimal(super::text::trimmed(text));
    decimal_text(text)
        .and_then(|text| text.parse().ok())
        .or_else(hexadecimal)
        .ok_or_else(|| not_a_number(text))
}

pub fn single(text: &str) -> Result<f32> {
    let hexadecimal = || hexadecimal(super::text::trimmed(text)).map(|number| number as f32);
    decimal_text(text)
        .and_then(|text| text.parse().ok())
        .or_else(hexadecimal)
        .ok_or_else(|| not_a_number(text))
}

/// `0x1.8p1`, which is 3.
fn hexadecimal(text: &str) -> Option<f64> {
    let (sign, rest) = text.strip_prefix('-').map_or((1.0, text), |rest| (-1.0, rest));
    let rest = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))?;
    let (digits, power) = rest.split_once(['p', 'P'])?;
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    // More digits than a number can hold are nothing anyone writes.
    let together = format!("{whole}{fraction}");
    let valid =
        !together.is_empty() && together.len() <= 13 && together.bytes().all(|b| b.is_ascii_hexdigit());
    let number = valid.then(|| u64::from_str_radix(&together, 16).ok()).flatten()?;
    let power: i32 = power.parse().ok()?;
    Some(sign * number as f64 * 2f64.powi(power.checked_sub(4 * fraction.len() as i32)?))
}

impl Processor for Convert {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let value = match document.get(&self.field) {
            Ok(Value::Null) | Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Ok(Value::Null) => {
                let (field, to) = (&self.field.text, self.to.name());
                return Err(
                    illegal(format!("Field [{field}] is null, cannot be converted to type [{to}]")).into()
                );
            }
            Ok(value) => value,
            Err(why) => return Err(why.into()),
        };
        let converted = match value {
            Value::List(items) => {
                run.check()?;
                Value::List(items.iter().map(|item| self.to.convert(item)).collect::<Result<_>>()?)
            }
            value => self.to.convert(value)?,
        };
        document.set(&self.target, converted)?;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_java_reads_them() {
        for (text, number) in [("12", 12), ("+5", 5), ("010", 10), ("0x1F", 31), ("-0x1f", -31)] {
            assert_eq!(whole(text, 32), Ok(number), "{text}");
        }
        for text in ["", " 1", "1.0", "0x", "+0x1F", "0X1f", "0xFFFFFFFF", "3000000000", "-", "0x-1"] {
            assert!(whole(text, 32).is_err(), "{text}");
        }
        for (text, number) in [
            ("1.5", 1.5),
            (" 1.5 ", 1.5),
            ("1d", 1.0),
            (".5", 0.5),
            ("5.", 5.0),
            ("-0x1.8p1", -3.0),
            ("1e400", f64::INFINITY),
            ("-Infinity", f64::NEG_INFINITY),
        ] {
            assert_eq!(decimal(text), Ok(number), "{text}");
        }
        for text in ["", "inf", "nan", "1_0", "d", "e", "0x1", "--1", "1dd"] {
            assert!(decimal(text).is_err(), "{text}");
        }
        assert_eq!(Type::Auto.convert(&"2.71000000001".into()), Ok(Value::Float(2.71)));
        assert_eq!(Type::Auto.convert(&"99999999999".into()), Ok(Value::Long(99_999_999_999)));
        assert_eq!(Type::Auto.convert(&"abc".into()), Ok("abc".into()));
    }
}
