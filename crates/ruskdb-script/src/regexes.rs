//! Java's regular expressions on top of the `regex` crate, which matches in
//! linear time and so knows neither lookaround nor back references.

use std::sync::Arc;

use regex::{Regex, RegexBuilder};

use crate::text::Out;
use crate::types::{self, ClassId};
use crate::value::{Object, Value};

pub(crate) struct Pattern {
    pub source: String,
    pub flags: i32,
    regex: Regex,
    /// The same, tied to both ends of the text.
    whole: Regex,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}/", self.source)
    }
}

// The values Java gives its flags.
pub(crate) const UNIX_LINES: i32 = 1;
pub(crate) const CASE_INSENSITIVE: i32 = 2;
pub(crate) const COMMENTS: i32 = 4;
pub(crate) const MULTILINE: i32 = 8;
pub(crate) const LITERAL: i32 = 16;
pub(crate) const DOTALL: i32 = 32;
pub(crate) const UNICODE_CASE: i32 = 64;
pub(crate) const CANON_EQ: i32 = 128;
pub(crate) const UNICODE_CLASS: i32 = 256;

/// A compiled pattern may take this many bytes.
const SIZE_LIMIT: usize = 2 << 20;

/// The flags behind a literal such as `/a/im`.
pub(crate) fn read_flags(letters: &str) -> Result<i32, char> {
    letters.chars().try_fold(0, |flags, letter| {
        let flag = match letter {
            'c' => CANON_EQ,
            'i' => CASE_INSENSITIVE,
            'l' => LITERAL,
            'm' => MULTILINE,
            's' => DOTALL,
            'U' => UNICODE_CLASS,
            'u' => UNICODE_CASE,
            'x' => COMMENTS,
            other => return Err(other),
        };
        Ok(flags | flag)
    })
}

impl Pattern {
    pub fn new(source: &str, flags: i32) -> Result<Arc<Pattern>, String> {
        let inner = if flags & LITERAL != 0 { regex::escape(source) } else { translate(source)? };
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(flags & CASE_INSENSITIVE != 0)
                .multi_line(flags & MULTILINE != 0)
                .dot_matches_new_line(flags & DOTALL != 0)
                .ignore_whitespace(flags & COMMENTS != 0)
                .size_limit(SIZE_LIMIT)
                .nest_limit(100)
                .build()
                .map_err(|e| e.to_string())
        };
        // A comment at the end of the pattern must not swallow the rest.
        let end = if flags & COMMENTS != 0 { "\n" } else { "" };
        let regex = build(&inner)?;
        let whole = build(&format!(r"\A(?:{inner}{end})\z"))?;
        Ok(Arc::new(Pattern { source: source.to_string(), flags, regex, whole }))
    }

    pub fn finds(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }

    pub fn matches(&self, text: &str) -> bool {
        self.whole.is_match(text)
    }

    pub fn regex(&self) -> &Regex {
        &self.regex
    }

    pub fn whole(&self) -> &Regex {
        &self.whole
    }
}

/// Rewrites what Java spells differently. Its `\d`, `\w`, `\s` and `\b` only
/// know ASCII.
fn translate(source: &str) -> Result<String, String> {
    let mut out = String::with_capacity(source.len() + 16);
    let mut chars = source.chars().peekable();
    let mut in_class = 0;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(escaped) = chars.next() else { return Err("a pattern ends in a backslash".to_string()) };
                match escaped {
                    'Q' => quote(&mut chars, &mut out),
                    'd' if in_class > 0 => out.push_str("0-9"),
                    'w' if in_class > 0 => out.push_str("a-zA-Z0-9_"),
                    's' if in_class > 0 => out.push_str(r" \t\n\x0B\x0C\r"),
                    'h' if in_class > 0 => out.push_str(r" \t\x{A0}"),
                    'd' => out.push_str("[0-9]"),
                    'D' => out.push_str("[^0-9]"),
                    'w' => out.push_str("[a-zA-Z0-9_]"),
                    'W' => out.push_str("[^a-zA-Z0-9_]"),
                    's' => out.push_str(r"[ \t\n\x0B\x0C\r]"),
                    'S' => out.push_str(r"[^ \t\n\x0B\x0C\r]"),
                    'h' => out.push_str(r"[ \t\x{A0}]"),
                    'R' => out.push_str(r"(?:\r\n|[\n\x0B\x0C\r\x{85}\x{2028}\x{2029}])"),
                    'b' => out.push_str(r"(?-u:\b)"),
                    'Z' => out.push_str(r"\n?\z"),
                    'e' => out.push_str(r"\x1B"),
                    '0' => octal(&mut chars, &mut out),
                    '1'..='9' => return Err("back references are not supported".to_string()),
                    'k' => return Err("back references are not supported".to_string()),
                    'G' => return Err(r"\G is not supported".to_string()),
                    'p' | 'P' => property(escaped, &mut chars, &mut out)?,
                    'u' => {
                        let digits: String = chars.by_ref().take(4).collect();
                        out.push_str(&format!(r"\x{{{digits}}}"));
                    }
                    // Java allows any other sign to be escaped.
                    other if other.is_ascii_alphanumeric() => out.extend(['\\', other]),
                    other => out.push_str(&regex::escape(&other.to_string())),
                }
            }
            '[' => {
                in_class += 1;
                out.push(c);
            }
            ']' if in_class > 0 => {
                in_class -= 1;
                out.push(c);
            }
            '(' if in_class == 0 && chars.peek() == Some(&'?') => group(&mut chars, &mut out)?,
            '*' | '+' | '?' | '}' if in_class == 0 => {
                out.push(c);
                if chars.peek() == Some(&'+') {
                    return Err("possessive quantifiers are not supported".to_string());
                }
            }
            // `--` and `~~` mean nothing special in Java.
            '-' | '~' if in_class > 0 && chars.peek() == Some(&c) => out.extend(['\\', c]),
            _ => out.push(c),
        }
    }
    Ok(out)
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// `\Q...\E`
fn quote(chars: &mut Chars, out: &mut String) {
    let mut literal = String::new();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'E') {
            chars.next();
            break;
        }
        literal.push(c);
    }
    out.push_str(&regex::escape(&literal));
}

