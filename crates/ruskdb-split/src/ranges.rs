//! Ranges as the values of a field. Both ends are held as whole numbers that
//! are ordered like what they stand for, in a column each.

use std::net::Ipv6Addr;

use ruskdb_common::{Kind, java_text};
use ruskdb_dates::{DateFormat, to_millis};
use serde_json::{Value, json};

use crate::values::{Reading, Scalar, ip_text, parse_ip};

const NANOS: i128 = 1_000_000;

/// All that lies from one place to another, with both. An open end is at the
/// last place that the type has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span {
    pub from: i128,
    pub to: i128,
}

/// An end that a query or a document names, and whether it is included.
pub type End = Option<(i128, bool)>;

/// The place of a number with a fraction: that of a larger one is larger.
pub(crate) fn place_of(number: f64) -> i128 {
    // There is no zero below zero.
    let bits = (number + 0.0).to_bits() as i64;
    (bits ^ (((bits >> 63) as u64) >> 1) as i64).into()
}

fn number_at(place: i128) -> f64 {
    let bits = place as i64;
    f64::from_bits((bits ^ (((bits >> 63) as u64) >> 1) as i64) as u64)
}

pub fn place_of_ip(ip: Ipv6Addr) -> i128 {
    (ip.to_bits() ^ (1 << 127)) as i128
}

pub fn ip_at(place: i128) -> Ipv6Addr {
    Ipv6Addr::from_bits(place as u128 ^ (1 << 127))
}

/// These are the ways to read an end of a range, see [`Reading::ends`].
impl Reading {
    /// Everything that the type of the ends has.
    pub fn everything(&self) -> Span {
        let (from, to) = match self.kind {
            Kind::Integer => (i32::MIN.into(), i32::MAX.into()),
            Kind::Double | Kind::Float => (place_of(f64::NEG_INFINITY), place_of(f64::INFINITY)),
            Kind::Ip => (i128::MIN, i128::MAX),
            _ => (i64::MIN.into(), i64::MAX.into()),
        };
        Span { from, to }
    }

    /// What a place stands for on a scale of numbers, on which dates are
    /// milliseconds.
    pub fn number_at(&self, place: i128) -> f64 {
        match self.kind {
            Kind::Double | Kind::Float => number_at(place),
            _ => place as f64,
        }
    }

    /// The place next to another. There may be none at the very end.
    fn next_to(&self, place: i128, up: bool) -> Option<i128> {
        let step = |number: f64, float: f32| match (self.kind, up) {
            (Kind::Float, true) => float.next_up().into(),
            (Kind::Float, false) => float.next_down().into(),
            (_, true) => number.next_up(),
            (_, false) => number.next_down(),
        };
        match self.kind {
            Kind::Double | Kind::Float => {
                let number = number_at(place);
                Some(place_of(step(number, number as f32)))
            }
            _ => place.checked_add(if up { 1 } else { -1 }),
        }
    }

    /// All between two ends. `None` if there is nothing.
    pub fn between(&self, from: End, to: End) -> Option<Span> {
        let all = self.everything();
        let place = |end: End, open: i128, up: bool| match end {
            None => Some(open),
            Some((place, true)) => Some(place),
            Some((place, false)) => self.next_to(place, up),
        };
        let span = Span { from: place(from, all.from, true)?, to: place(to, all.to, false)? };
        (span.from <= span.to).then_some(span)
    }

    /// The place as a value. An open end has none.
    fn at(&self, place: i128, format: &DateFormat) -> Value {
        let all = self.everything();
        match self.kind {
            _ if place == all.from || place == all.to => Value::Null,
            Kind::Double => number_at(place).into(),
            Kind::Float => float_value(number_at(place)),
            Kind::Date => {
                format.format(place * NANOS, None).map_or_else(|_| (place as i64).into(), Value::from)
            }
            Kind::Ip => ip_text(ip_at(place)).into(),
            _ => (place as i64).into(),
        }
    }

    /// A range the way its columns have it.
    pub fn show_span(&self, span: Span, format: &DateFormat) -> Value {
        json!({ "gte": self.at(span.from, format), "lte": self.at(span.to, format) })
    }

    /// A place for messages.
    fn name_of(&self, place: i128) -> String {
        match self.kind {
            Kind::Double | Kind::Float => java_text(&number_at(place).into()),
            Kind::Ip => ip_text(ip_at(place)),
            _ => place.to_string(),
        }
    }

    /// Why nothing lies between two ends, if a query has them the wrong way
    /// round. That one leaves out what the other has is no mistake.
    pub fn check_order(&self, from: End, to: End) -> Result<(), String> {
        match (from, to) {
            (Some((from, _)), Some((to, _))) if from > to => Err(format!(
                "Range query `from` value ({}) is greater than `to` value ({})",
                self.name_of(from),
                self.name_of(to)
            )),
            _ => Ok(()),
        }
    }

