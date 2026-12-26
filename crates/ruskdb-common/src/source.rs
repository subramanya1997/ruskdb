//! What is kept of the JSON of documents, and which of its fields are
//! returned.

use std::borrow::Cow;

use serde_json::{Map, Value, value::RawValue};

use crate::glob::{glob, glob_around};
use crate::{Error, Fields, IndexConfig, Problem, Result, java_text, mapping_error};
use crate::{flag, names, parsing, token, unknown_key};

/// Patterns that the mapping may have for what is kept, and bytes in each.
/// Every field of every document is held against them.
const MOST_PATTERNS: usize = 1024;
const LONGEST_PATTERN: usize = 1024;

/// What an index keeps of the JSON of its documents. All of it is indexed
/// either way.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum KeptSource {
    #[default]
    Whole,
    Nothing,
    Part(SourceFilter),
    /// All of it, in the form that Elasticsearch gives a source it puts
    /// together from the values of the fields.
    Synthetic,
}

impl KeptSource {
    /// An index from before mappings could change keeps everything, whatever
    /// its mapping says: it always has.
    pub fn of(config: &IndexConfig) -> Self {
        if !config.can_grow() {
            return Self::Whole;
        }
        let options = config.mapping.options.get("_source");
        let option = |name: &str| options.and_then(|options| options.get(name));
        let mode = config.settings.get("mapping.source.mode").and_then(Value::as_str);
        let is = |name: &str| mode.is_some_and(|mode| mode.eq_ignore_ascii_case(name));
        if is("disabled") || option("enabled") == Some(&Value::Bool(false)) {
            return Self::Nothing;
        }
        if is("synthetic") {
            return Self::Synthetic;
        }
        let patterns = |name: &str| -> Vec<String> {
            let patterns = option(name).and_then(Value::as_array).into_iter().flatten();
            patterns.filter_map(|pattern| pattern.as_str().map(str::to_owned)).collect()
        };
        let filter = SourceFilter {
            includes: patterns("includes"),
            excludes: patterns("excludes"),
            ..SourceFilter::default()
        };
        match filter.chooses() {
            true => Self::Part(filter),
            false => Self::Whole,
        }
    }

    /// What is kept of a document given as JSON text. The form of a synthetic
    /// source is up to those who know its fields: here it is as given.
    pub fn apply<'a>(&self, raw: Cow<'a, str>) -> Result<Option<Cow<'a, str>>> {
        Ok(match self {
            Self::Whole | Self::Synthetic => Some(raw),
            Self::Nothing => None,
            Self::Part(filter) => Some(String::from(Box::<str>::from(filter.apply_to_text(&raw)?)).into()),
        })
    }
}

/// Checks what a mapping says about `_source` and leaves out what holds
/// anyway.
pub(crate) fn settle_source(options: &mut Value) -> Result<()> {
    let Value::Object(options) = options else {
        return Err(mapping_error("[_source] config must be an object"));
    };
    if options.contains_key("mode") && options.contains_key("enabled") {
        return Err(mapping_error("Cannot set both [mode] and [enabled] parameters"));
    }
    for (option, value) in options.iter_mut() {
        match (option.as_str(), &*value) {
            ("enabled", Value::Bool(_)) => {}
            ("enabled", Value::String(text)) if matches!(text.as_str(), "true" | "false") => {
                *value = (text == "true").into();
            }
            ("enabled", other) => {
                let text = java_text(other);
                let why = "as only [true] or [false] are allowed.";
                return Err(mapping_error(format!("Failed to parse value [{text}] {why}")));
            }
            ("includes" | "excludes", Value::Array(_)) => {
                let patterns = names(option, value).map_err(|_| {
                    mapping_error(format!("[{option}] of metadata field [_source] must be a list of names"))
                })?;
                if patterns.len() > MOST_PATTERNS || patterns.iter().any(|p| p.len() > LONGEST_PATTERN) {
                    return Err(mapping_error(format!(
                        "[{option}] of metadata field [_source] can have {MOST_PATTERNS} names of \
                         {LONGEST_PATTERN} bytes at most"
                    )));
                }
                *value = patterns.into();
            }
            ("includes" | "excludes", _) => {
                return Err(mapping_error(format!(
                    "[{option}] of metadata field [_source] must be a list of names"
                )));
            }
            ("mode", mode) => check_mode(&java_text(mode)).map_err(mapping_error)?,
            _ => {
                return Err(mapping_error(format!(
                    "unknown parameter [{option}] on metadata field [_source]"
                )));
            }
        }
    }
    // Elasticsearch has stopped to follow the mode here: there is a setting
    // for it.
    options.remove("mode");
    options.retain(|_, value| value != &Value::Bool(true) && value.as_array().is_none_or(|v| !v.is_empty()));
    Ok(())
}

