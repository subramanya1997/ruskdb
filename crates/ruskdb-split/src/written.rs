//! Numbers as they are written in a document.
//!
//! Parsed, `1.10` and `1.1` are the same, and of a number with more than some
//! 17 digits not all are left. As the words of a keyword or text field they
//! count to the letter.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;

use serde_json::Value;

/// The numbers of one document, looked for once somebody asks.
pub(crate) struct Written<'a> {
    raw: &'a str,
    /// What `raw` was parsed to.
    document: &'a Value,
    numbers: OnceCell<Numbers<'a>>,
}

enum Numbers<'a> {
    /// By the bits of what they are parsed to, as long as equal ones are
    /// written the same.
    ByBits(HashMap<u64, &'a str>),
    /// By where in memory the parsed value is.
    ByPlace(HashMap<usize, &'a str>),
}

fn place_of(value: &Value) -> usize {
    std::ptr::from_ref(value) as usize
}

impl<'a> Written<'a> {
    pub fn new(raw: &'a str, document: &'a Value) -> Self {
        Self { raw, document, numbers: OnceCell::new() }
    }

    /// How the document writes a number that is not a plain whole one. The
    /// value has to be that in the document and not a copy.
    pub fn number(&self, value: &Value) -> Option<&'a str> {
        let find = || match numbers(self.raw) {
            Some(numbers) => Numbers::ByBits(numbers),
            None => Numbers::ByPlace(places(self.raw, self.document)),
        };
        match self.numbers.get_or_init(find) {
            Numbers::ByBits(numbers) => numbers.get(&value.as_f64()?.to_bits()).copied(),
            Numbers::ByPlace(numbers) => numbers.get(&place_of(value)).copied(),
        }
    }

    /// `[1:9] `, where the value at a path starts. Nothing if it is not found.
    pub fn place(&self, path: &str) -> String {
        line_and_column(self.raw, path)
            .map(|(line, column)| format!("[{line}:{column}] "))
            .unwrap_or_default()
    }

    /// A value as a word, numbers as they are written if `exact`. `None` for
    /// what cannot be one.
    pub fn word<'v>(&self, value: &'v Value, exact: bool) -> Option<Cow<'v, str>>
    where
        'a: 'v,
    {
        match value {
            Value::String(text) => Some(text.as_str().into()),
            Value::Number(_) | Value::Bool(_) => {
                let written = if value.is_f64() && exact { self.number(value) } else { None };
                Some(written.map_or_else(|| value.to_string().into(), Cow::Borrowed))
            }
            _ => None,
        }
    }
}

/// Whether a number in JSON is one that is parsed to a float. That is done
/// the way documents are parsed, which may be off by a bit.
fn float(text: &str) -> Option<f64> {
    let is_float = text.parse::<i64>().is_err() || text == "-0";
    is_float.then(|| serde_json::from_str::<f64>(text).ok()).flatten()
}

fn is_of_number(byte: &u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
}

/// Where the string that begins at `at` ends.
pub(crate) fn end_of_string(bytes: &[u8], at: usize) -> usize {
    let mut at = at + 1;
    while at < bytes.len() && bytes[at] != b'"' {
        at += if bytes[at] == b'\\' { 2 } else { 1 };
    }
    (at + 1).min(bytes.len())
}

/// The line and the column of the first value in a JSON text whose keys,
/// with dots between them, make this path.
fn line_and_column(raw: &str, path: &str) -> Option<(usize, usize)> {
    let bytes = raw.as_bytes();
    // The path of each object or list around, and whether keys come next.
    let mut around: Vec<(String, bool)> = Vec::new();
    let mut here = String::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            open @ (b'{' | b'[') => around.push((here.clone(), open == b'{')),
            b'}' | b']' => here = around.pop()?.0,
            b'"' => {
                let end = end_of_string(bytes, at);
                let next = end + bytes[end..].iter().take_while(|byte| byte.is_ascii_whitespace()).count();
                if let (Some((parent, true)), Some(b':')) = (around.last(), bytes.get(next)) {
                    let key: String = serde_json::from_str(&raw[at..end]).ok()?;
                    here = if parent.is_empty() { key } else { format!("{parent}.{key}") };
                    let value = next + 1;
                    let value =
                        value + bytes[value..].iter().take_while(|byte| byte.is_ascii_whitespace()).count();
                    if here == path {
                        let line_start = raw[..value].rfind('\n').map_or(0, |at| at + 1);
                        let line = raw[..value].matches('\n').count() + 1;
                        return Some((line, raw[line_start..value].chars().count() + 1));
                    }
                    // Nothing in there can have the path.
                    at = value;
                    continue;
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The numbers in a JSON text that are not plain whole ones. `None` if one is
/// written in several ways.
fn numbers(raw: &str) -> Option<HashMap<u64, &str>> {
    let bytes = raw.as_bytes();
    let mut found = HashMap::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => at = end_of_string(bytes, at),
            b'-' | b'0'..=b'9' => {
                let end = at + bytes[at..].iter().take_while(|byte| is_of_number(byte)).count();
                let text = &raw[at..end];
                if let Some(number) = float(text)
                    && *found.entry(number.to_bits()).or_insert(text) != text
                {
                    return None;
                }
                at = end;
            }
            _ => at += 1,
        }
    }
    Some(found)
}

/// The same by the places of the values that the text was parsed to.
fn places<'a>(raw: &'a str, document: &Value) -> HashMap<usize, &'a str> {
    let mut walk = Walk { raw, at: 0, found: HashMap::new() };
    walk.value(Some(document));
    walk.found
}

