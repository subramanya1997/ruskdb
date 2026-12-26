//! JSON values to the values a field holds.

use std::net::Ipv6Addr;
use std::ops::Bound;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ruskdb_common::{FieldType, Kind, java_text};
use ruskdb_dates::{DateFormat, to_millis, to_nanos};
use ruskdb_geo::{Geometry, Place, Plane, Point, Rules, read_place, read_point};
use serde_json::Value;

use crate::ranges::Span;

/// What dates are read with if a field does not say.
pub(crate) const DATE_FORMAT: &str = "strict_date_optional_time||epoch_millis";

/// The same for those that hold nanoseconds: here a time has to be whole.
pub(crate) const DATE_NANOS_FORMAT: &str = "strict_date_optional_time_nanos||epoch_millis";

/// Reads a number with a fraction as Java does: in hexadecimal it is refused,
/// though.
pub(crate) fn parse_double(text: &str) -> Option<f64> {
    let text = text.trim();
    let (negative, number) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    // Rust also reads "inf" and "nan", in any case.
    let size = match number {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        _ => {
            let digits = number.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(number);
            let numeric = |b: u8| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-');
            let starts = digits.starts_with(|c: char| c.is_ascii_digit() || c == '.');
            digits.parse().ok().filter(|_| starts && digits.bytes().all(numeric))?
        }
    };
    Some(if negative { -size } else { size })
}

/// A value as it is indexed.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    Text(String),
    Long(i64),
    UnsignedLong(u64),
    Double(f64),
    Boolean(bool),
    /// Nanoseconds since the epoch.
    Date(i128),
    Ip(Ipv6Addr),
    Binary(Vec<u8>),
    Range(Span),
    Point(Point),
    Place(Place),
    Shape(Box<Geometry>),
}

/// How the values of a field are read.
#[derive(Debug, Clone)]
pub struct Reading {
    pub kind: Kind,
    pub field_type: FieldType,
    /// Whether numbers may be strings, and lose their fraction.
    pub coerce: bool,
    pub scaling_factor: f64,
    pub format: DateFormat,
    /// What a date that is just a number counts since the epoch, in
    /// nanoseconds, if that does not depend on the format. So it was in
    /// older indexes.
    pub date_unit: Option<i64>,
    /// How many nanoseconds a date counts for each one in its column.
    pub nanos_per_count: i64,
    /// An older index: whole numbers may have blanks around them, and a range
    /// may end beyond those of the type.
    pub lenient: bool,
    /// How the ends are read, if the values are ranges.
    pub ends: Option<Box<Reading>>,
    /// What is taken for a point.
    pub points: Rules,
    /// For shapes: whether outer rings go around with the clock.
    pub turns_left: bool,
}

fn end(scalar: Scalar, inclusive: bool) -> Bound<Scalar> {
    if inclusive { Bound::Included(scalar) } else { Bound::Excluded(scalar) }
}

impl Reading {
    /// The value, or why it is none. An empty string where a number is
    /// expected stands for no value at all.
    pub fn read(&self, value: &Value) -> Result<Option<Scalar>, String> {
        let scalar = match self.field_type {
            FieldType::Text | FieldType::Keyword => match value {
                Value::String(s) => Scalar::Text(s.clone()),
                Value::Number(n) => Scalar::Text(n.to_string()),
                Value::Bool(b) => Scalar::Text(b.to_string()),
                _ => return Err("Expected text but found START_OBJECT".into()),
            },
            FieldType::Boolean => match value {
                Value::Bool(b) => Scalar::Boolean(*b),
                Value::String(s) if s == "true" => Scalar::Boolean(true),
                // An empty string is false, as in Elasticsearch.
                Value::String(s) if s == "false" || s.is_empty() => Scalar::Boolean(false),
                other => {
                    return Err(format!(
                        "Failed to parse value [{}] as only [true] or [false] are allowed.",
                        java_text(other)
                    ));
                }
            },
            FieldType::Long | FieldType::UnsignedLong | FieldType::Double => return self.number(value),
            FieldType::Date => Scalar::Date(self.date(value)?),
            FieldType::Ip => {
                let text = value.as_str().ok_or("Expected an IP address as text")?;
                Scalar::Ip(parse_ip(text).ok_or_else(|| format!("'{text}' is not an IP string literal."))?)
            }
            FieldType::Binary => {
                Scalar::Binary(parse_base64(value.as_str().ok_or("Expected base64 as text")?)?)
            }
            FieldType::Range => {
                let ends = self.ends.as_ref().ok_or("a range without ends")?;
                Scalar::Range(ends.span(value)?)
            }
            FieldType::Point => Scalar::Point(read_point(value, self.points)?),
            FieldType::Place => Scalar::Place(read_place(value, self.points.takes_height)?),
            FieldType::Shape => Scalar::Shape(Box::new(self.shape(value)?)),
        };
        Ok(Some(scalar))
    }