/// `\0101`
fn octal(chars: &mut Chars, out: &mut String) {
    let mut value = 0;
    for _ in 0..3 {
        match chars.peek().and_then(|c| c.to_digit(8)) {
            Some(digit) if value * 8 + digit < 256 => value = value * 8 + digit,
            _ => break,
        }
        chars.next();
    }
    out.push_str(&format!(r"\x{{{value:x}}}"));
}

/// Groups beginning with `(?`.
fn group(chars: &mut Chars, out: &mut String) -> Result<(), String> {
    let rest: String = chars.clone().skip(1).take(2).collect();
    if rest.starts_with(['=', '!']) || rest.starts_with("<=") || rest.starts_with("<!") {
        return Err("lookahead and lookbehind are not supported".to_string());
    }
    if rest.starts_with('>') {
        return Err("atomic groups are not supported".to_string());
    }
    out.push('(');
    Ok(())
}

/// Named classes: `\p{Alpha}`, `\p{IsLatin}`, `\p{javaLowerCase}`.
fn property(escape: char, chars: &mut Chars, out: &mut String) -> Result<(), String> {
    let mut name = String::new();
    match chars.next() {
        Some('{') => {
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                name.push(c);
            }
        }
        Some(c) => name.push(c),
        None => return Err("a pattern ends in an unfinished character class".to_string()),
    }
    let posix = match name.as_str() {
        "Lower" => "[:lower:]",
        "Upper" => "[:upper:]",
        "ASCII" => "[:ascii:]",
        "Alpha" => "[:alpha:]",
        "Digit" => "[:digit:]",
        "Alnum" => "[:alnum:]",
        "Punct" => "[:punct:]",
        "Graph" => "[:graph:]",
        "Print" => "[:print:]",
        "Blank" => "[:blank:]",
        "Cntrl" => "[:cntrl:]",
        "XDigit" => "[:xdigit:]",
        "Space" => "[:space:]",
        _ => {
            let name = match name.as_str() {
                "javaLowerCase" => "Lowercase",
                "javaUpperCase" => "Uppercase",
                "javaWhitespace" => "White_Space",
                "javaLetter" => "L",
                "javaDigit" => "Nd",
                other => other.strip_prefix("Is").unwrap_or(other),
            };
            out.push_str(&format!(r"\{escape}{{{name}}}"));
            return Ok(());
        }
    };
    let posix = if escape == 'P' { posix.replacen("[:", "[:^", 1) } else { posix.to_string() };
    out.push_str(&format!("[{posix}]"));
    Ok(())
}

/// `java.util.regex.Pattern`
pub(crate) struct PatternObject(pub Arc<Pattern>);

impl Object for PatternObject {
    fn class(&self) -> ClassId {
        types::PATTERN
    }

    fn show(&self, out: &mut Out) -> crate::error::Result<()> {
        out.push(&self.0.source)
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<PatternObject>().is_some_and(|o| Arc::ptr_eq(&self.0, &o.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(pattern: &str, text: &str) -> bool {
        Pattern::new(pattern, 0).unwrap().matches(text)
    }

    #[test]
    fn classes_are_ascii_as_in_java() {
        assert!(whole(r"\d+", "42"));
        assert!(!whole(r"\d", "\u{0663}"));
        assert!(whole(r"[\w.]+", "a.b_1"));
        assert!(!whole(r"\w", "é"));
        assert!(whole(r"\p{Alpha}\p{javaLowerCase}", "Ab"));
    }

    #[test]
    fn quoting_and_escapes() {
        assert!(whole(r"\Qa.b\E", "a.b"));
        assert!(!whole(r"\Qa.b\E", "axb"));
        assert!(whole(r"a\/b\-c", "a/b-c"));
        assert!(whole(r"\u0041\0102", "AB"));
        assert!(whole(r"[a--]+", "a-"));
    }

    #[test]
    fn a_match_covers_the_whole_text() {
        assert!(whole("a|ab", "ab"));
        assert!(!whole("^a$", "a\nb"));
    }

    #[test]
    fn what_takes_backtracking_is_refused() {
        for pattern in [r"(a)\1", "a(?=b)", "(?<!a)b", "a++", "(?>a)"] {
            assert!(Pattern::new(pattern, 0).is_err(), "{pattern}");
        }
    }
}