    /// The end that a query names, on a field without dates.
    pub fn asked_end(&self, value: &Value) -> Result<i128, String> {
        match self.kind {
            Kind::Integer | Kind::Long => self.whole_end(value),
            Kind::Ip => {
                let text = java_text(value);
                let ip = parse_ip(&text).ok_or_else(|| format!("'{text}' is not an IP string literal."))?;
                Ok(place_of_ip(ip))
            }
            _ => match self.read(value)? {
                Some(Scalar::Double(number)) => Ok(place_of(number)),
                _ => Err(format!("For input string: \"{}\"", java_text(value))),
            },
        }
    }

    /// The end that a document has.
    fn end(&self, value: &Value, round_up: bool) -> Result<i128, String> {
        if self.kind == Kind::Date {
            let text = match value {
                Value::Array(_) | Value::Object(_) => {
                    return Err("Cannot parse object or array as a date value".into());
                }
                value => java_text(value),
            };
            if text.starts_with("now") {
                return Err("a document cannot have a date relative to now".into());
            }
            let nanos = self.format.date_math(&text, 0, None, round_up).map_err(|why| why.to_string())?;
            return to_millis(nanos).map(i128::from).map_err(|why| why.to_string());
        }
        match self.read(value)? {
            Some(Scalar::Long(n)) => Ok(n.into()),
            Some(Scalar::Double(n)) => Ok(place_of(n)),
            Some(Scalar::Ip(ip)) => Ok(place_of_ip(ip)),
            _ => Err("empty String".into()),
        }
    }

    /// The range that a document has.
    pub(crate) fn span(&self, value: &Value) -> Result<Span, String> {
        let object = match (value, self.kind) {
            (Value::Object(object), _) => object,
            (Value::String(text), Kind::Ip) => return network(text),
            (other, _) => return Err(format!("expected an object but got [{}]", java_text(other))),
        };
        let (mut from, mut to) = (None, None);
        for (name, value) in object {
            let (end, included, is_upper) = match name.as_str() {
                "gte" => (&mut from, true, false),
                "gt" => (&mut from, false, false),
                "lte" => (&mut to, true, true),
                "lt" => (&mut to, false, true),
                _ => return Err(format!("unknown parameter [{name}] in a range")),
            };
            if end.is_some() {
                let which = if is_upper { "[lte] and [lt]" } else { "[gte] and [gt]" };
                return Err(format!("a range cannot have both {which}"));
            }
            if !value.is_null() {
                // What leaves out a day leaves out all of it.
                *end = Some((self.end(value, included == is_upper)?, included));
            } else if !included {
                // More than the least there is.
                let all = self.everything();
                *end = Some((if is_upper { all.to } else { all.from }, false));
            }
        }
        self.between(from, to).ok_or_else(|| {
            let name = |end: End, open| end.map_or(open, |(place, _)| place);
            let all = self.everything();
            let (from, to) = (self.name_of(name(from, all.from)), self.name_of(name(to, all.to)));
            format!("min value ({from}) is greater than max value ({to}), or they leave out each other")
        })
    }

    /// The ends of a range as they are given, each written as the field has
    /// it.
    pub fn show_given(&self, value: &Value, format: &DateFormat) -> Result<Value, String> {
        self.span(value)?;
        let Value::Object(object) = value else { return Ok(value.clone()) };
        let show = |(name, value): (&String, &Value)| {
            // Not rounded: this shows what was said, not what it means.
            let shown = if value.is_null() { Value::Null } else { self.at(self.end(value, false)?, format) };
            Ok((name.clone(), shown))
        };
        object.iter().map(show).collect::<Result<_, String>>().map(Value::Object)
    }

    /// The same as text, as fields that are stored give it back.
    pub fn show_stored(&self, value: &Value) -> Result<String, String> {
        let span = self.span(value)?;
        let has = |name: &str| value.get(name).is_some();
        let (from, to) = (has("gt"), has("lt"));
        // As they were before the ends that are left out were taken off.
        let from_at = if from { self.next_to(span.from, false) } else { None }.unwrap_or(span.from);
        let to_at = if to { self.next_to(span.to, true) } else { None }.unwrap_or(span.to);
        let (left, right) = (if from { '(' } else { '[' }, if to { ')' } else { ']' });
        Ok(format!("{left}{} : {}{right}", self.name_of(from_at), self.name_of(to_at)))
    }
}

/// With as many digits as a number of 32 bits needs.
pub(crate) fn float_value(number: f64) -> Value {
    (number as f32).to_string().parse::<f64>().unwrap_or(number).into()
}