/// Refuses what is not the name of a source mode.
pub fn check_mode(mode: &str) -> std::result::Result<(), String> {
    const MODES: &[&str] = &["disabled", "stored", "synthetic", "columnar_stored"];
    match MODES.iter().any(|known| known.eq_ignore_ascii_case(mode)) {
        true => Ok(()),
        false => Err(format!("unknown source mode [{mode}], must be one of [{}]", MODES.join(", "))),
    }
}

/// What a mapping says about `_source` stands once there are documents.
pub(crate) fn merge_source(known: Option<&Value>, new: &Value) -> Result<()> {
    let nothing = Value::Object(Map::new());
    let known = known.unwrap_or(&nothing);
    if known == new {
        return Ok(());
    }
    let mut reason = "Mapper for [_source] conflicts with existing mapper:".to_string();
    for (option, default) in [
        ("enabled", Value::Bool(true)),
        ("includes", Value::Array(vec![])),
        ("excludes", Value::Array(vec![])),
    ] {
        let said = |options: &Value| java_text(options.get(option).unwrap_or(&default));
        let (from, to) = (said(known), said(new));
        if from != to {
            reason.push_str(&format!("\n\tCannot update parameter [{option}] from [{from}] to [{to}]"));
        }
    }
    Err(Problem::bad("illegal_argument_exception", reason).into())
}

/// The fields of a document to return. Names are paths (`price.amount`)
/// and may use `*`; naming an object keeps everything inside it.
///
/// In `includes`, a `*` stands for one name or a part of it, and `**` for
/// one or more names. If one of `excludes` has a `*`, or the filter is
/// `across`, it stands for any part of a path in all of them. That is how
/// Elasticsearch reads them.
///
/// A name in a document may have dots itself: what is written as
/// `{"a": {"b.c": 1}}` is in `a.b` like what is written as an object.
///
/// An object or list that loses all it had is not returned either. Where a
/// `*` stands for any part of a path it stays as an empty field, and it is
/// lists that lose their empty members.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFilter {
    /// Empty keeps every field that is not excluded.
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    /// Whether to leave out vectors that are not named; if nothing is said it
    /// depends on the index.
    pub exclude_vectors: Option<bool>,
    /// Paths of fields that are kept whatever the others say.
    pub always: Vec<String>,
    /// Paths of fields that are left out as if they had never been there: what
    /// they were in stays, even with nothing in it.
    pub without: Vec<String>,
    /// Whether a `*` stands for any part of a path in any case. In
    /// Elasticsearch it does wherever it has taken the source apart before:
    /// for nested objects, for what an update returns, next to `fields`, and
    /// if it has put vectors back.
    pub across: bool,
}

impl SourceFilter {
    pub fn from_json(value: &Value) -> Result<Self> {
        match value {
            Value::Object(options) => {
                let mut filter = Self::default();
                for (key, value) in options {
                    match (key.as_str(), value) {
                        ("includes" | "include", Value::Array(_) | Value::String(_)) => {
                            filter.includes = names(key, value)?;
                        }
                        ("excludes" | "exclude", Value::Array(_) | Value::String(_)) => {
                            filter.excludes = names(key, value)?;
                        }
                        ("exclude_vectors", Value::Bool(_) | Value::String(_)) => {
                            filter.exclude_vectors = Some(flag(key, value)?);
                        }
                        _ => return Err(unknown_key(key, value)),
                    }
                }
                Ok(filter)
            }
            Value::Array(_) | Value::String(_) => {
                Ok(Self { includes: names("_source", value)?, ..Self::default() })
            }
            other => Err(parsing(format!(
                "Expected one of [VALUE_BOOLEAN, VALUE_STRING, START_ARRAY, START_OBJECT] but found [{}]",
                token(other)
            ))),
        }
    }

    /// Whether it names any fields.
    pub fn chooses(&self) -> bool {
        !self.includes.is_empty() || !self.excludes.is_empty() || !self.without.is_empty()
    }

    /// The wanted fields of a document given as JSON text.
    pub fn apply_to_text(&self, raw: &str) -> Result<Box<RawValue>> {
        self.pick(&serde_json::from_str(raw).map_err(Error::internal)?)
    }

