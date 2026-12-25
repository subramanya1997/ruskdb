//! The `highlight` section of a search.

use ruskdb_common::{Error, Problem, Result, token};
use serde_json::{Map, Value};

use crate::aggs::options::Options;

const SECTION: &str = "highlight";
const FIELD: &str = "highlight_field";
const FIELDS: &str = "fields";

/// Letters a tag may have. It is written once for every match.
const LONGEST_TAG: usize = 1_000;
/// What `tags_schema: styled` stands for.
const STYLES: usize = 10;

fn illegal(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

/// Where fragments may begin and end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scanner {
    Chars,
    Sentence,
    Word,
}

/// How much of a text to analyze.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// As much as the index allows.
    Limit,
    Units(usize),
}

/// What is asked for one field.
#[derive(Debug, Clone)]
pub(super) struct Asked {
    pub kind: Option<String>,
    pub pre_tags: Vec<String>,
    pub post_tags: Vec<String>,
    /// Whether to write what has a meaning in HTML so that it has none.
    pub html: bool,
    /// Zero and less have a meaning of their own.
    pub size: i64,
    /// 0 stands for the whole field.
    pub fragments: usize,
    pub by_score: bool,
    /// How much to show of a field without a match.
    pub no_match: usize,
    pub require_field_match: bool,
    pub query: Option<Value>,
    pub matched_fields: Vec<String>,
    pub fragmenter: Option<String>,
    pub scanner: Option<Scanner>,
    pub boundary_chars: Vec<char>,
    pub boundary_max_scan: usize,
    pub phrase_limit: usize,
    /// Left before the first match of a fragment.
    pub margin: i64,
    pub reach: Option<Reach>,
}

impl Default for Asked {
    fn default() -> Self {
        Self {
            kind: None,
            pre_tags: vec!["<em>".into()],
            post_tags: vec!["</em>".into()],
            html: false,
            size: 100,
            fragments: 5,
            by_score: false,
            no_match: 0,
            require_field_match: true,
            query: None,
            matched_fields: Vec::new(),
            fragmenter: None,
            scanner: None,
            boundary_chars: ".,!? \t\n".chars().collect(),
            boundary_max_scan: 20,
            phrase_limit: 256,
            margin: 6,
            reach: None,
        }
    }
}

/// A list of texts, or one.
fn texts(options: &Options<'_>, key: &'static str) -> Result<Option<Vec<String>>> {
    let text = |value: &Value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    };
    match options.get(key) {
        None => Ok(None),
        Some(Value::Array(list)) => match list.iter().map(text).collect() {
            Some(texts) => Ok(Some(texts)),
            None => Err(options.failed(key, illegal("expected a list of texts"))),
        },
        Some(_) => Ok(options.text(key)?.map(|text| vec![text.to_string()])),
    }
}

fn tags(options: &Options<'_>, key: &'static str) -> Result<Option<Vec<String>>> {
    let tags = texts(options, key)?;
    if tags.iter().flatten().any(|tag| tag.len() > LONGEST_TAG) {
        let reason = format!("a tag can have at most {LONGEST_TAG} characters");
        return Err(options.failed(key, illegal(reason)));
    }
    Ok(tags)
}

/// A number, unless it is the one that says that there is none.
fn count(options: &Options<'_>, key: &'static str) -> Result<Option<usize>> {
    let number = options.whole(key)?.filter(|n| *n != -1);
    Ok(number.map(|n| usize::try_from(n).unwrap_or(0)))
}