    /// The map that points and shapes are on.
    pub fn plane(&self) -> Plane {
        if matches!(self.kind, Kind::Point | Kind::Shape) { Plane::Flat } else { Plane::Earth }
    }

    /// A shape as it was given, which may not be one that a document can have.
    fn shape(&self, value: &Value) -> Result<Geometry, String> {
        let rules = ruskdb_geo::Reading { closes: self.coerce, turns_left: self.turns_left };
        let shape = rules.value(value)?;
        if !self.points.takes_height
            && let Some(height) = shape.height()
        {
            return Err(format!("found Z value [{height:?}] but [ignore_z_value] parameter is [false]"));
        }
        Ok(shape)
    }

    fn date(&self, value: &Value) -> Result<i128, String> {
        let written;
        let text = match value {
            Value::String(text) => text,
            Value::Object(_) | Value::Array(_) => {
                return Err("Cannot parse object or array as a date value".into());
            }
            other => {
                written = other.to_string();
                &written
            }
        };
        if let Some(nanos) = self.counted_date(text) {
            return self.held_date(nanos);
        }
        let nanos = self.format.parse(text, None).map_err(|e| e.to_string())?;
        self.held_date(nanos)
    }

    /// The moment a number stands for where that is up to the index alone.
    pub fn counted_date(&self, text: &str) -> Option<i128> {
        let unit = self.date_unit?;
        match text.parse::<i64>() {
            Ok(n) => Some(i128::from(n) * i128::from(unit)),
            Err(_) if text.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')) => {
                Some((text.parse::<f64>().ok()? * unit as f64) as i128)
            }
            Err(_) => None,
        }
    }

    /// A moment as this type holds it, in nanoseconds since the epoch.
    pub fn held_date(&self, nanos: i128) -> Result<i128, String> {
        if self.kind == Kind::DateNanos {
            return to_nanos(nanos).map(i128::from).map_err(|e| e.to_string());
        }
        let millis = to_millis(nanos).map_err(|e| e.to_string())?;
        let nanos = i128::from(millis) * 1_000_000;
        // Columns of the older formats hold nanoseconds, which reach less far.
        match self.nanos_per_count == 1 && i64::try_from(nanos).is_err() {
            true => Err(format!("date [{millis}] is out of range: the years 1678 to 2261 are supported")),
            false => Ok(nanos),
        }
    }

    /// A moment as the number a column has for it. What is further off than
    /// a column can say is as far as it can.
    pub fn date_count(&self, nanos: i128) -> i64 {
        let count = nanos.div_euclid(self.nanos_per_count.into());
        count.clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }

    /// The moment that a number in a column stands for.
    pub fn date_of_count(&self, count: i64) -> i128 {
        i128::from(count) * i128::from(self.nanos_per_count)
    }

    fn number(&self, value: &Value) -> Result<Option<Scalar>, String> {
        let whole = self.field_type != FieldType::Double;
        let text;
        let given = match value {
            Value::Number(n) => Given::of(n),
            Value::String(s) => {
                if !self.coerce {
                    return Err(format!("{} value passed as String", self.java_name()));
                }
                if s.is_empty() {
                    return Ok(None);
                }
                text = if whole && !self.lenient { s } else { s.trim() };
                Given::parse(text, whole).ok_or_else(|| format!("For input string: \"{s}\""))?
            }
            Value::Bool(_) => return Err("Current token (VALUE_BOOLEAN) not numeric".into()),
            _ => return Err("Cannot parse object as number".into()),
        };
        self.fit(given).map(Some)
    }

    /// A number as this type holds it.
    fn fit(&self, given: Given) -> Result<Scalar, String> {
        if self.field_type == FieldType::Double {
            let number = given.as_f64();
            let held = self.round(number);
            if !held.is_finite() {
                let name = self.kind.name();
                let number = match number {
                    n if n == f64::INFINITY => "Infinity".into(),
                    n if n == f64::NEG_INFINITY => "-Infinity".into(),
                    n => n.to_string(),
                };
                return Err(format!("[{name}] supports only finite values, but got [{number}]"));
            }
            return Ok(Scalar::Double(held));
        }
        let whole = match given {
            Given::Signed(n) => i128::from(n),
            Given::Unsigned(n) => i128::from(n),
            Given::Float(f) => {
                if f.fract() != 0.0 && !self.coerce {
                    return Err(format!("{f} cannot be converted to {} without data loss", self.java_name()));
                }
                if !f.is_finite() || f.abs() >= 1.8446744073709552e19 {
                    return Err(format!("Value [{f}] is out of range for {}", self.article_name()));
                }
                f.trunc() as i128
            }
        };
        if !self.limits().contains(&whole) {
            return Err(format!("Value [{whole}] is out of range for {}", self.article_name()));
        }
        Ok(self.whole(whole))
    }

    /// The value as something to look for. `None` if no document can have it.
    pub fn wanted(&self, value: &Value) -> Result<Option<Scalar>, String> {
        match self.field_type {
            FieldType::Long | FieldType::UnsignedLong => {}
            // Only documents are held to `coerce`.
            FieldType::Double => {
                let held = self.round(self.given(value)?.as_f64());
                return Ok(held.is_finite().then_some(Scalar::Double(held)));
            }
            FieldType::Range => return Err("a range is not one value".into()),
            _ => return self.read(value),
        }
        Ok(match self.nearest(value, false)? {
            Some((n, true)) if self.limits().contains(&n) => Some(self.whole(n)),
            _ => None,
        })
    }

    /// The whole number that a query names, which has to be one of this type.
    pub(crate) fn whole_end(&self, value: &Value) -> Result<i128, String> {
        match self.nearest(value, false)? {
            Some((_, false)) => Err(format!("Value [{}] has a decimal part", java_text(value))),
            Some((n, true)) if self.limits().contains(&n) => Ok(n),
            _ => Err(format!("Value [{}] is out of range for {}", java_text(value), self.article_name())),
        }
    }

    /// A number of a query.
    fn given(&self, value: &Value) -> Result<Given, String> {
        match value {
            Value::Number(n) => Some(Given::of(n)),
            Value::String(s) => Given::parse(s.trim(), self.field_type != FieldType::Double),
            _ => None,
        }
        .ok_or_else(|| format!("For input string: \"{}\"", java_text(value)))
    }

    /// The closest whole number that is not beyond `value`, coming from
    /// above or from below, and whether it is that very number.
    fn nearest(&self, value: &Value, from_above: bool) -> Result<Option<(i128, bool)>, String> {
        Ok(match self.given(value)? {
            Given::Signed(n) => Some((n.into(), true)),
            Given::Unsigned(n) => Some((n.into(), true)),
            Given::Float(f) if f.is_nan() => None,
            // Whatever is out of all proportion saturates.
            Given::Float(f) => {
                Some(((if from_above { f.ceil() } else { f.floor() }) as i128, f.fract() == 0.0))
            }
        })
    }

    /// The end of a range at `value` as something to compare the values this
    /// type holds with, the upper end with `upper`. `None` if none of them
    /// can lie in the range.
    pub fn bound(
        &self,
        value: &Value,
        inclusive: bool,
        upper: bool,
    ) -> Result<Option<Bound<Scalar>>, String> {
        match self.field_type {
            FieldType::Long | FieldType::UnsignedLong => self.whole_bound(value, inclusive, upper),
            // What is held has been rounded, what is asked for is not: from
            // 1.234 on, a type of two decimals has 1.24 but not 1.23.
            FieldType::Double => Ok(match (self.given(value)?.as_f64(), self.kind) {
                // As in Java, where it is above everything else.
                (n, _) if n.is_nan() => upper.then_some(Bound::Unbounded),
                (n, Kind::Float | Kind::HalfFloat) => {
                    Some(end(Scalar::Double(f64::from(n as f32)), inclusive))
                }
                (n, Kind::ScaledFloat) => Some(end(Scalar::Double(n + 0.0), inclusive)),
                (n, _) => Some(end(Scalar::Double(n), inclusive)),
            }),
            _ => Ok(self.read(value)?.and_then(|scalar| match scalar {
                Scalar::Ip(ip) if !inclusive && ip.to_bits() == if upper { 0 } else { u128::MAX } => None,
                scalar => Some(end(scalar, inclusive)),
            })),
        }
    }

    fn whole_bound(
        &self,
        value: &Value,
        inclusive: bool,
        upper: bool,
    ) -> Result<Option<Bound<Scalar>>, String> {
        let limits = self.limits();
        let Some((n, exact)) = self.nearest(value, !upper)? else { return Ok(None) };
        // The small types are asked for with a number of 32 bits.
        let (asked, name) = match self.kind {
            Kind::Byte | Kind::Short => (i32::MIN.into()..=i32::MAX.into(), "an integer"),
            _ => (limits.clone(), self.article_name()),
        };
        if !asked.contains(&n) && !self.lenient && self.field_type != FieldType::UnsignedLong {
            return Err(format!("Value [{}] is out of range for {name}", java_text(value)));
        }
        let n = match (exact && !inclusive, upper) {
            (true, true) => n.saturating_sub(1),
            (true, false) => n.saturating_add(1),
            (false, _) => n,
        };
        Ok(match upper {
            true if n < *limits.start() => None,
            false if n > *limits.end() => None,
            _ => Some(Bound::Included(self.whole(n.clamp(*limits.start(), *limits.end())))),
        })
    }

    fn whole(&self, n: i128) -> Scalar {
        match self.field_type {
            FieldType::UnsignedLong => Scalar::UnsignedLong(n as u64),
            _ => Scalar::Long(n as i64),
        }
    }

    fn limits(&self) -> std::ops::RangeInclusive<i128> {
        match self.kind {
            Kind::Byte => i8::MIN.into()..=i8::MAX.into(),
            Kind::Short => i16::MIN.into()..=i16::MAX.into(),
            Kind::Integer | Kind::TokenCount => i32::MIN.into()..=i32::MAX.into(),
            Kind::UnsignedLong => 0..=u64::MAX.into(),
            _ => i64::MIN.into()..=i64::MAX.into(),
        }
    }

    /// A floating point number with the precision of this type.
    pub fn round(&self, number: f64) -> f64 {
        match self.kind {
            Kind::Float => f64::from(number as f32),
            Kind::HalfFloat => to_half(number as f32),
            // Held as a whole number by those that scale, which has no
            // zero below zero.
            Kind::ScaledFloat => {
                let scaled = number * self.scaling_factor;
                let below = scaled.floor();
                // Halves go up, also those below zero.
                let up = if scaled - below >= 0.5 { 1.0 } else { 0.0 };
                (below + up) / self.scaling_factor + 0.0
            }
            _ => number,
        }
    }

    fn java_name(&self) -> &'static str {
        match self.kind {
            Kind::Integer | Kind::TokenCount => "Integer",
            Kind::Short => "Short",
            Kind::Byte => "Byte",
            Kind::Double | Kind::ScaledFloat => "Double",
            Kind::Float | Kind::HalfFloat => "Float",
            _ => "Long",
        }
    }

    fn article_name(&self) -> &'static str {
        match self.kind {
            Kind::Integer | Kind::TokenCount => "an integer",
            Kind::Short => "a short",
            Kind::Byte => "a byte",
            Kind::UnsignedLong => "an unsigned long",
            _ => "a long",
        }
    }
}

