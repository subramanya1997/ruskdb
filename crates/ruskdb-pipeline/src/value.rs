//! The values of a document while processors work on it, and their JSON.
//!
//! `serde_json::Value` would lose the order of keys, the digits of long
//! numbers and which decimals had only the precision of a `float`.

use std::fmt::Write;

use indexmap::IndexMap;
use ruskdb_common::Problem;

pub type Map = IndexMap<String, Value>;

/// Objects and arrays inside each other, in what is read and in what
/// processors build. Writing and dropping values takes stack for each.
pub const DEEP: usize = 128;

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i32),
    Long(i64),
    /// The digits of a whole number with more than 64 bits.
    Big(Box<str>),
    Float(f32),
    Double(f64),
    Str(String),
    List(Vec<Value>),
    Map(Map),
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Value::Str(text.to_string())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Value::Str(text)
    }
}

impl From<bool> for Value {
    fn from(truth: bool) -> Self {
        Value::Bool(truth)
    }
}

/// Whole numbers are as small as they can be, as JSON readers of Java have
/// them.
impl From<i64> for Value {
    fn from(number: i64) -> Self {
        i32::try_from(number).map_or(Value::Long(number), Value::Int)
    }
}

impl Value {
    /// The class Java has for it, which error messages name.
    pub fn class(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "java.lang.Boolean",
            Value::Int(_) => "java.lang.Integer",
            Value::Long(_) => "java.lang.Long",
            Value::Big(_) => "java.math.BigInteger",
            Value::Float(_) => "java.lang.Float",
            Value::Double(_) => "java.lang.Double",
            Value::Str(_) => "java.lang.String",
            Value::List(_) => "java.util.ArrayList",
            Value::Map(_) => "java.util.HashMap",
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Value::Map(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(number) => Some((*number).into()),
            Value::Long(number) => Some(*number),
            _ => None,
        }
    }

    /// Bytes it takes, roughly.
    pub fn weight(&self) -> usize {
        const SELF: usize = size_of::<Value>();
        SELF + match self {
            Value::Str(text) => text.len(),
            Value::Big(digits) => digits.len(),
            Value::List(items) => items.iter().map(Value::weight).sum(),
            Value::Map(map) => map.iter().map(|(key, value)| key.len() + 2 * SELF + value.weight()).sum(),
            _ => 0,
        }
    }

    /// Lists and maps inside each other, counting this one.
    pub fn depth(&self) -> usize {
        match self {
            Value::List(items) => 1 + items.iter().map(Value::depth).max().unwrap_or(0),
            Value::Map(map) => 1 + map.values().map(Value::depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    /// As Java shows it: `{a=1, b=[x, null]}`.
    pub fn show(&self) -> String {
        let mut out = String::new();
        self.show_to(&mut out);
        out
    }

    pub fn show_to(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
            Value::Int(number) => push(out, number),
            Value::Long(number) => push(out, number),
            Value::Big(digits) => out.push_str(digits),
            Value::Float(number) => out.push_str(&ruskdb_script::java_float(*number)),
            Value::Double(number) => out.push_str(&ruskdb_script::java_double(*number)),
            Value::Str(text) => out.push_str(text),
            Value::List(items) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    out.push_str(if at == 0 { "" } else { ", " });
                    item.show_to(out);
                }
                out.push(']');
            }
            Value::Map(map) => {
                out.push('{');
                for (at, (key, value)) in map.iter().enumerate() {
                    out.push_str(if at == 0 { "" } else { ", " });
                    out.push_str(key);
                    out.push('=');
                    value.show_to(out);
                }
                out.push('}');
            }
        }
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
            Value::Int(number) => push(out, number),
            Value::Long(number) => push(out, number),
            Value::Big(digits) => out.push_str(digits),
            Value::Float(number) if number.is_finite() => push(out, format_args!("{number:?}")),
            Value::Double(number) if number.is_finite() => push(out, format_args!("{number:?}")),
            Value::Float(_) | Value::Double(_) => write_text(&self.show(), out),
            Value::Str(text) => write_text(text, out),
            Value::List(items) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    out.push_str(if at == 0 { "" } else { "," });
                    item.write(out);
                }
                out.push(']');
            }
            Value::Map(map) => write_map(map, out),
        }
    }
}

fn push(out: &mut String, what: impl std::fmt::Display) {
    let _ = write!(out, "{what}");
}

pub fn write_map(map: &Map, out: &mut String) {
    out.push('{');
    write_members(map, out);
    out.push('}');
}