    /// The wanted ones of a document's fields, as they were written. Only
    /// what is wanted in part is taken apart.
    pub fn pick(&self, fields: &Fields<'_>) -> Result<Box<RawValue>> {
        let mut out = String::new();
        self.pick_fields(fields, "", &mut out)?;
        RawValue::from_string(out).map_err(Error::internal)
    }

    /// Writes an object with the wanted ones of its fields. Returns whether
    /// there are any.
    fn pick_fields(&self, fields: &Fields<'_>, prefix: &str, out: &mut String) -> Result<bool> {
        out.push('{');
        let start = out.len();
        for (key, value) in fields.iter() {
            let path = path_in(prefix, key);
            let kept = self.keeps(&path);
            if kept == Kept::Not {
                continue;
            }
            let before = out.len();
            if before > start {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(key).map_err(Error::internal)?);
            out.push(':');
            let any = match kept == Kept::Wanted && self.keeps_whole(&path) {
                true => {
                    out.push_str(value.get());
                    true
                }
                false => self.pick_value(value.get(), &path, kept == Kept::Wanted, false, out)?,
            };
            if !any {
                out.truncate(before);
            }
        }
        let any = out.len() > start;
        out.push('}');
        Ok(any)
    }

    /// Writes what is wanted of a value, which may be a member of a list,
    /// and returns whether it is there at all.
    fn pick_value(
        &self,
        raw: &str,
        path: &str,
        wanted: bool,
        listed: bool,
        out: &mut String,
    ) -> Result<bool> {
        match raw.as_bytes().first() {
            Some(b'{') => {
                let fields: Fields<'_> = serde_json::from_str(raw).map_err(Error::internal)?;
                let any = self.pick_fields(&fields, path, out)?;
                Ok(any
                    || (wanted
                        && self.stays_empty(
                            self.is_empty(fields.iter().map(|(key, _)| key), path),
                            path,
                            listed,
                        )))
            }
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_str(raw).map_err(Error::internal)?;
                let was_empty = items.is_empty();
                out.push('[');
                let start = out.len();
                for item in items {
                    let before = out.len();
                    if before > start {
                        out.push(',');
                    }
                    if !self.pick_value(item.get(), path, wanted, true, out)? {
                        out.truncate(before);
                    }
                }
                let any = out.len() > start;
                out.push(']');
                Ok(any || (wanted && self.stays_empty(was_empty, path, listed)))
            }
            _ => {
                if wanted {
                    out.push_str(raw);
                }
                Ok(wanted)
            }
        }
    }

    /// Whether an object at `path` has none of the fields that others can be
    /// about.
    fn is_empty<'a>(&self, mut keys: impl Iterator<Item = &'a str>, path: &str) -> bool {
        let is_without = |key: &str| {
            let inside = |without: &String| {
                let rest = without.strip_prefix(path).and_then(|rest| rest.strip_prefix('.'));
                rest.is_some_and(|rest| rest == key)
            };
            self.without.iter().any(inside)
        };
        keys.all(is_without)
    }

    /// Whether the value at `path` is returned with nothing in it, as a member
    /// of a list or as a field. Where nothing is excluded, it can only have
    /// lost what is as if it had never been there.
    fn stays_empty(&self, was_empty: bool, path: &str, listed: bool) -> bool {
        if self.is_across() && reaches_into(&self.excludes, path) { !listed } else { was_empty }
    }

    /// Whether a `*` stands for more than one name.
    fn is_across(&self) -> bool {
        self.across || self.excludes.iter().any(|pattern| pattern.contains('*'))
    }

    /// `source` with only the wanted fields.
    pub fn apply(&self, source: &Value) -> Value {
        let Value::Object(object) = source else { return source.clone() };
        Value::Object(self.object(object, ""))
    }

    /// Whether nothing of the field at `path` is left out.
    pub fn keeps_whole(&self, path: &str) -> bool {
        let is_whole = || !reaches_into(&self.excludes, path) && !reaches_into(&self.without, path);
        self.is_always_kept(path) || self.wants(path) == Kept::Wanted && is_whole()
    }

    fn is_always_kept(&self, path: &str) -> bool {
        self.always.iter().any(|always| always == path)
    }

    /// Whether the field at `path` is left out with all that is in it.
    pub fn drops(&self, path: &str) -> bool {
        self.keeps(path) == Kept::Not
    }

    /// Whether the value of the field at `path` is returned.
    pub fn shows(&self, path: &str) -> bool {
        self.keeps(path) == Kept::Wanted
    }

    fn keeps(&self, path: &str) -> Kept {
        if self.is_always_kept(path) {
            return Kept::Wanted;
        }
        match self.wants(path) {
            Kept::Not if reaches_into(&self.always, path) => Kept::Perhaps,
            kept => kept,
        }
    }

    fn wants(&self, path: &str) -> Kept {
        // Named itself, or inside something named.
        let names = |pattern: &String| may_concern(pattern, path) && glob_around(pattern, path);
        if self.excludes.iter().any(names) || self.without.iter().any(|without| without == path) {
            return Kept::Not;
        }
        if self.includes.is_empty() {
            return Kept::Wanted;
        }
        let across = self.is_across();
        let keeps = |pattern: &String| match pattern.contains('*') {
            _ if !may_concern(pattern, path) => Kept::Not,
            true if !across => name_by_name(pattern, path),
            _ if names(pattern) => Kept::Wanted,
            _ if reaches_into(std::slice::from_ref(pattern), path) => Kept::Perhaps,
            _ => Kept::Not,
        };
        self.includes.iter().map(keeps).max().unwrap_or(Kept::Not)
    }

    fn object(&self, object: &Map<String, Value>, prefix: &str) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, inner) in object {
            let path = path_in(prefix, key);
            let part = match self.keeps(&path) {
                Kept::Not => None,
                Kept::Wanted if self.keeps_whole(&path) => Some(inner.clone()),
                kept => self.part(inner, &path, kept == Kept::Wanted, false),
            };
            out.extend(part.map(|part| (key.clone(), part)));
        }
        out
    }

    /// What is wanted of a value, which may be a member of a list.
    fn part(&self, value: &Value, path: &str, wanted: bool, listed: bool) -> Option<Value> {
        let stays = |any: bool, was_empty: bool| any || (wanted && self.stays_empty(was_empty, path, listed));
        match value {
            Value::Object(object) => {
                let part = self.object(object, path);
                stays(!part.is_empty(), self.is_empty(object.keys().map(String::as_str), path))
                    .then_some(Value::Object(part))
            }
            Value::Array(items) => {
                let part = items.iter().filter_map(|item| self.part(item, path, wanted, true));
                let part: Vec<Value> = part.collect();
                stays(!part.is_empty(), items.is_empty()).then_some(Value::Array(part))
            }
            scalar => wanted.then(|| scalar.clone()),
        }
    }
}