/// Goes through a text and what it was parsed to side by side.
struct Walk<'a> {
    raw: &'a str,
    at: usize,
    found: HashMap<usize, &'a str>,
}

impl<'a> Walk<'a> {
    /// The next byte that is no space.
    fn next(&mut self) -> Option<u8> {
        let rest = &self.raw.as_bytes()[self.at.min(self.raw.len())..];
        self.at += rest.iter().take_while(|byte| byte.is_ascii_whitespace()).count();
        self.raw.as_bytes().get(self.at).copied()
    }

    /// Takes the value that comes next. There is no `value` to one that was
    /// given up for a later one with the same key.
    fn value(&mut self, value: Option<&Value>) {
        match self.next() {
            Some(b'{') => {
                self.at += 1;
                while let Some(byte) = self.next().filter(|byte| matches!(byte, b'"' | b',')) {
                    if byte == b',' {
                        self.at += 1;
                        continue;
                    }
                    let end = end_of_string(self.raw.as_bytes(), self.at);
                    let key = serde_json::from_str::<Cow<'_, str>>(&self.raw[self.at..end]);
                    self.at = end;
                    // The colon.
                    self.next();
                    self.at += 1;
                    self.value(key.ok().and_then(|key| value?.as_object()?.get(&*key)));
                }
                self.at += 1;
            }
            Some(b'[') => {
                self.at += 1;
                let mut items = value.and_then(Value::as_array).into_iter().flatten();
                while let Some(byte) = self.next().filter(|byte| *byte != b']') {
                    match byte {
                        b',' => self.at += 1,
                        _ => self.value(items.next()),
                    }
                }
                self.at += 1;
            }
            Some(b'"') => self.at = end_of_string(self.raw.as_bytes(), self.at),
            Some(_) => {
                let rest = &self.raw[self.at..];
                let end = rest.bytes().take_while(|byte| !b",]} \n\r\t".contains(byte)).count().max(1);
                if let Some(value) = value.filter(|value| value.is_f64()) {
                    self.found.insert(place_of(value), &rest[..end]);
                }
                self.at += end;
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_found_by_their_path() {
        let raw =
            "{\"a\":[{\"x\":{\"b\":1}},{\"b\":2}], \"c.d\":{\"e\\u0066\":\"c:d\",\"é\":\n \"\", \"g\" : 3}}";
        let places = [
            ("a", Some((1, 6))),
            ("a.b", Some((1, 26))),
            ("a.x.b", Some((1, 17))),
            ("c.d", Some((1, 37))),
            ("c.d.ef", Some((1, 48))),
            ("c.d.é", Some((2, 2))),
            ("c.d.g", Some((2, 12))),
            ("b", None),
            ("c", None),
        ];
        for (path, found) in places {
            assert_eq!(line_and_column(raw, path), found, "{path}");
        }
        for broken in ["{\"a", "{\"a\\", "}", "{\"a\":", "[\"a\"", "{\"a\"  "] {
            assert_eq!(line_and_column(broken, "b"), None, "{broken}");
        }
    }

    #[test]
    fn numbers_are_found_outside_of_strings() {
        let raw =
            r#"{"a 7.70":"\" 8.80 \\","b":[1.10,1.10,-0,1E5,12,{"c":100000000000000000000000}],"d":2.50}"#;
        let document = serde_json::from_str(raw).unwrap();
        let written = Written::new(raw, &document);
        for (number, text) in [
            (1.1, Some("1.10")),
            (-0.0, Some("-0")),
            (1e5, Some("1E5")),
            (1e23, Some("100000000000000000000000")),
            (2.5, Some("2.50")),
            (12.0, None),
            (7.7, None),
            (8.8, None),
        ] {
            assert_eq!(written.number(&number.into()), text, "{number}");
        }
    }

    #[test]
    fn equal_numbers_may_be_written_in_several_ways() {
        let raw = r#" { "a" : 1.50, "b\u0022\\":[ 1.5,[{"c]":1.500 } ], "1.5", true, 2, -0.0,-0 ], "d":{"e": 1.5e0},
            "d":{"e":15E-1,"é":[ ] } , "n":null, "z":100.0,"y":1e2}"#;
        let document: Value = serde_json::from_str(raw).unwrap();
        let written = Written::new(raw, &document);
        for (path, text) in [
            ("/a", "1.50"),
            ("/b\"\\/0", "1.5"),
            ("/b\"\\/1/0/c]", "1.500"),
            ("/b\"\\/2", "1.5"),
            ("/b\"\\/3", "true"),
            ("/b\"\\/4", "2"),
            ("/b\"\\/5", "-0.0"),
            ("/b\"\\/6", "-0"),
            ("/d/e", "15E-1"),
            ("/z", "100.0"),
            ("/y", "1e2"),
        ] {
            let word = written.word(document.pointer(path).unwrap(), true);
            assert_eq!(word.as_deref(), Some(text), "{path}");
        }
    }
}
