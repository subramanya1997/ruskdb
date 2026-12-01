//! Character filters: rewrite the text before it is cut into tokens.

use std::collections::HashMap;

use ruskdb_common::Result;
use serde_json::Value;

use crate::{bad, strings};

pub(crate) enum CharFilter {
    /// Replace fixed strings; at each place the longest one wins.
    Mapping(HashMap<char, Vec<(String, String)>>),
    /// Replace matches of a pattern; `$1` in the replacement is a group.
    Pattern(Box<fancy_regex::Regex>, String),
}

impl CharFilter {
    pub(crate) fn build(name: &str, def: Option<&Value>) -> Result<Self> {
        let def = def.ok_or_else(|| bad(format!("char_filter [{name}] is not defined")))?;
        match def.get("type").and_then(Value::as_str) {
            Some("mapping") => {
                let mut by_first: HashMap<char, Vec<(String, String)>> = HashMap::new();
                for rule in strings(def, "mappings")? {
                    let (from, to) = rule
                        .split_once("=>")
                        .ok_or_else(|| bad(format!("char_filter [{name}]: mapping [{rule}] needs [=>]")))?;
                    let (from, to) = (from.trim().to_string(), to.trim().to_string());
                    let first = from
                        .chars()
                        .next()
                        .ok_or_else(|| bad(format!("char_filter [{name}]: empty mapping")))?;
                    by_first.entry(first).or_default().push((from, to));
                }
                for rules in by_first.values_mut() {
                    rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
                }
                Ok(CharFilter::Mapping(by_first))
            }
            Some("pattern_replace") => {
                let pattern = def
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad(format!("char_filter [{name}] requires a [pattern]")))?;
                let regex = fancy_regex::Regex::new(pattern)
                    .map_err(|e| bad(format!("char_filter [{name}]: invalid pattern: {e}")))?;
                let replacement = def.get("replacement").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(CharFilter::Pattern(Box::new(regex), replacement))
            }
            other => Err(bad(format!("char_filter [{name}]: type {other:?} is not supported"))),
        }
    }

    /// Calls `emit(range of the input, replacement)` for each replaced
    /// range, in order.
    fn replacements(&self, text: &str, emit: &mut dyn FnMut(std::ops::Range<usize>, String)) {
        match self {
            CharFilter::Mapping(by_first) => {
                let mut at = 0;
                while let Some(c) = text[at..].chars().next() {
                    let hit = by_first
                        .get(&c)
                        .and_then(|rules| rules.iter().find(|(from, _)| text[at..].starts_with(from)));
                    match hit {
                        Some((from, to)) => {
                            emit(at..at + from.len(), to.clone());
                            at += from.len();
                        }
                        None => at += c.len_utf8(),
                    }
                }
            }
            CharFilter::Pattern(regex, replacement) => {
                for captures in regex.captures_iter(text).flatten() {
                    let Some(whole) = captures.get(0) else { continue };
                    emit(whole.range(), expand(replacement, &captures));
                }
            }
        }
    }
}

/// `$12` is group 12 if the pattern has one, otherwise group 1 followed by
/// "2", as in Java.
fn expand(replacement: &str, captures: &fancy_regex::Captures<'_>) -> String {
    let mut out = String::new();
    let mut rest = replacement;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        rest = &rest[dollar + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let group = (1..=digits).rev().find_map(|n| {
            let index: usize = rest[..n].parse().ok()?;
            (index < captures.len()).then_some((n, index))
        });
        match group {
            Some((used, index)) => {
                out.push_str(captures.get(index).map_or("", |m| m.as_str()));
                rest = &rest[used..];
            }
            None => out.push('$'),
        }
    }
    out.push_str(rest);
    out
}

/// Runs the filters in order. With the result comes, when asked for and
/// when anything was replaced, the byte of the original text each byte of
/// the result came from.
pub(crate) fn apply<'a>(
    filters: &[CharFilter],
    text: &'a str,
    want_origin: bool,
) -> (std::borrow::Cow<'a, str>, Option<Vec<usize>>) {
    let mut current = std::borrow::Cow::Borrowed(text);
    let mut origin: Option<Vec<usize>> = None;
    for filter in filters {
        let mut out = String::new();
        let mut map: Vec<usize> = Vec::new();
        let mut copied = 0;
        let mut changed = false;
        let source = |i: usize| origin.as_ref().map_or(i, |o| o[i]);
        filter.replacements(&current, &mut |range, replacement| {
            if range.start < copied {
                return;
            }
            if !changed {
                out.reserve(current.len());
                changed = true;
            }
            out.push_str(&current[copied..range.start]);
            out.push_str(&replacement);
            if want_origin {
                map.extend((copied..range.start).map(source));
                // Every byte of the replacement points at where the match began.
                map.extend(std::iter::repeat_n(source(range.start), replacement.len()));
            }
            copied = range.end;
        });
        if changed {
            out.push_str(&current[copied..]);
            if want_origin {
                map.extend((copied..current.len()).map(source));
                origin = Some(map);
            }
            current = std::borrow::Cow::Owned(out);
        }
    }
    (current, origin)
}