/// A number as it was written.
#[derive(Clone, Copy)]
enum Given {
    Signed(i64),
    Unsigned(u64),
    Float(f64),
}

impl Given {
    fn of(n: &serde_json::Number) -> Self {
        match (n.as_i64(), n.as_u64()) {
            (Some(n), _) => Self::Signed(n),
            (_, Some(n)) => Self::Unsigned(n),
            _ => Self::Float(n.as_f64().unwrap_or(f64::NAN)),
        }
    }

    fn parse(text: &str, whole: bool) -> Option<Self> {
        if let Ok(n) = text.parse() {
            return Some(Self::Signed(n));
        }
        if let Ok(n) = text.parse() {
            return Some(Self::Unsigned(n));
        }
        // Those of whole numbers have no blanks and no letter for the type.
        let is_plain = !text.ends_with(['f', 'F', 'd', 'D']) && text.trim() == text;
        parse_double(text).filter(|_| is_plain || !whole).map(Self::Float)
    }

    fn as_f64(self) -> f64 {
        match self {
            Self::Signed(n) => n as f64,
            Self::Unsigned(n) => n as f64,
            Self::Float(n) => n,
        }
    }
}

/// The bytes of a text in base64, which may be broken into lines.
fn parse_base64(text: &str) -> Result<Vec<u8>, String> {
    let blank = |byte: &u8| byte.is_ascii_whitespace();
    let read = match text.bytes().any(|byte| blank(&byte)) {
        true => BASE64_STANDARD.decode(text.bytes().filter(|byte| !blank(byte)).collect::<Vec<u8>>()),
        false => BASE64_STANDARD.decode(text),
    };
    read.map_err(|why| format!("not base64: {why}"))
}