/// Writes `"a":1,"b":2`, after a comma if something else came before.
pub fn write_members<'a>(members: impl IntoIterator<Item = (&'a String, &'a Value)>, out: &mut String) {
    for (key, value) in members {
        if !out.ends_with('{') {
            out.push(',');
        }
        write_text(key, out);
        out.push(':');
        value.write(out);
    }
}

pub fn write_text(text: &str, out: &mut String) {
    out.push('"');
    escape(text, out);
    out.push('"');
}

/// Writes text as it stands between the quotes of a JSON string.
pub fn escape(text: &str, out: &mut String) {
    let mut from = 0;
    for (at, byte) in text.bytes().enumerate() {
        let short = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..0x20 => "",
            _ => continue,
        };
        out.push_str(&text[from..at]);
        match short {
            "" => push(out, format_args!("\\u{byte:04X}")),
            short => out.push_str(short),
        }
        from = at + 1;
    }
    out.push_str(&text[from..]);
}

/// Why text is not JSON, and where: from 1 on, in characters of the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub line: usize,
    pub column: usize,
    /// None if the text just ends.
    pub why: Option<String>,
}

impl Unreadable {
    /// What Elasticsearch says about such a text.
    pub fn of(self, text: &str) -> Problem {
        let (line, column) = (self.line, self.column);
        let shown: String = text.chars().take(500).collect();
        let place = format!("\n at [Source: (String)\"{shown}\"; line: {line}, column: {column}]");
        let (kinds, reason, cause) = match self.why {
            None => (
                ["x_content_e_o_f_exception", "json_e_o_f_exception"],
                "Unexpected end of file".to_string(),
                format!("Unexpected end-of-input{place}"),
            ),
            Some(why) => {
                let why = format!("{why}{place}");
                (["x_content_parse_exception", "json_parse_exception"], why.clone(), why)
            }
        };
        Problem::bad(kinds[0], format!("[{line}:{column}] {reason}")).because(Problem::bad(kinds[1], cause))
    }
}

/// Reads text that is one JSON value.
pub fn read(text: &str) -> Result<Value, Unreadable> {
    let (value, rest) = read_first(text, false)?;
    match rest.is_empty() {
        true => Ok(value),
        false => {
            let mut reader = Reader { text, at: text.len() - rest.len(), depth: 0, lenient: false };
            Err(reader.unexpected("expected nothing more"))
        }
    }
}

/// Reads one JSON value and returns what follows it. `lenient` lets the last
/// of several members with one name win. Nothing but space counts as null.
pub fn read_first(text: &str, lenient: bool) -> Result<(Value, &str), Unreadable> {
    let mut reader = Reader { text, at: 0, depth: 0, lenient };
    reader.space();
    if reader.at == text.len() {
        return Ok((Value::Null, ""));
    }
    let is_number = matches!(reader.peek(), Some(b'-' | b'0'..=b'9'));
    let value = reader.value()?;
    let next = reader.peek();
    if is_number && next.is_some_and(|next| !matches!(next, b' ' | b'\t' | b'\r' | b'\n')) {
        return Err(reader.unexpected("Expected space separating root-level values"));
    }
    reader.space();
    Ok((value, &text[reader.at..]))
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
    lenient: bool,
}

type Read<T> = Result<T, Unreadable>;

const TOKENS: &str = "JSON String, Number, Array, Object or token 'null', 'true' or 'false'";

impl<'a> Reader<'a> {
    #[cold]
    fn wrong<T>(&self, why: impl Into<String>) -> Read<T> {
        self.wrong_at(self.at, Some(why.into()))
    }

    #[cold]
    fn wrong_at<T>(&self, at: usize, why: Option<String>) -> Read<T> {
        let before = &self.text[..at];
        let line = before.rfind('\n').map_or(0, |at| at + 1);
        Err(Unreadable {
            line: before.matches('\n').count() + 1,
            column: before[line..].chars().count() + 1,
            why,
        })
    }

    #[cold]
    fn unexpected(&mut self, expected: &str) -> Unreadable {
        let error = match self.text[self.at..].chars().next() {
            None => self.wrong_at::<()>(self.at, None),
            Some(c) => self.wrong(format!("Unexpected character ('{c}' (code {})): {expected}", c as u32)),
        };
        error.unwrap_err()
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.peek() {
            self.at += 1;
        }
    }

