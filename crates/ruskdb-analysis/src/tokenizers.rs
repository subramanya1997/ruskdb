//! Tokenizers: cut text into tokens.

use ruskdb_common::Result;
use serde_json::Value;

use crate::{Token, bad, number, strings};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum CharClass {
    Letter,
    Digit,
    Whitespace,
    Punctuation,
    Symbol,
}

fn class_of(c: char) -> CharClass {
    if c.is_alphabetic() {
        CharClass::Letter
    } else if c.is_numeric() {
        CharClass::Digit
    } else if c.is_whitespace() {
        CharClass::Whitespace
    } else if c.is_ascii_punctuation() {
        CharClass::Punctuation
    } else {
        CharClass::Symbol
    }
}

pub(crate) enum Tokenizer {
    /// Words: letters, digits and `_`; a `.` or `,` between digits and an
    /// apostrophe between letters stay inside the word.
    Standard,
    Whitespace,
    /// Runs of letters.
    Letter,
    /// The whole text as one token.
    Keyword,
    /// Substrings of each run of the kept character classes (the whole
    /// text when none are named). `edge` keeps only those at the start.
    Ngram {
        min: usize,
        max: usize,
        edge: bool,
        keep: Vec<CharClass>,
    },
    /// `a>b>c` becomes `a`, `a>b`, `a>b>c`.
    PathHierarchy {
        delimiter: char,
    },
}

impl Tokenizer {
    pub(crate) fn build(name: &str, def: Option<&Value>) -> Result<Self> {
        let kind = def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name);
        let empty = Value::Null;
        let def = def.unwrap_or(&empty);
        Ok(match kind {
            "standard" | "classic" | "uax_url_email" => Tokenizer::Standard,
            "whitespace" => Tokenizer::Whitespace,
            "letter" | "lowercase" => Tokenizer::Letter,
            "keyword" => Tokenizer::Keyword,
            "ngram" | "edge_ngram" | "nGram" | "edgeNGram" => {
                let edge = kind.to_ascii_lowercase().starts_with("edge");
                let (min, max) =
                    (number(def, "min_gram", 1)?, number(def, "max_gram", if edge { 1 } else { 2 })?);
                if min == 0 || max < min {
                    return Err(bad(format!(
                        "tokenizer [{name}]: min_gram must be 1 or more and at most max_gram"
                    )));
                }
                let keep = strings(def, "token_chars")?
                    .iter()
                    .map(|class| match class.as_str() {
                        "letter" => Ok(CharClass::Letter),
                        "digit" => Ok(CharClass::Digit),
                        "whitespace" => Ok(CharClass::Whitespace),
                        "punctuation" => Ok(CharClass::Punctuation),
                        "symbol" => Ok(CharClass::Symbol),
                        other => {
                            Err(bad(format!("tokenizer [{name}]: token_chars [{other}] is not supported")))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                Tokenizer::Ngram { min, max, edge, keep }
            }
            "path_hierarchy" => {
                let delimiter = def.get("delimiter").and_then(Value::as_str).unwrap_or("/");
                let mut chars = delimiter.chars();
                match (chars.next(), chars.next()) {
                    (Some(delimiter), None) => Tokenizer::PathHierarchy { delimiter },
                    _ => return Err(bad(format!("tokenizer [{name}]: delimiter must be one character"))),
                }
            }
            other => return Err(bad(format!("tokenizer [{other}] is not supported"))),
        })
    }

    pub(crate) fn tokenize(&self, text: &str) -> Vec<Token> {
        let mut out: Vec<Token> = Vec::new();
        let mut push = |start: usize, end: usize| {
            if start < end {
                let position = out.len();
                out.push(Token { text: text[start..end].to_string(), position, start, end });
            }
        };
        match self {
            Tokenizer::Keyword => push(0, text.len()),
            Tokenizer::Whitespace => runs(text, |_, c, _| !c.is_whitespace(), &mut push),
            Tokenizer::Letter => runs(text, |_, c, _| c.is_alphabetic(), &mut push),
            Tokenizer::Standard => runs(
                text,
                |before, c, after| {
                    let digit = |c: Option<char>| c.is_some_and(|c| c.is_numeric());
                    let letter = |c: Option<char>| c.is_some_and(char::is_alphabetic);
                    c.is_alphanumeric()
                        || c == '_'
                        || (matches!(c, '.' | ',') && digit(before) && digit(after))
                        || (matches!(c, '\'' | '\u{2019}') && letter(before) && letter(after))
                },
                &mut push,
            ),
            Tokenizer::Ngram { min, max, edge, keep } => {
                let mut pieces: Vec<(usize, usize)> = Vec::new();
                match keep.is_empty() {
                    true => pieces.push((0, text.len())),
                    false => {
                        runs(text, |_, c, _| keep.contains(&class_of(c)), &mut |s, e| pieces.push((s, e)))
                    }
                }
                for (from, to) in pieces {
                    // Byte offsets of each character, and the end.
                    let bounds: Vec<usize> = text[from..to]
                        .char_indices()
                        .map(|(i, _)| from + i)
                        .chain(std::iter::once(to))
                        .collect();
                    let chars = bounds.len() - 1;
                    let starts = if *edge { 1.min(chars) } else { chars };
                    for start in 0..starts {
                        for length in *min..=(*max).min(chars - start) {
                            push(bounds[start], bounds[start + length]);
                        }
                    }
                }
            }
            Tokenizer::PathHierarchy { delimiter } => {
                for (at, _) in text.match_indices(*delimiter) {
                    push(0, at);
                }
                push(0, text.len());
            }
        }
        out
    }
}

/// Calls `emit(start, end)` for each longest run of characters `keep`
/// accepts. `keep` sees the character before, the character, and the one
/// after.
fn runs(
    text: &str,
    keep: impl Fn(Option<char>, char, Option<char>) -> bool,
    emit: &mut dyn FnMut(usize, usize),
) {
    let mut start: Option<usize> = None;
    let mut before: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let after = chars.peek().map(|(_, next)| *next);
        match (keep(before, c, after), start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                emit(from, at);
                start = None;
            }
            _ => {}
        }
        before = Some(c);
    }
    if let Some(from) = start {
        emit(from, text.len());
    }
}