/// The addresses of a network such as `10.0.0.0/8`.
fn network(text: &str) -> Result<Span, String> {
    let Some((address, bits)) = text.split_once('/') else {
        return Err(format!("Expected [ip/prefix] but was [{text}]"));
    };
    let ip = parse_ip(address).ok_or_else(|| format!("'{address}' is not an IP string literal."))?;
    // IPv4 addresses are held inside IPv6.
    let (inside, most) = if address.contains(':') { (0, 128) } else { (96, 32) };
    let Some(bits) = bits.parse::<u32>().ok().filter(|bits| *bits <= most) else {
        return Err(format!(
            "Illegal prefix length [{bits}] in [{text}]. Must be 0-32 for IPv4 ranges, 0-128 for IPv6 ranges"
        ));
    };
    let host = u128::MAX.checked_shr(inside + bits).unwrap_or(0);
    let ip = ip.to_bits();
    let place = |bits| place_of_ip(Ipv6Addr::from_bits(bits));
    Ok(Span { from: place(ip & !host), to: place(ip | host) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DocMapper;
    use ruskdb_common::{IndexConfig, Mapping};

    /// How the ends of a range of this type are read.
    fn ends(kind: &str) -> Reading {
        let mapping = json!({ "properties": { "r": { "type": kind } } });
        let mapping = Mapping::from_request(&mapping).unwrap();
        let config = IndexConfig { mapping, ..ruskdb_testkit::index_config("i", &[], None) };
        let mapper = DocMapper::new(&config).unwrap();
        *mapper.mapped("r").unwrap().reading().ends.clone().unwrap()
    }

    /// What is held of a range, as it is shown.
    fn held(kind: &str, range: Value) -> Result<Value, String> {
        let ends = ends(kind);
        ends.span(&range).map(|span| ends.show_span(span, &ends.format))
    }

    #[test]
    fn places_are_ordered_like_numbers() {
        let numbers = [f64::NEG_INFINITY, -1e300, -1.0, -5e-324, 0.0, 5e-324, 1.0, 1.5, f64::INFINITY];
        assert!(numbers.map(place_of).is_sorted_by(|a, b| a < b));
        assert_eq!(numbers.map(|number| number_at(place_of(number))), numbers);
        assert_eq!(place_of(-0.0), place_of(0.0));
        let addresses = ["::", "::1", "10.0.0.1", "10.0.0.2", "7fff::", "8000::", "ffff::"];
        let places = addresses.map(|text| place_of_ip(parse_ip(text).unwrap()));
        assert!(places.is_sorted_by(|a, b| a < b));
        assert_eq!(places.map(|place| ip_text(ip_at(place))), addresses);
    }

    #[test]
    fn ends_that_are_left_out_are_taken_off() {
        for (kind, range, wanted) in [
            ("integer_range", json!({ "gt": 1, "lt": 5 }), json!({ "gte": 2, "lte": 4 })),
            ("integer_range", json!({ "gte": "1.9", "lte": null }), json!({ "gte": 1, "lte": null })),
            ("integer_range", json!({}), json!({ "gte": null, "lte": null })),
            ("long_range", json!({ "gt": null, "lte": 5 }), json!({ "gte": i64::MIN + 1, "lte": 5 })),
            ("ip_range", json!({ "gt": null, "lte": "::5" }), json!({ "gte": "::1", "lte": "::5" })),
            (
                "long_range",
                json!({ "gt": 9007199254740993_i64 }),
                json!({ "gte": 9007199254740994_i64, "lte": null }),
            ),
            (
                "double_range",
                json!({ "gte": 0.5, "lt": 1 }),
                json!({ "gte": 0.5, "lte": 1.0_f64.next_down() }),
            ),
            ("float_range", json!({ "gte": 1.1, "lte": 2.2 }), json!({ "gte": 1.1, "lte": 2.2 })),
            (
                "date_range",
                json!({ "gt": "2024-01-01", "lte": "2024-02-29" }),
                json!({ "gte": "2024-01-02T00:00:00.000Z", "lte": "2024-02-29T23:59:59.999Z" }),
            ),
            ("ip_range", json!("10.1.2.3/16"), json!({ "gte": "10.1.0.0", "lte": "10.1.255.255" })),
            ("ip_range", json!({ "gt": "10.0.0.255" }), json!({ "gte": "10.0.1.0", "lte": null })),
        ] {
            assert_eq!(held(kind, range.clone()), Ok(wanted), "{kind} {range}");
        }
    }

    #[test]
    fn what_is_no_range_is_refused() {
        for (kind, range) in [
            ("integer_range", json!({ "gte": 5, "lte": 1 })),
            ("integer_range", json!({ "gt": 5, "lt": 6 })),
            ("integer_range", json!({ "gt": i32::MAX })),
            ("long_range", json!({ "lt": i64::MIN })),
            ("integer_range", json!({ "gte": i64::MAX })),
            ("integer_range", json!({ "gte": 1, "gt": 0 })),
            ("integer_range", json!({ "from": 1 })),
            ("integer_range", json!({ "gte": [1] })),
            ("integer_range", json!(5)),
            ("double_range", json!({ "gte": "NaN" })),
            ("date_range", json!({ "gte": "now" })),
            ("ip_range", json!("10.0.0.0/33")),
            ("ip_range", json!("10.0.0.0")),
            ("ip_range", json!({ "gt": "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff" })),
        ] {
            assert!(held(kind, range.clone()).is_err(), "{kind} {range}");
        }
    }
}
