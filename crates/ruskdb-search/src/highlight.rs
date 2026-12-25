//! Highlighting: fragments of a hit's fields with the matched words marked.
//!
//! The words to mark are read from the query DSL, per field, and found again
//! in the field's text from `_source` with the index's analyzer. Nothing
//! extra is stored in the index for this.

use std::collections::HashMap;

use ruskdb_common::{Error, FieldType, Kind, Result};
use ruskdb_split::MappedField;
use serde_json::{Map, Value};

use crate::fetch::Held;
use crate::query::{Fuzziness, QueryBuilder, field_and_body, scalar_text, single_entry};

const DEFAULT_FRAGMENT_SIZE: usize = 100;
const DEFAULT_FRAGMENTS: usize = 5;

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidRequest(msg.into())
}

#[derive(Debug, Clone, Copy)]
struct FieldOptions {
    fragment_size: usize,
    /// 0 returns the whole field.
    fragments: usize,
}

/// The `highlight` section of a search request.
#[derive(Debug, Clone)]
pub struct HighlightSpec {
    fields: Vec<(String, FieldOptions)>,
    pre_tag: String,
    post_tag: String,
    /// Mark only words the query looked for in that same field.
    require_field_match: bool,
}

impl HighlightSpec {
    pub fn from_json(value: &Value) -> Result<Self> {
        let body = value.as_object().ok_or_else(|| bad("[highlight] must be an object"))?;
        let options = |object: &Map<String, Value>, base: FieldOptions| -> Result<FieldOptions> {
            let number = |key: &str, default: usize| match object.get(key) {
                None | Some(Value::Null) => Ok(default),
                Some(v) => v
                    .as_u64()
                    .map(|n| n as usize)
                    .ok_or_else(|| bad(format!("[highlight] {key} must be a non-negative integer"))),
            };
            Ok(FieldOptions {
                fragment_size: number("fragment_size", base.fragment_size)?.max(1),
                fragments: number("number_of_fragments", base.fragments)?,
            })
        };
        let tag = |key: &str, default: &str| match body.get(key) {
            None => Ok(default.to_string()),
            Some(Value::Array(tags)) if tags.len() == 1 && tags[0].is_string() => {
                Ok(tags[0].as_str().unwrap_or_default().to_string())
            }
            Some(Value::String(tag)) => Ok(tag.clone()),
            Some(_) => Err(bad(format!("[highlight] {key} must be one string"))),
        };
        let base = options(
            body,
            FieldOptions { fragment_size: DEFAULT_FRAGMENT_SIZE, fragments: DEFAULT_FRAGMENTS },
        )?;
        let entries: Vec<(&String, &Value)> = match body.get("fields") {
            Some(Value::Object(fields)) => fields.iter().collect(),
            // The array form: [{"title": {}}, {"body": {}}].
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).flatten().collect(),
            None => Vec::new(),
            _ => return Err(bad("[highlight] fields must be an object or a list")),
        };
        let mut fields = Vec::new();
        for (name, field_options) in entries {
            let field_options = match field_options {
                Value::Object(object) => options(object, base)?,
                Value::Null => base,
                other => {
                    return Err(bad(format!(
                        "[highlight] options for [{name}] must be an object, got {other}"
                    )));
                }
            };
            fields.push((name.clone(), field_options));
        }
        Ok(Self {
            fields,
            pre_tag: tag("pre_tags", "<em>")?,
            post_tag: tag("post_tags", "</em>")?,
            require_field_match: body.get("require_field_match").and_then(Value::as_bool).unwrap_or(true),
        })
    }
}

/// One thing the query looked for in a field.
#[derive(Debug, Clone, PartialEq)]
enum Matcher {
    Exact(String),
    Prefix(String),
    Fuzzy(String, u8),
}

impl Matcher {
    fn matches(&self, word: &str) -> bool {
        match self {
            Matcher::Exact(text) => text == word,
            Matcher::Prefix(text) => word.starts_with(text.as_str()),
            Matcher::Fuzzy(text, edits) => within_edits(text, word, *edits as usize),
        }
    }
}

/// True when `a` becomes `b` in at most `max` edits.
fn within_edits(a: &str, b: &str, max: usize) -> bool {
    a == b
        || (a.chars().count().abs_diff(b.chars().count()) <= max && crate::fuzzy::edit_distance(a, b) <= max)
}

/// Marks matched words in the fields of hits, for one request.
pub(crate) struct Highlighter {
    spec: HighlightSpec,
    /// What to look for, by field.
    wanted: HashMap<String, Vec<Matcher>>,
}

impl Highlighter {
    pub(crate) fn new(builder: &QueryBuilder, spec: &HighlightSpec, query: Option<&Value>) -> Result<Self> {
        let mut wanted: HashMap<String, Vec<Matcher>> = HashMap::new();
        if let Some(query) = query {
            collect(builder, query, &mut wanted);
        }
        if !spec.require_field_match {
            // Any field may show any word the query looked for.
            let mut all: Vec<Matcher> = Vec::new();
            for matcher in wanted.values().flatten() {
                if !all.contains(matcher) {
                    all.push(matcher.clone());
                }
            }
            wanted = spec.fields.iter().map(|(name, _)| (name.clone(), all.clone())).collect();
        }
        Ok(Self { spec: spec.clone(), wanted })
    }