/// Bytes as they are shown.
pub fn base64_text(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(bytes)
}

/// An address as it is held: IPv4 ones inside IPv6.
pub fn parse_ip(text: &str) -> Option<Ipv6Addr> {
    match text.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(ip) => Some(ip.to_ipv6_mapped()),
        std::net::IpAddr::V6(ip) => Some(ip),
    }
}

/// An address as it is shown.
pub fn ip_text(ip: Ipv6Addr) -> String {
    match ip.to_ipv4_mapped() {
        Some(ip) => ip.to_string(),
        None => ip.to_string(),
    }
}

/// The nearest number that 16 bits can hold, ties to even.
pub fn to_half(number: f32) -> f64 {
    if number == 0.0 || !number.is_finite() {
        return f64::from(number);
    }
    let magnitude = f64::from(number.abs());
    // Eleven bits of precision, and nothing finer than 2^-24.
    let exponent = (magnitude.log2().floor() as i32).max(-14);
    let step = 2f64.powi(exponent - 10);
    let rounded = (magnitude / step).round_ties_even() * step;
    let held = if rounded > 65504.0 { f64::INFINITY } else { rounded };
    held.copysign(f64::from(number))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn reading(kind: Kind) -> Reading {
        Reading {
            kind,
            field_type: kind.field_type().unwrap(),
            coerce: true,
            scaling_factor: 100.0,
            format: DateFormat::parse_pattern(DATE_FORMAT).unwrap(),
            date_unit: None,
            nanos_per_count: if kind == Kind::Date { 1_000_000 } else { 1 },
            lenient: false,
            ends: None,
            points: Rules::default(),
            turns_left: false,
        }
    }

    #[test]
    fn dates() {
        let read = |kind, value: Value| match reading(kind).read(&value) {
            Ok(Some(Scalar::Date(nanos))) => Some(nanos),
            _ => None,
        };
        let new_year = 1_767_225_600_000_000_000;
        for text in
            ["1767225600000", "2026-01-01T00:00:00Z", "2026-01-01T05:30:00+05:30", "2026-01-01", "2026"]
        {
            assert_eq!(read(Kind::Date, json!(text)), Some(new_year), "{text}");
        }
        assert_eq!(read(Kind::Date, json!(1_767_225_600_000i64)), Some(new_year));
        assert_eq!(read(Kind::Date, json!("1969-12-31T23:59:59Z")), Some(-1_000_000_000));
        let fine = json!("2026-01-01T00:00:00.123456789Z");
        assert_eq!(read(Kind::Date, fine.clone()), Some(new_year + 123_000_000));
        assert_eq!(read(Kind::DateNanos, fine), Some(new_year + 123_456_789));
        for none in [json!("soon"), json!(true), json!([1])] {
            assert_eq!(read(Kind::Date, none.clone()), None, "{none}");
        }
        assert_eq!(read(Kind::Date, json!(i64::MAX)), Some(i128::from(i64::MAX) * 1_000_000));
        assert_eq!(read(Kind::DateNanos, json!("1969-12-31")), None);
        // Four digits are a year, but not in indexes from before that.
        assert_eq!(read(Kind::Date, json!(2026)), Some(new_year));
        for (text, millis) in [("9999-12-31", 253_402_214_400_000), ("0001-01-01", -62_135_596_800_000)] {
            assert_eq!(read(Kind::Date, json!(text)), Some(millis * 1_000_000), "{text}");
            assert_eq!(reading(Kind::Date).date_count(millis * 1_000_000 + 999_999), millis as i64);
            assert_eq!(read(Kind::DateNanos, json!(text)), None, "{text}");
        }
        let old = Reading { date_unit: Some(1_000_000), nanos_per_count: 1, ..reading(Kind::Date) };
        assert!(old.read(&json!("9999-12-31")).is_err());
        assert_eq!(old.read(&json!(2026)), Ok(Some(Scalar::Date(2_026_000_000))));
        assert_eq!(old.read(&json!("2026-01-01")), Ok(Some(Scalar::Date(new_year))));
    }

    #[test]
    fn numbers_fit_their_type() {
        let read = |kind, value: Value| reading(kind).read(&value);
        assert_eq!(read(Kind::Integer, json!("12.9")), Ok(Some(Scalar::Long(12))));
        assert_eq!(read(Kind::Long, json!(1.9)), Ok(Some(Scalar::Long(1))));
        assert_eq!(read(Kind::Long, json!("")), Ok(None));
        assert_eq!(read(Kind::Byte, json!(-128)), Ok(Some(Scalar::Long(-128))));
        assert_eq!(read(Kind::Byte, json!(128)), Err("Value [128] is out of range for a byte".into()));
        assert!(read(Kind::Long, json!(u64::MAX)).is_err());
        assert_eq!(read(Kind::UnsignedLong, json!(u64::MAX)), Ok(Some(Scalar::UnsignedLong(u64::MAX))));
        assert!(read(Kind::UnsignedLong, json!(-1)).is_err());
        assert_eq!(read(Kind::Double, json!("1e3")), Ok(Some(Scalar::Double(1000.0))));
        assert!(read(Kind::Double, json!("NaN")).is_err());
        assert!(read(Kind::Double, json!("nan")).is_err());
        assert!(read(Kind::Long, json!(true)).is_err());
        assert_eq!(read(Kind::ScaledFloat, json!(1.239)), Ok(Some(Scalar::Double(1.24))));
        assert_eq!(read(Kind::Float, json!(1.1)), Ok(Some(Scalar::Double(f64::from(1.1f32)))));
        let strict = Reading { coerce: false, ..reading(Kind::Long) };
        assert!(strict.read(&json!("1")).is_err());
        assert!(strict.read(&json!(1.5)).is_err());
        assert_eq!(strict.read(&json!(1.0)), Ok(Some(Scalar::Long(1))));
    }

    #[test]
    fn numbers_to_look_for() {
        let byte = reading(Kind::Byte);
        assert_eq!(byte.wanted(&json!("5")), Ok(Some(Scalar::Long(5))));
        assert_eq!(byte.wanted(&json!(5.0)), Ok(Some(Scalar::Long(5))));
        assert_eq!(byte.wanted(&json!(5.5)), Ok(None));
        assert_eq!(byte.wanted(&json!(500)), Ok(None));
        assert!(byte.wanted(&json!("five")).is_err());
        // Only documents are held to `coerce`, and nothing holds this much.
        let strict = Reading { coerce: false, ..reading(Kind::Float) };
        assert_eq!(strict.wanted(&json!("5")), Ok(Some(Scalar::Double(5.0))));
        assert_eq!(strict.wanted(&json!(1e39)), Ok(None));
    }

    /// Which of `held` lie in the range with one end at `value`.
    fn within(kind: Kind, end: &str, value: Value, held: &[f64]) -> Result<Vec<f64>, String> {
        let (inclusive, upper) = (end.ends_with('e'), end.starts_with('l'));
        let bound = reading(kind).bound(&value, inclusive, upper)?;
        let number = |scalar: Scalar| match scalar {
            Scalar::Long(n) => n as f64,
            Scalar::UnsignedLong(n) => n as f64,
            Scalar::Double(n) => n,
            other => panic!("{other:?}"),
        };
        let Some(bound) = bound.map(|bound| bound.map(number)) else { return Ok(Vec::new()) };
        let range = if upper { (Bound::Unbounded, bound) } else { (bound, Bound::Unbounded) };
        Ok(held.iter().copied().filter(|n| std::ops::RangeBounds::contains(&range, n)).collect())
    }

    #[test]
    fn ends_of_ranges() {
        let all = [-128.0, 5.0, 127.0];
        for (end, value, wanted) in [
            ("gte", json!(5), &all[1..]),
            ("gt", json!(5), &all[2..]),
            ("gt", json!(4.5), &all[1..]),
            ("lte", json!(5.5), &all[..2]),
            ("lt", json!("5"), &all[..1]),
            ("gt", json!(127), &[]),
            ("lt", json!(-128), &[]),
            ("lt", json!(128), &all[..]),
            ("gte", json!(i32::MAX), &[]),
        ] {
            assert_eq!(within(Kind::Byte, end, value.clone(), &all).unwrap(), wanted, "{end} {value}");
        }
        assert!(within(Kind::Byte, "lt", json!(1i64 << 31), &all).is_err());
        for value in [json!(1e39), json!(-1e39), json!(u64::MAX)] {
            for end in ["gt", "gte", "lt", "lte"] {
                assert!(within(Kind::Long, end, value.clone(), &all).is_err(), "{end} {value}");
            }
        }
        let long = Reading { lenient: true, ..reading(Kind::Long) };
        assert_eq!(long.bound(&json!(1e39), false, false), Ok(None));
        assert_eq!(long.bound(&json!(1e39), true, true), Ok(Some(Bound::Included(Scalar::Long(i64::MAX)))));
        // Numbers without a sign are not held to their limits.
        for (end, value, found) in
            [("gt", 1e39, false), ("lt", 1e39, true), ("lt", -1e39, false), ("gt", -1e39, true)]
        {
            let some = within(Kind::UnsignedLong, end, json!(value), &[5.0]).unwrap();
            assert_eq!(!some.is_empty(), found, "{end} {value}");
        }
    }

    #[test]
    fn ends_of_ranges_are_not_rounded() {
        let cents = [0.07, 0.29, 1.23, 1.24];
        for (end, value, wanted) in [
            ("gte", 0.07, &cents[..]),
            ("gt", 0.07, &cents[1..]),
            ("lt", 0.29, &cents[..1]),
            ("gte", 1.234, &cents[3..]),
            ("lte", 1.226, &cents[..2]),
            ("lte", 1e300, &cents[..]),
        ] {
            let found = within(Kind::ScaledFloat, end, json!(value), &cents).unwrap();
            assert_eq!(found, wanted, "{end} {value}");
        }
        let zero = reading(Kind::ScaledFloat).wanted(&json!(-0.0)).unwrap();
        assert!(matches!(zero, Some(Scalar::Double(n)) if n.is_sign_positive()));
        let half = [to_half(1.1)];
        assert!(within(Kind::HalfFloat, "gte", json!(1.1), &half).unwrap().is_empty());
        assert_eq!(within(Kind::HalfFloat, "lte", json!(70000), &half).unwrap(), half);
        let float = [f64::from(1.1f32)];
        assert_eq!(within(Kind::Float, "gte", json!(1.1), &float).unwrap(), float);
        assert!(within(Kind::Float, "gt", json!(1.1), &float).unwrap().is_empty());
        assert_eq!(within(Kind::Float, "lte", json!(1e39), &float).unwrap(), float);
        assert!(within(Kind::Float, "gt", json!(1e39), &float).unwrap().is_empty());
    }

    #[test]
    fn nothing_is_beyond_the_last_address() {
        let ip = reading(Kind::Ip);
        let last = json!("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff");
        assert_eq!(ip.bound(&json!("::"), false, true), Ok(None));
        assert_eq!(ip.bound(&last, false, false), Ok(None));
        assert!(matches!(ip.bound(&last, true, false), Ok(Some(Bound::Included(_)))));
        assert!(matches!(ip.bound(&json!("::"), false, false), Ok(Some(Bound::Excluded(_)))));
    }

    #[test]
    fn half_precision() {
        for (given, held) in
            [(1.1, 1.099609375), (65504.0, 65504.0), (0.0, 0.0), (-2.5, -2.5), (6e-8, 5.960464477539063e-8)]
        {
            assert_eq!(to_half(given), held, "{given}");
        }
        assert!(to_half(70000.0).is_infinite());
    }

    #[test]
    fn halves_go_up() {
        let cents = reading(Kind::ScaledFloat);
        for (given, held) in [
            (0.005, 0.01),
            (-0.005, 0.0),
            (-2.675, -2.67),
            (-0.0051, -0.01),
            (0.004999999999999999, 0.0),
            (-1e-30, 0.0),
            (1e15, 1e15),
            (-1e300, -1e300),
        ] {
            assert_eq!(cents.round(given), held, "{given}");
            assert!(cents.round(given).is_sign_positive() || held < 0.0, "{given}");
        }
    }

    #[test]
    fn addresses() {
        assert_eq!(ip_text(parse_ip("192.168.0.1").unwrap()), "192.168.0.1");
        assert_eq!(ip_text(parse_ip("2001:DB8::1").unwrap()), "2001:db8::1");
        assert_eq!(parse_ip("::ffff:10.0.0.1"), parse_ip("10.0.0.1"));
        assert_eq!(parse_ip("10.0.0"), None);
    }
}