impl Asked {
    /// These options, where `options` does not say otherwise.
    fn with(mut self, options: &Options<'_>) -> Result<Self> {
        match options.text("tags_schema")? {
            None => {}
            Some("styled") => {
                self.pre_tags = (1..=STYLES).map(|n| format!("<em class=\"hlt{n}\">")).collect();
                self.post_tags = vec!["</em>".into()];
            }
            Some("default") => {
                Self { pre_tags: self.pre_tags, post_tags: self.post_tags, .. } = Self::default();
            }
            Some(other) => {
                return Err(options.failed("tags_schema", illegal(format!("Unknown tag schema [{other}]"))));
            }
        }
        match (tags(options, "pre_tags")?, tags(options, "post_tags")?) {
            (Some(_), None) => {
                let reason = "pre_tags are set but post_tags are not set";
                return Err(Problem::bad("parsing_exception", reason).into());
            }
            (pre, post) => {
                self.pre_tags = pre.unwrap_or(self.pre_tags);
                self.post_tags = post.unwrap_or(self.post_tags);
            }
        }
        if self.pre_tags.is_empty() || self.post_tags.is_empty() {
            return Err(Problem::bad("parsing_exception", "pre_tags or post_tags must not be empty").into());
        }
        if let Some(kind) = options.text("type")? {
            self.kind = Some(kind.to_string());
        }
        if let Some(encoder) = options.text("encoder")? {
            self.html = encoder == "html";
        }
        if let Some(size) = options.whole("fragment_size")?.filter(|n| *n != -1) {
            self.size = size;
        }
        if let Some(fragments) = options.whole("number_of_fragments")? {
            self.fragments = usize::try_from(fragments).map_err(|_| {
                let reason = "[number_of_fragments] must not be negative";
                options.failed("number_of_fragments", illegal(reason))
            })?;
        }
        if let Some(order) = options.text("order")? {
            self.by_score = order.eq_ignore_ascii_case("score");
        }
        if let Some(size) = count(options, "no_match_size")? {
            self.no_match = size;
        }
        if let Some(required) = options.flag("require_field_match")? {
            self.require_field_match = required;
        }
        if let Some(query) = options.object("highlight_query")? {
            if query.all().is_empty() {
                return Err(options.failed("highlight_query", illegal("query malformed, empty clause found")));
            }
            self.query = options.get("highlight_query").cloned();
        }
        if let Some(fragmenter) = options.text("fragmenter")? {
            self.fragmenter = Some(fragmenter.to_string());
        }
        if let Some(scanner) = options.text("boundary_scanner")? {
            self.scanner = Some(match scanner.to_ascii_lowercase().as_str() {
                "chars" => Scanner::Chars,
                "sentence" => Scanner::Sentence,
                "word" => Scanner::Word,
                _ => {
                    let reason = format!("Unknown boundary scanner [{scanner}]");
                    return Err(options.failed("boundary_scanner", illegal(reason)));
                }
            });
        }
        if let Some(chars) = options.text("boundary_chars")? {
            self.boundary_chars = chars.chars().collect();
        }
        if let Some(most) = count(options, "boundary_max_scan")? {
            self.boundary_max_scan = most;
        }
        if let Some(most) = count(options, "phrase_limit")? {
            self.phrase_limit = most;
        }
        match options.whole("max_analyzed_offset")? {
            None => {}
            Some(-1) => self.reach = Some(Reach::Limit),
            Some(units) if units > 0 => self.reach = Some(Reach::Units(units as usize)),
            Some(_) => {
                let reason = "[max_analyzed_offset] must be a positive integer, or -1";
                return Err(options.failed("max_analyzed_offset", illegal(reason)));
            }
        }
        // These say nothing about the fragments: options for highlighters
        // that are plugins, an old option without a meaning, and a language,
        // of which there is one set of rules here for all.
        options.object("options")?;
        options.flag("highlight_filter")?;
        options.text("boundary_scanner_locale")?;
        Ok(self)
    }
}

/// The `highlight` section of a search request.
#[derive(Debug, Clone)]
pub struct HighlightSpec {
    pub(super) fields: Vec<(String, Asked)>,
}

impl HighlightSpec {
    /// The queries that fields have of their own.
    pub(crate) fn queries(&self) -> impl Iterator<Item = &Value> {
        self.fields.iter().filter_map(|(_, asked)| asked.query.as_ref())
    }

    pub(crate) fn queries_mut(&mut self) -> impl Iterator<Item = &mut Value> {
        self.fields.iter_mut().filter_map(|(_, asked)| asked.query.as_mut())
    }