    /// The fields that may be shown.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &str> {
        self.spec.fields.iter().map(|(name, _)| name.as_str())
    }

    /// `{"field": ["fragment", ...]}` for the fields that matched. Those
    /// among `made` have values that the source does not.
    pub(crate) fn highlight(
        &self,
        builder: &QueryBuilder,
        held: &Held<'_>,
        made: &HashMap<String, Vec<Value>>,
    ) -> Result<Option<Value>> {
        let mut out = Map::new();
        for (name, options) in &self.spec.fields {
            // A sub-field shows its parent's value.
            let key = builder.mapper().source_key(name).unwrap_or(name);
            let Some(matchers) = self.wanted.get(name) else { continue };
            let is_text = builder.mapper().field(name).is_some_and(|(_, t)| t == FieldType::Text);
            let stored = builder.mapper().mapped(name).and_then(|field| held.stored(field));
            let made = made.get(name).map(|values| values.iter().collect());
            let values = made.or(stored).unwrap_or_else(|| held.source.values(key));
            let values = values.into_iter().filter_map(Value::as_str);
            let mut fragments: Vec<Value> = Vec::new();
            for text in values {
                let limit = match options.fragments {
                    0 => usize::MAX,
                    n => n.saturating_sub(fragments.len()),
                };
                if limit == 0 {
                    break;
                }
                let found = if is_text {
                    self.fragments(builder, name, text, matchers, *options, limit)
                } else if matchers.iter().any(|m| m.matches(text)) {
                    // A keyword matches as a whole value.
                    vec![format!("{}{text}{}", self.spec.pre_tag, self.spec.post_tag)]
                } else {
                    Vec::new()
                };
                fragments.extend(found.into_iter().map(Value::String));
            }
            if !fragments.is_empty() {
                out.insert(name.clone(), Value::Array(fragments));
            }
        }
        Ok((!out.is_empty()).then_some(Value::Object(out)))
    }

    fn fragments(
        &self,
        builder: &QueryBuilder,
        name: &str,
        text: &str,
        matchers: &[Matcher],
        options: FieldOptions,
        limit: usize,
    ) -> Vec<String> {
        let mut found: Vec<(usize, usize)> = builder
            .token_spans(name, text)
            .into_iter()
            .filter(|(_, _, word)| matchers.iter().any(|m| m.matches(word)))
            .map(|(from, to, _)| (from, to))
            .filter(|(from, to)| from < to && text.is_char_boundary(*from) && text.is_char_boundary(*to))
            .collect();
        // Analyzers that emit phrases or prefixes give overlapping ranges.
        found.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(found.len());
        for (from, to) in found {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        if spans.is_empty() {
            return Vec::new();
        }
        let mark = |from: usize, to: usize| -> String {
            let mut out = String::with_capacity(to - from + 16);
            let mut at = from;
            for &(start, end) in spans.iter().filter(|(start, end)| *start >= from && *end <= to) {
                out.push_str(&text[at..start]);
                out.push_str(&self.spec.pre_tag);
                out.push_str(&text[start..end]);
                out.push_str(&self.spec.post_tag);
                at = end;
            }
            out.push_str(&text[at..to]);
            out
        };
        if options.fragments == 0 || text.len() <= options.fragment_size {
            return vec![mark(0, text.len())];
        }
        let mut out = Vec::new();
        let mut next = 0;
        while next < spans.len() && out.len() < limit {
            let (start, end) = spans[next];
            // Centre the window on the match, then pull both ends in to
            // whole words.
            let room = options.fragment_size.saturating_sub(end - start);
            let mut from = start.saturating_sub(room / 2);
            let mut to = (from + options.fragment_size).min(text.len()).max(end);
            if to == text.len() {
                from = from.min(to.saturating_sub(options.fragment_size));
            }
            if from > 0 {
                from = match text.as_bytes()[from..start].iter().position(u8::is_ascii_whitespace) {
                    Some(space) => from + space + 1,
                    None => start,
                };
            }
            if to < text.len() {
                to = match text.as_bytes()[end..to].iter().rposition(u8::is_ascii_whitespace) {
                    Some(space) => end + space,
                    None => end,
                };
            }
            out.push(mark(from, to));
            while next < spans.len() && spans[next].0 < to {
                next += 1;
            }
        }
        out
    }
}