    fn value(&mut self) -> Read<Value> {
        match self.peek() {
            Some(b'"') => self.string().map(Value::Str),
            Some(b'{') => self.nested(Self::object),
            Some(b'[') => self.nested(Self::array),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(byte) if byte.is_ascii_alphabetic() => self.word(),
            _ => Err(self.unexpected("expected a valid value")),
        }
    }

    fn nested(&mut self, read: fn(&mut Self) -> Read<Value>) -> Read<Value> {
        self.depth += 1;
        if self.depth > DEEP {
            return self.wrong(format!("objects and arrays are nested deeper than {DEEP} levels"));
        }
        self.at += 1;
        self.space();
        let value = read(self)?;
        self.depth -= 1;
        Ok(value)
    }

    fn array(&mut self) -> Read<Value> {
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Value::List(items));
        }
        loop {
            items.push(self.value()?);
            if self.is_last(b']')? {
                return Ok(Value::List(items));
            }
        }
    }

    fn object(&mut self) -> Read<Value> {
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Value::Map(map));
        }
        loop {
            if self.peek() != Some(b'"') {
                return Err(self.unexpected("was expecting double-quote to start field name"));
            }
            let key = self.string()?;
            if !self.lenient && map.contains_key(&key) {
                return self.wrong(format!("Duplicate field '{key}'"));
            }
            self.space();
            if self.peek() != Some(b':') {
                return Err(self.unexpected("was expecting a colon to separate field name and value"));
            }
            self.at += 1;
            self.space();
            let value = self.value()?;
            map.insert(key, value);
            if self.is_last(b'}')? {
                return Ok(Value::Map(map));
            }
        }
    }

    /// Reads a comma, or what ends the list or object.
    fn is_last(&mut self, end: u8) -> Read<bool> {
        self.space();
        match self.peek() {
            Some(byte) if byte == end => {
                self.at += 1;
                Ok(true)
            }
            Some(b',') => {
                self.at += 1;
                self.space();
                Ok(false)
            }
            _ => {
                let what = if end == b']' { "Array" } else { "Object" };
                Err(self.unexpected(&format!("was expecting comma to separate {what} entries")))
            }
        }
    }

    fn word(&mut self) -> Read<Value> {
        let rest = &self.text[self.at..];
        let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
        let value = match &rest[..end] {
            "null" => Value::Null,
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            word => {
                let shown: String = word.chars().take(256).collect();
                return self.wrong(format!("Unrecognized token '{shown}': was expecting ({TOKENS})"));
            }
        };
        self.at += end;
        Ok(value)
    }

    fn number(&mut self) -> Read<Value> {
        let start = self.at;
        let digits = |reader: &mut Self| {
            let from = reader.at;
            while let Some(b'0'..=b'9') = reader.peek() {
                reader.at += 1;
            }
            reader.at - from
        };
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let first = self.peek();
        let len = digits(self);
        if len == 0 {
            return Err(self.unexpected("expected digit (0-9) to follow minus sign, for valid numeric value"));
        }
        if len > 1 && first == Some(b'0') {
            return self.wrong("Invalid numeric value: Leading zeroes not allowed");
        }
        let mut whole = true;
        if self.peek() == Some(b'.') {
            whole = false;
            self.at += 1;
            if digits(self) == 0 {
                return Err(self.unexpected("Decimal point not followed by a digit"));
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            whole = false;
            self.at += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.at += 1;
            }
            if digits(self) == 0 {
                return Err(self.unexpected("Exponent indicator not followed by a digit"));
            }
        }
        if self.peek().is_some_and(|byte| byte.is_ascii_alphabetic()) {
            return Err(self.unexpected("Expected space separating root-level values"));
        }
        let text = &self.text[start..self.at];
        if whole {
            return Ok(match text.parse::<i64>() {
                Ok(_) if text == "-0" => Value::Int(0),
                Ok(number) => Value::from(number),
                Err(_) => Value::Big(text.into()),
            });
        }
        match text.parse::<f64>() {
            Ok(number) if number.is_finite() => Ok(Value::Double(number)),
            _ => self.wrong(format!("Numeric value ({text}) out of range")),
        }
    }

    fn string(&mut self) -> Read<String> {
        self.at += 1;
        let mut out = String::new();
        let mut from = self.at;
        loop {
            match self.peek() {
                None => return self.wrong_at(self.at, None),
                Some(b'"') => {
                    out.push_str(&self.text[from..self.at]);
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    out.push_str(&self.text[from..self.at]);
                    self.at += 1;
                    out.push(self.escaped()?);
                    from = self.at;
                }
                Some(byte @ 0..0x20) => {
                    return self.wrong(format!(
                        "Illegal unquoted character ((CTRL-CHAR, code {byte})): has to be escaped using \
                         backslash to be included in string value"
                    ));
                }
                Some(_) => self.at += 1,
            }
        }
    }

    fn escaped(&mut self) -> Read<char> {
        let c = match self.peek() {
            Some(b'n') => '\n',
            Some(b't') => '\t',
            Some(b'r') => '\r',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(c @ (b'"' | b'\\' | b'/')) => c.into(),
            Some(b'u') => {
                self.at += 1;
                let high = self.hex()?;
                if let Some(c) = char::from_u32(high) {
                    return Ok(c);
                }
                let paired = high < 0xDC00 && self.text[self.at..].starts_with("\\u");
                self.at += if paired { 2 } else { 0 };
                let low = if paired { self.hex()? } else { 0 };
                return match (0xDC00..0xE000).contains(&low) {
                    true => Ok(char::from_u32(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))
                        .unwrap_or(char::REPLACEMENT_CHARACTER)),
                    false => self.wrong("half of a surrogate pair stands alone"),
                };
            }
            _ => return Err(self.unexpected("Unrecognized character escape")),
        };
        self.at += 1;
        Ok(c)
    }

    fn hex(&mut self) -> Read<u32> {
        let digits = self.text.as_bytes().get(self.at..self.at + 4);
        let digits = digits.filter(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        let number =
            digits.and_then(|digits| u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok());
        match number {
            Some(number) => {
                self.at += 4;
                Ok(number)
            }
            None => self.wrong("expected a hex-digit for character escape sequence"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_comes_back_as_it_was() {
        for text in [
            r#"{"z":1,"a":[2147483648,-5,123456789012345678901234567890,1.5,1e+300,true,null],"b":{}}"#,
            r#""\"\\\n\r\t\b\f\u0001é/😀""#,
            "[]",
            "-7",
        ] {
            assert_eq!(read(text).unwrap().to_json().replace("e300", "e+300"), text);
        }
        assert_eq!(read(r#""\u00e9\ud83d\ude00\/""#).unwrap(), Value::from("é😀/"));
        assert_eq!(read(" 2.50 ").unwrap().to_json(), "2.5");
        assert_eq!(read(" ").unwrap(), Value::Null);
    }

    #[test]
    fn says_where_text_is_not_json() {
        for (text, line, column, why) in [
            ("[1", 1, 3, None),
            ("abc", 1, 1, Some("Unrecognized token 'abc'")),
            ("{a:1}", 1, 2, Some("Unexpected character ('a' (code 97)): was expecting double-quote")),
            ("{\"a\":1,\n\"a\":2}", 2, 4, Some("Duplicate field 'a'")),
            ("1 2", 1, 3, Some("Unexpected character ('2'")),
            ("01", 1, 3, Some("Invalid numeric value")),
            ("1.", 1, 3, None),
            ("1e999", 1, 6, Some("Numeric value")),
            (r#""\ud800x""#, 1, 8, Some("half of a surrogate pair")),
            (r#""\q""#, 1, 3, Some("Unexpected character ('q'")),
            ("\"é\n\"", 1, 3, Some("Illegal unquoted character")),
            ("[1}", 1, 3, Some("Unexpected character ('}' (code 125)): was expecting comma")),
        ] {
            let error = read(text).unwrap_err();
            assert_eq!((error.line, error.column), (line, column), "{text}");
            match why {
                Some(why) => assert!(error.why.as_deref().unwrap_or("").starts_with(why), "{error:?}"),
                None => assert_eq!(error.why, None),
            }
        }
        let deep = |levels| "[".repeat(levels) + &"]".repeat(levels);
        assert!(read(&deep(DEEP)).is_ok());
        assert!(read(&deep(DEEP + 1)).is_err());
        assert!(read(&"[".repeat(1_000_000)).is_err());
        assert_eq!(read_first(r#"{"a":1,"a":2} x"#, true).unwrap().1, "x");
    }

    #[test]
    fn shown_like_java() {
        let value = read(r#"{"a":[1,null,2.0,"x"],"b":{"c":true}}"#).unwrap();
        assert_eq!(value.show(), "{a=[1, null, 2.0, x], b={c=true}}");
        assert_eq!(Value::Double(1e20).show(), "1.0E20");
        assert_eq!(Value::Float(0.1).show(), "0.1");
        assert_eq!(Value::Double(f64::INFINITY).to_json(), "\"Infinity\"");
        assert_eq!((value.depth(), Value::Null.depth()), (2, 0));
    }
}
