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
    /// By the bits of what they are parsed to.
    numbers: OnceCell<HashMap<u64, &'a str>>,
}

impl<'a> Written<'a> {
    pub fn new(raw: &'a str) -> Self {
        Self { raw, numbers: OnceCell::new() }
    }

    /// How the document writes this number. If it does so in several ways,
    /// the first.
    pub fn number(&self, number: f64) -> Option<&'a str> {
        self.numbers.get_or_init(|| numbers(self.raw)).get(&number.to_bits()).copied()
    }

    /// `[1:9] `, where the value at a path starts. Nothing if it is not found.
    pub fn place(&self, path: &str) -> String {
        place(self.raw, path).map(|(line, column)| format!("[{line}:{column}] ")).unwrap_or_default()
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
                let number = value.as_f64().filter(|_| value.is_f64() && exact);
                let written = number.and_then(|number| self.number(number));
                Some(written.map_or_else(|| value.to_string().into(), Cow::Borrowed))
            }
            _ => None,
        }
    }
}

/// Where the text of a string ends that starts here, with its quotes.
fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    while at < bytes.len() && bytes[at] != b'"' {
        at += if bytes[at] == b'\\' { 2 } else { 1 };
    }
    (at + 1).min(bytes.len())
}

/// The line and the column of the first value in a JSON text whose keys,
/// with dots between them, make this path.
fn place(raw: &str, path: &str) -> Option<(usize, usize)> {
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
                let end = string_end(bytes, at);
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

/// The numbers in a JSON text that are not plain whole ones.
fn numbers(raw: &str) -> HashMap<u64, &str> {
    let bytes = raw.as_bytes();
    let mut found = HashMap::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => at = string_end(bytes, at),
            b'-' | b'0'..=b'9' => {
                let digit = |byte: &u8| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E');
                let end = at + bytes[at..].iter().take_while(|byte| digit(byte)).count();
                let text = &raw[at..end];
                // Parsed the way documents are, which may be off by a bit.
                if (text.parse::<i64>().is_err() || text == "-0")
                    && let Ok(number) = serde_json::from_str::<f64>(text)
                {
                    found.entry(number.to_bits()).or_insert(text);
                }
                at = end;
            }
            _ => at += 1,
        }
    }
    found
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
            assert_eq!(place(raw, path), found, "{path}");
        }
        for broken in ["{\"a", "{\"a\\", "}", "{\"a\":", "[\"a\"", "{\"a\"  "] {
            assert_eq!(place(broken, "b"), None, "{broken}");
        }
    }

    #[test]
    fn numbers_are_found_outside_of_strings() {
        let raw =
            r#"{"a 7.70":"\" 8.80 \\","b":[1.10,1.1,-0,1E5,12,{"c":100000000000000000000000}],"d":2.50}"#;
        let written = Written::new(raw);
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
            assert_eq!(written.number(number), text, "{number}");
        }
    }
}