    pub fn from_json(value: &Value) -> Result<Self> {
        let section = Options::of(SECTION, value)?;
        let base = Asked::default().with(&section)?;
        let not_fields = || {
            let reason = "[fields] can be a single object with any number of fields or an array where each \
                          entry is an object with a single field";
            section.failed(FIELDS, Problem::bad("x_content_parse_exception", reason).into())
        };
        let given: Vec<(&String, &Value)> = match section.get(FIELDS) {
            None => Vec::new(),
            Some(Value::Object(fields)) => fields.iter().collect(),
            Some(Value::Array(items)) => {
                let one = |item: &'_ Value| item.as_object().is_some_and(|item| item.len() == 1);
                if !items.iter().all(one) {
                    return Err(not_fields());
                }
                items.iter().filter_map(Value::as_object).flatten().collect()
            }
            Some(_) => {
                section.object(FIELDS)?;
                Vec::new()
            }
        };
        let empty = Map::new();
        let list = Options::new(FIELDS, &empty);
        let fields = given.into_iter().map(|(name, value)| {
            let asked = Self::field(&base, value).map_err(|why| match &why {
                Error::Problem(problem) if problem.kind == "parsing_exception" => why,
                _ => section.failed(FIELDS, list.failed(name, why)),
            });
            Ok((name.clone(), asked?))
        });
        let fields = fields.collect::<Result<_>>()?;
        section.done()?;
        Ok(Self { fields })
    }

    fn field(base: &Asked, value: &Value) -> Result<Asked> {
        let Value::Object(map) = value else {
            let reason = format!("[{FIELD}] Expected START_OBJECT but was: {}", token(value));
            return Err(Problem::bad("x_content_parse_exception", reason).into());
        };
        let options = Options::new(FIELD, map);
        let mut asked = base.clone().with(&options)?;
        if let Some(margin) = options.whole("fragment_offset")?.filter(|n| *n != -1) {
            asked.margin = margin;
        }
        if let Some(names) = texts(&options, "matched_fields")? {
            asked.matched_fields = names;
        }
        options.done()?;
        Ok(asked)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(value: Value) -> Result<HighlightSpec> {
        HighlightSpec::from_json(&value)
    }

    #[test]
    fn a_field_has_the_options_of_all_and_its_own() {
        let spec = read(json!({
            "pre_tags": ["<b>"], "post_tags": "</b>", "fragment_size": "40", "number_of_fragments": 3,
            "fields": [
                { "a": {} },
                { "b": { "fragment_size": -1, "number_of_fragments": 0, "tags_schema": "styled", "order": "score" } },
            ]
        }));
        let fields = spec.unwrap().fields;
        let [(first, a), (second, b)] = &fields[..] else { panic!("two fields") };
        assert_eq!((first.as_str(), second.as_str()), ("a", "b"));
        assert_eq!((a.size, a.fragments, a.by_score, a.pre_tags[0].as_str()), (40, 3, false, "<b>"));
        assert_eq!((b.size, b.fragments, b.by_score, b.pre_tags.len()), (40, 0, true, STYLES));
        assert!(read(json!({})).unwrap().fields.is_empty());
    }

    #[test]
    fn errors_say_where_they_are() {
        let told = |value: Value| {
            let Err(Error::Problem(problem)) = read(value) else { panic!("should be refused") };
            serde_json::to_value(problem.with_root()).unwrap()
        };
        let whole = told(json!({ "number_of_fragments": -1 }));
        assert_eq!(whole["reason"], "[highlight] failed to parse field [number_of_fragments]");
        assert_eq!(whole["caused_by"]["reason"], "[number_of_fragments] must not be negative");
        let field = told(json!({ "fields": { "t": { "foo": 1 } } }));
        assert_eq!(field["reason"], "[highlight] failed to parse field [fields]");
        assert_eq!(field["caused_by"]["reason"], "[fields] failed to parse field [t]");
        assert_eq!(field["root_cause"][0]["reason"], "[highlight_field] unknown field [foo]");
        assert_eq!(told(json!({ "pre_tags": "<b>" }))["type"], "parsing_exception");
        assert_eq!(told(json!({ "pre_tags": [], "post_tags": [] }))["type"], "parsing_exception");
        for wrong in [
            json!({ "fields": 1 }),
            json!({ "fields": null }),
            json!({ "fields": ["t"] }),
            json!({ "fields": [{ "a": {}, "b": {} }] }),
            json!({ "fields": { "t": null } }),
            json!({ "max_analyzed_offset": 0 }),
            json!({ "matched_fields": ["t"], "fields": {} }),
            json!({ "highlight_query": {} }),
            json!({ "boundary_scanner": "foo" }),
            json!({ "require_field_match": 1 }),
            json!({ "pre_tags": "x".repeat(LONGEST_TAG + 1), "post_tags": "" }),
        ] {
            assert_eq!(told(wrong.clone())["type"], "x_content_parse_exception", "{wrong}");
        }
    }
}
