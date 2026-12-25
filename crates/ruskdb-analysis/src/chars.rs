//! Character filters: rewrite the text before it is cut into tokens.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use ruskdb_common::Result;
use ruskdb_extract::Html;
use serde_json::Value;

use crate::options::Options;
use crate::patterns::{Pattern, Replacement};
use crate::{Named, bad, not_found, unicode};

pub(crate) enum CharFilter {
    /// Replace fixed strings; at each place the longest one wins.
    Mapping(Mapping),
    /// Replace matches of a pattern.
    Pattern(Box<Pattern>, Replacement),
    /// Take out markup.
    Html(Html),
}

/// What to replace with what, by its first character.
#[derive(Default)]
pub(crate) struct Mapping {
    rules: HashMap<char, Vec<(String, String)>>,
    /// The bytes that `rules` has something for, as most have nothing.
    first_bytes: Vec<u8>,
}

impl CharFilter {
    pub(crate) fn build(name: &str, def: Option<&Value>, strict: bool) -> Result<Self> {
        let kind = def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name);
        let options = Options::new(def);
        if def.is_none() && needs_definition(kind) {
            return Err(bad("Analysis settings required - can't instantiate analysis factory"));
        }
        match kind {
            "html_strip" => Ok(CharFilter::Html(Html::new(options.list("escaped_tags").unwrap_or_default()))),
            "mapping" => {
                if strict {
                    options.no_file("mappings_path")?;
                }
                let rules = options.list("mappings").ok_or_else(|| {
                    bad("mapping requires either `mappings` or `mappings_path` to be configured")
                })?;
                mapping(&rules)
            }
            "pattern_replace" => {
                let pattern = options.text("pattern").ok_or_else(|| {
                    bad(format!("pattern is missing for [{name}] char filter of type 'pattern_replace'"))
                })?;
                let pattern = Pattern::new(&pattern, options.text("flags").as_deref())?;
                let replacement = options.text("replacement").unwrap_or_default();
                let replacement = pattern.replacement(&replacement, strict)?;
                Ok(CharFilter::Pattern(Box::new(pattern), replacement))
            }
            _ => Err(not_found("char_filter")),
        }
    }

    /// Whether a normalizer may use it.
    pub(crate) fn normalizes(&self) -> bool {
        !matches!(self, CharFilter::Html(_))
    }

    /// Calls `emit(range of the input, replacement)` for each replaced
    /// range, in order.
    fn replacements(&self, text: &str, emit: &mut dyn FnMut(Range<usize>, &str)) {
        match self {
            CharFilter::Mapping(Mapping { rules, first_bytes }) => {
                let mut at = 0;
                let next = |at: usize| {
                    let rest = &text.as_bytes()[at..];
                    rest.iter().position(|byte| first_bytes.contains(byte)).map(|skipped| at + skipped)
                };
                while let Some(start) = next(at) {
                    at = start;
                    let Some(c) = text[at..].chars().next() else { return };
                    let hit = rules
                        .get(&c)
                        .and_then(|rules| rules.iter().find(|(from, _)| text[at..].starts_with(from)));
                    match hit {
                        Some((from, to)) => {
                            emit(at..at + from.len(), to);
                            at += from.len();
                        }
                        None => at += c.len_utf8(),
                    }
                }
            }
            CharFilter::Pattern(pattern, replacement) => {
                let mut new = String::new();
                pattern.each_match(text, &mut |groups| {
                    let Some(whole) = groups[0].clone() else { return };
                    new.clear();
                    replacement.append(text, groups, &mut new);
                    emit(whole, &new);
                });
            }
            CharFilter::Html(html) => html.replacements(text, emit),
        }
    }
}

/// Whether the filter means nothing without a definition.
pub(crate) fn needs_definition(kind: &str) -> bool {
    matches!(kind, "mapping" | "pattern_replace")
}