/// Adds what `dsl` looks for, per field. Clauses that select documents
/// without naming words (ranges, wildcards, `query_string`) add nothing.
fn collect(builder: &QueryBuilder, dsl: &Value, wanted: &mut HashMap<String, Vec<Matcher>>) {
    let Ok((kind, body)) = single_entry(dsl, "query") else { return };
    let each = |value: Option<&Value>, wanted: &mut HashMap<String, Vec<Matcher>>| match value {
        Some(Value::Array(items)) => items.iter().for_each(|q| collect(builder, q, wanted)),
        Some(Value::Null) | None => {}
        Some(single) => collect(builder, single, wanted),
    };
    let by_beginnings =
        kind == "match_bool_prefix" || body.get("type").and_then(Value::as_str) == Some("bool_prefix");
    // The words of `text` on `name`; the last is a prefix when `prefix_last`.
    let mut words = |name: &str, text: &Value, fuzziness: Fuzziness, prefix_last: bool| {
        let Ok(text) = scalar_text(text) else { return };
        let Some((_, field_type)) = builder.mapper().field(name) else { return };
        let list = wanted.entry(name.to_string()).or_default();
        if field_type != FieldType::Text {
            list.push(Matcher::Exact(text));
            return;
        }
        let mut tokens = builder.tokens(name, &text);
        let last = tokens.len().saturating_sub(1);
        // There, what was only begun is looked for in a field of its own.
        let has_own = |field: &MappedField| field.kind == Kind::SearchAsYouType;
        if by_beginnings && builder.mapper().mapped(name).is_some_and(has_own) {
            tokens.truncate(last);
        }
        // A field analyzed into prefixes matches words that start as typed.
        let prefixes =
            matches!(builder.mapper().index_expansion(name), Some(ruskdb_analysis::Expansion::Prefix { .. }));
        for (i, (_, word)) in tokens.into_iter().enumerate() {
            let edits = fuzziness.edits(&word);
            list.push(match ((prefix_last && i == last) || prefixes, edits) {
                (true, _) => Matcher::Prefix(word),
                (false, 0) => Matcher::Exact(word),
                (false, _) => Matcher::Fuzzy(word, edits),
            });
        }
    };
    let fuzziness_of = |options: Option<&Map<String, Value>>, default: Fuzziness| match options
        .and_then(|o| o.get("fuzziness"))
    {
        None => default,
        some => Fuzziness::parse(some).unwrap_or(Fuzziness::Exact),
    };
    match kind {
        "match" | "match_bool_prefix" | "match_phrase" | "match_phrase_prefix" => {
            let Ok((name, text, options)) = field_and_body(body, kind, "query") else { return };
            let prefix_last = matches!(kind, "match_bool_prefix" | "match_phrase_prefix");
            words(name, text, fuzziness_of(options, Fuzziness::Exact), prefix_last);
        }
        "multi_match" => {
            let (Some(options), Some(text)) = (body.as_object(), body.get("query")) else { return };
            let prefix_last =
                matches!(options.get("type").and_then(Value::as_str), Some("bool_prefix" | "phrase_prefix"));
            let fuzziness = fuzziness_of(Some(options), Fuzziness::Exact);
            for (name, _) in builder.expand_fields(options.get("fields")).unwrap_or_default() {
                words(&name, text, fuzziness, prefix_last);
            }
        }
        "term" | "prefix" | "fuzzy" => {
            let Ok((name, value, options)) = field_and_body(body, kind, "value") else { return };
            let (Ok(text), Some((_, field_type))) = (scalar_text(value), builder.mapper().field(name)) else {
                return;
            };
            let text =
                if field_type == FieldType::Text && kind != "term" { text.to_lowercase() } else { text };
            let matcher = match kind {
                "prefix" => Matcher::Prefix(text),
                "fuzzy" => {
                    let edits = fuzziness_of(options, Fuzziness::AUTO).edits(&text);
                    Matcher::Fuzzy(text, edits)
                }
                _ => Matcher::Exact(text),
            };
            wanted.entry(name.to_string()).or_default().push(matcher);
        }
        "terms" => {
            let Ok((name, Value::Array(values))) = single_entry(body, "terms") else { return };
            let list = wanted.entry(name.to_string()).or_default();
            list.extend(values.iter().filter_map(|v| scalar_text(v).ok()).map(Matcher::Exact));
        }
        "bool" => {
            for key in ["must", "should", "filter"] {
                each(body.get(key), wanted);
            }
        }
        "dis_max" => each(body.get("queries"), wanted),
        "constant_score" => each(body.get("filter"), wanted),
        "script_score" => each(body.get("query"), wanted),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_distance_counts_a_swap_as_one() {
        assert!(within_edits("valve", "valve", 0));
        assert!(within_edits("valve", "vlave", 1));
        assert!(within_edits("valve", "valves", 1));
        assert!(!within_edits("valve", "volvo", 1));
        assert!(within_edits("copper", "cooper", 1));
        assert!(!within_edits("pipe", "pump", 1));
    }

    #[test]
    fn highlight_options_are_parsed() {
        let spec = HighlightSpec::from_json(&serde_json::json!({
            "pre_tags": ["<b>"], "post_tags": ["</b>"], "fragment_size": 50,
            "fields": { "title": {}, "body": { "number_of_fragments": 0 } }
        }))
        .unwrap();
        assert_eq!((spec.pre_tag.as_str(), spec.post_tag.as_str()), ("<b>", "</b>"));
        assert_eq!(spec.fields.len(), 2);
        let body = spec.fields.iter().find(|(n, _)| n == "body").unwrap().1;
        assert_eq!((body.fragment_size, body.fragments), (50, 0));
        assert!(HighlightSpec::from_json(&serde_json::json!({ "fields": 1 })).is_err());
    }
}