fn path_in<'a>(prefix: &str, key: &'a str) -> Cow<'a, str> {
    if prefix.is_empty() { key.into() } else { format!("{prefix}.{key}").into() }
}

/// Whether `pattern` can be about `path`, or something in it or around it, as
/// far as their first letters say. Every field of every hit is held against
/// every name, and most of them end here.
fn may_concern(pattern: &str, path: &str) -> bool {
    match (pattern.as_bytes().first(), path.as_bytes().first()) {
        (Some(b'*'), _) | (None, _) | (_, None) => true,
        (wanted, first) => wanted == first,
    }
}

/// Whether one of `patterns` may name something in the object at `path`.
fn reaches_into(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| may_concern(pattern, path) && reaches(pattern, path))
}

fn reaches(pattern: &str, path: &str) -> bool {
    let literal = pattern.split('*').next().unwrap_or_default();
    let inside = |rest: &str| rest.starts_with('.');
    literal.strip_prefix(path).is_some_and(inside)
        || (literal.len() < pattern.len()
            && (path.starts_with(literal) || literal.strip_prefix(path) == Some(".")))
}

/// What a pattern that is read name by name makes of the field at `path`.
fn name_by_name(pattern: &str, path: &str) -> Kept {
    let length = pattern.split('.').count();
    if length >= u128::BITS as usize {
        // No document is as deep.
        return Kept::Not;
    }
    // A bit for each name of the pattern that may be the next one.
    let mut places: u128 = 1;
    for name in path.split('.') {
        if places >> length & 1 == 1 {
            break;
        }
        let next = pattern.split('.').enumerate().filter(|(at, _)| places >> at & 1 == 1);
        let next = next.map(|(at, wanted)| match wanted {
            // One name or more.
            "**" => 0b11 << at,
            _ if glob(wanted, name) => 1 << (at + 1),
            _ => 0,
        });
        places = next.fold(0, |places, place| places | place);
    }
    match places {
        0 => Kept::Not,
        places if places >> length & 1 == 1 => Kept::Wanted,
        _ => Kept::Perhaps,
    }
}