fn mapping(rules: &[String]) -> Result<CharFilter> {
    let Mapping { rules: mut by_first, mut first_bytes } = Mapping::default();
    for rule in rules {
        let (from, to) =
            rule.split_once("=>").ok_or_else(|| bad(format!("Invalid Mapping Rule : [{rule}]")))?;
        let (from, to) = (unescape(from.trim())?, unescape(to.trim())?);
        let first = from.chars().next().ok_or_else(|| bad("cannot match the empty string"))?;
        first_bytes.push(from.as_bytes()[0]);
        let rules = by_first.entry(first).or_default();
        if rules.iter().any(|(known, _)| *known == from) {
            return Err(bad(format!("match \"{from}\" was already added")));
        }
        rules.push((from, to));
    }
    for rules in by_first.values_mut() {
        rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    }
    first_bytes.sort_unstable();
    first_bytes.dedup();
    Ok(CharFilter::Mapping(Mapping { rules: by_first, first_bytes }))
}

/// `\n`, `\u0020` and so on to the characters they stand for, which lets a
/// rule begin or end with a space.
pub(crate) fn unescape(text: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\x08'),
            Some('f') => out.push('\x0c'),
            Some('u') => {
                let digits: String = chars.by_ref().take(4).collect();
                let code = u32::from_str_radix(&digits, 16)
                    .map_err(|_| bad(format!("For input string: \"{digits}\" under radix 16")))?;
                out.extend(char::from_u32(code));
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    Ok(out)
}

/// Runs the filters in order. With the result comes, when asked for and
/// when anything was replaced, the byte of the original text each byte of
/// the result came from.
pub(crate) fn apply<'a, 'f>(
    filters: impl IntoIterator<Item = &'f Named<CharFilter>>,
    text: &'a str,
    want_origin: bool,
) -> (Cow<'a, str>, Option<Vec<usize>>) {
    let mut current = Cow::Borrowed(text);
    let mut origin: Option<Vec<usize>> = None;
    for filter in filters {
        let mut out = String::new();
        let mut map: Vec<usize> = Vec::new();
        let mut copied = 0;
        let mut changed = false;
        let source = |i: usize| origin.as_ref().map_or(i, |o| o[i]);
        filter.part.replacements(&current, &mut |range, replacement| {
            if range.start < copied {
                return;
            }
            if !changed {
                out.reserve(current.len());
                changed = true;
            }
            out.push_str(&current[copied..range.start]);
            out.push_str(replacement);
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
            current = Cow::Owned(out);
        }
    }
    (current, origin)
}

/// How places in a filtered text relate to the text before, as Lucene
/// counts it and `_analyze` reports it: in UTF-16 units, with what a longer
/// replacement added standing at the last unit it replaced.
#[derive(Default)]
pub(crate) struct Offsets {
    /// From this place on, add this much.
    shifts: Vec<(usize, isize)>,
}

impl Offsets {
    pub(crate) fn original(&self, at: usize) -> usize {
        match self.shifts.partition_point(|(from, _)| *from <= at).checked_sub(1) {
            Some(i) => at.saturating_add_signed(self.shifts[i].1),
            None => at,
        }
    }
}

/// Runs one filter and keeps track of the offsets.
pub(crate) fn apply_traced(filter: &CharFilter, text: &str) -> (String, Offsets) {
    let mut out = String::with_capacity(text.len());
    let mut shifts: Vec<(usize, isize)> = Vec::new();
    // Length of the output so far, in UTF-16 units.
    let mut length = 0;
    let mut shift = 0isize;
    let mut copied = 0;
    filter.replacements(text, &mut |range, replacement| {
        if range.start < copied {
            return;
        }
        let kept = &text[copied..range.start];
        out.push_str(kept);
        out.push_str(replacement);
        length += unicode::utf16_len(kept);
        let (old, new) = (unicode::utf16_len(&text[range.clone()]), unicode::utf16_len(replacement));
        if new < old {
            shift += (old - new) as isize;
            shifts.push((length + new, shift));
        }
        for extra in old..new {
            shift -= 1;
            shifts.push((length + extra, shift));
        }
        length += new;
        copied = range.end;
    });
    out.push_str(&text[copied..]);
    (out, Offsets { shifts })
}