/// What becomes of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kept {
    Not,
    /// It is not named, but something inside it may be.
    Perhaps,
    Wanted,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{CURRENT_FORMAT, Mapping};

    fn config(source: Value, mode: Option<&str>) -> Result<IndexConfig> {
        let mapping = Mapping::from_request(&json!({ "_source": source }))?;
        let mut config = IndexConfig { format: CURRENT_FORMAT, mapping, ..IndexConfig::default() };
        config.settings.extend(mode.map(|mode| ("mapping.source.mode".to_string(), mode.into())));
        Ok(config)
    }

    #[test]
    fn the_mapping_and_the_setting_say_what_is_kept() {
        let raw = r#"{"a":1.50,"b":{"c":2,"secret":3},"ab":[{"x":1}]}"#;
        let kept = |source: Value, mode| {
            let kept = KeptSource::of(&config(source, mode).unwrap());
            kept.apply(raw.into()).unwrap().map(Cow::into_owned)
        };
        let whole = Some(raw.to_string());
        for (source, mode) in [
            (json!({}), None),
            (json!({ "enabled": "true", "includes": [], "excludes": [] }), Some("STORED")),
            // Has no effect in Elasticsearch either.
            (json!({ "mode": "disabled" }), None),
        ] {
            assert_eq!(kept(source.clone(), mode), whole, "{source}");
        }
        for (source, mode) in [
            (json!({ "enabled": "false" }), None),
            (json!({ "enabled": false, "includes": ["a"] }), Some("stored")),
            (json!({ "enabled": true }), Some("disabled")),
        ] {
            assert_eq!(kept(source.clone(), mode), None, "{source}");
        }
        let part = kept(json!({ "includes": ["a", "b"], "excludes": ["*.secret"] }), None);
        assert_eq!(part.as_deref(), Some(r#"{"a":1.50,"b":{"c":2}}"#));
        let part = kept(json!({ "includes": ["*b"], "excludes": ["*.secret"] }), None);
        assert_eq!(part.as_deref(), Some(r#"{"ab":[{"x":1}],"b":{"c":2}}"#));
        assert_eq!(kept(json!({ "includes": ["z"] }), None).as_deref(), Some("{}"));

        let mut old = config(json!({ "enabled": false }), None).unwrap();
        old.format = 2;
        assert_eq!(KeptSource::of(&old), KeptSource::Whole);
    }

    #[test]
    fn names_that_begin_otherwise_are_of_no_concern() {
        let texts = |letters: &str, most: usize| {
            let mut texts = vec![String::new()];
            let mut from = 0;
            for _ in 0..most {
                let longer =
                    texts[from..].iter().flat_map(|t| letters.chars().map(move |c| format!("{t}{c}")));
                let longer: Vec<String> = longer.collect();
                from = texts.len();
                texts.extend(longer);
            }
            texts
        };
        let paths = texts("ab.", 5);
        for pattern in texts("ab.*", 4) {
            for path in paths.iter().filter(|path| !may_concern(&pattern, path)) {
                assert!(!glob_around(&pattern, path), "{pattern} {path}");
                assert!(!reaches(&pattern, path), "{pattern} {path}");
                assert_eq!(name_by_name(&pattern, path), Kept::Not, "{pattern} {path}");
            }
        }
    }

    /// The answers are those of Elasticsearch 9.6.
    #[test]
    fn what_loses_everything_goes() {
        let doc = json!({
            "a": { "b": { "c": 1, "x": 2 }, "e": {}, "l": [] },
            "r": [{ "p": 1 }, { "p": 2, "q": 3 }, {}, 5],
            "g": [[{ "p": 1 }], [], [[{ "p": 2 }]], "x"],
        });
        let a = json!({ "e": {}, "l": [] });
        for (excludes, field, left) in [
            (vec!["a.b.c", "a.b.x"], "a", a.clone()),
            (vec!["a.b"], "a", a),
            (vec!["a.b", "a.e", "a.l"], "a", Value::Null),
            (vec!["r.p"], "r", json!([{ "q": 3 }, {}, 5])),
            (vec!["g.p"], "g", json!([[], "x"])),
            // With a star, wherever it is.
            (vec!["a.*"], "a", json!({})),
            (vec!["a.b.c", "a.b.x", "*.z"], "a", json!({ "b": {}, "e": {}, "l": [] })),
            (vec!["*.p", "*.q"], "r", json!([5])),
            (vec!["*.p"], "g", json!(["x"])),
            (vec!["*.z"], "g", json!([[{ "p": 1 }], [[{ "p": 2 }]], "x"])),
        ] {
            let excludes: Vec<String> = excludes.into_iter().map(str::to_owned).collect();
            let filter = SourceFilter { excludes, ..SourceFilter::default() };
            let text = filter.apply_to_text(&doc.to_string()).unwrap();
            let picked: Value = serde_json::from_str(text.get()).unwrap();
            assert_eq!(picked[field], left, "{:?}", filter.excludes);
            assert_eq!(filter.apply(&doc), picked, "{:?}", filter.excludes);
        }
    }

    /// The answers are those of Elasticsearch 9.6 for nested objects.
    #[test]
    fn what_had_only_vectors_stays() {
        let doc = json!({ "a": { "k": "p", "b": [{ "v": 1 }, { "k": "x", "v": 2 }, {}], "c": { "v": 3 } } });
        let b = |b: Value| json!({ "b": b, "c": {}, "k": "p" });
        let all = json!([{}, { "k": "x" }, {}]);
        for (includes, excludes, left) in [
            (vec![], vec![], b(all.clone())),
            (vec![], vec!["zz"], b(all.clone())),
            (vec![], vec!["a.k"], json!({ "b": all, "c": {} })),
            (vec!["*"], vec![], b(all.clone())),
            (vec!["a.b"], vec![], json!({ "b": all })),
            (vec!["a.b"], vec!["a.b.k"], json!({ "b": [] })),
            (vec![], vec!["*z"], b(json!([{ "k": "x" }]))),
        ] {
            let names = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect();
            let (includes, excludes) = (names(includes), names(excludes));
            let without = vec!["a.b.v".to_owned(), "a.c.v".to_owned()];
            let filter =
                SourceFilter { includes, excludes, without, across: true, ..SourceFilter::default() };
            let text = filter.apply_to_text(&doc.to_string()).unwrap();
            let picked: Value = serde_json::from_str(text.get()).unwrap();
            assert_eq!(picked["a"], left, "{filter:?}");
            assert_eq!(filter.apply(&doc), picked, "{filter:?}");
        }
    }

    #[test]
    fn options_of_the_source_are_checked() {
        for (source, why) in [
            (json!(false), "[_source] config must be an object"),
            (json!({ "enabled": "maybe" }), "Failed to parse value [maybe] as only"),
            (json!({ "enabled": false, "mode": "stored" }), "Cannot set both [mode] and [enabled]"),
            (json!({ "nope": 1 }), "unknown parameter [nope] on metadata field [_source]"),
            (json!({ "mode": "nope" }), "unknown source mode [nope]"),
            (json!({ "includes": "a" }), "must be a list of names"),
            (json!({ "excludes": [null] }), "must be a list of names"),
            (json!({ "excludes": vec!["a"; 1025] }), "1024 names"),
            (json!({ "includes": ["a".repeat(1025)] }), "1024 bytes"),
        ] {
            let error = config(source.clone(), None).unwrap_err().to_string();
            assert!(error.contains(why), "{source}: {error}");
        }
    }

    #[test]
    fn what_is_kept_stays_so() {
        let request = |source: Value| Mapping::from_request(&json!({ "_source": source })).unwrap();
        let mut index = config(json!({ "includes": ["a"] }), None).unwrap();
        assert_eq!(json!(index.mapping), json!({ "_source": { "includes": ["a"] } }));
        for same in [json!({ "includes": ["a"] }), json!({ "enabled": true, "includes": ["a"] })] {
            assert!(!index.grow(&request(same)).unwrap());
        }
        let error = index.grow(&request(json!({ "enabled": false }))).unwrap_err().to_string();
        assert!(error.contains("[enabled] from [true] to [false]"), "{error}");
        assert!(error.contains("[includes] from [[a]] to [[]]"), "{error}");
        // Said, but as good as nothing.
        let mut plain = config(json!({ "enabled": true }), None).unwrap();
        assert_eq!(json!(plain.mapping), json!({}));
        assert!(!plain.grow(&request(json!({ "excludes": [] }))).unwrap());
        assert!(plain.grow(&request(json!({ "excludes": ["b"] }))).is_err());
    }
}
