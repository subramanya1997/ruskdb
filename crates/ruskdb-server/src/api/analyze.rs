//! `_analyze`: what an analyzer makes of a text.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use ruskdb_analysis::{Analyzer, Custom, Registry, Shown, Stage};
use ruskdb_common::{Error, FieldType, IndexConfig, Problem, Result};
use ruskdb_metastore::Access;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

use super::options::Params;
use super::{ApiError, settings};
use crate::Node;

/// `GET|POST /_analyze`: with what is built in, or defined in the request.
pub(super) async fn analyze(
    State(node): State<Node>,
    Query(params): Query<Params>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let index = params.get("index").cloned();
    run(node, index, "/_analyze".into(), params, body).await
}

/// `GET|POST /{index}/_analyze`: also with what the index defines.
pub(super) async fn analyze_in(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let path = format!("/{index}/_analyze");
    run(node, Some(index), path, params, body).await
}

async fn run(
    node: Node,
    index: Option<String>,
    path: String,
    params: Params,
    body: Bytes,
) -> Result<Response, ApiError> {
    check_params(&path, &params)?;
    let request = Request::parse(&body)?;
    request.validate(index.is_some())?;
    let config = match index {
        Some(name) => {
            let index = node.metastore.index_to_read(&name, node.config.search.manifest_staleness).await?;
            let manifest = node.manifest(&index).await?;
            manifest.check(Access::Read)?;
            Some(manifest.config.clone())
        }
        None => None,
    };
    // A long text takes a while, during which this thread could not answer
    // anyone else.
    let work = tokio::task::spawn_blocking(move || request.answer(config.as_ref()));
    let answer = work.await.map_err(Error::internal)??;
    Ok(([("content-type", "application/json")], answer).into_response())
}

fn check_params(path: &str, params: &Params) -> Result<()> {
    let known = ["index", "pretty", "human", "error_trace", "filter_path", "format"];
    let mut others: Vec<String> = params
        .keys()
        .filter(|name| !known.contains(&name.as_str()))
        .map(|name| format!("[{name}]"))
        .collect();
    others.sort();
    if others.is_empty() {
        return Ok(());
    }
    let word = if others.len() == 1 { "parameter" } else { "parameters" };
    Err(Error::invalid(format!("request [{path}] contains unrecognized {word}: {}", others.join(", "))))
}

const PARSE_EXCEPTION: &str = "x_content_parse_exception";

/// The body of a request, which must say where in it a mistake is.
struct Body<'a>(&'a [u8]);

impl Body<'_> {
    /// Line and column of a part of the body, both from one.
    fn place(&self, part: &RawValue) -> String {
        let at = (part.get().as_ptr() as usize).saturating_sub(self.0.as_ptr() as usize);
        let before = &self.0[..at.min(self.0.len())];
        let line = before.iter().filter(|b| **b == b'\n').count() + 1;
        let start = before.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        // Characters, not bytes.
        let column = before[start..].iter().filter(|b| **b & 0xc0 != 0x80).count() + 1;
        format!("{line}:{column}")
    }

    fn mistake(&self, part: &RawValue, what: impl std::fmt::Display) -> Error {
        let reason = format!("[{}] [analyze_request] {what}", self.place(part));
        Problem::bad(PARSE_EXCEPTION, reason).into()
    }

    /// A value of the wrong sort inside a field that takes a list.
    fn mistake_in(&self, part: &RawValue, field: &str, kind: &'static str, reason: String) -> Error {
        let what = format!("[{}] [analyze_request] failed to parse field [{field}]", self.place(part));
        Problem::bad(PARSE_EXCEPTION, what).because(Problem::bad(kind, reason)).into()
    }

    fn malformed(&self, error: serde_json::Error) -> Error {
        let (line, column) = (error.line(), error.column());
        if error.is_eof() {
            let reason = format!("[{line}:{column}] Unexpected end of file");
            return Problem::bad("x_content_e_o_f_exception", reason).into();
        }
        let text = error.to_string();
        let text = text.split(" at line ").next().unwrap_or_default();
        Problem::bad(PARSE_EXCEPTION, format!("[{line}:{column}] {text}")).into()
    }
}

/// What a value is, in the words of Elasticsearch's parser.
fn sort_of(value: &RawValue) -> &'static str {
    match value.get().as_bytes().first() {
        Some(b'"') => "VALUE_STRING",
        Some(b'{') => "START_OBJECT",
        Some(b'[') => "START_ARRAY",
        Some(b't' | b'f') => "VALUE_BOOLEAN",
        Some(b'n') => "VALUE_NULL",
        _ => "VALUE_NUMBER",
    }
}

/// The members of an object in the order they were written, as parts of the
/// text they were read from.
struct Members<'a>(Vec<(&'a RawValue, &'a RawValue)>);

impl<'de> serde::Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = Members<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members<'de>, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Reader)
    }
}

/// What a request asks for.
#[derive(Default)]
struct Request {
    texts: Vec<String>,
    analyzer: Option<String>,
    normalizer: Option<String>,
    field: Option<String>,
    tokenizer: Option<Value>,
    filters: Vec<Value>,
    char_filters: Vec<Value>,
    explain: bool,
    /// Which details to show; all of them when none are named.
    attributes: Vec<String>,
}

impl Request {
    fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() {
            let reason = "request body or source parameter is required";
            return Err(Problem::bad("parse_exception", reason).into());
        }
        let body = Body(bytes);
        let whole: &RawValue = serde_json::from_slice(bytes).map_err(|e| body.malformed(e))?;
        if sort_of(whole) != "START_OBJECT" {
            let what = format!("Expected START_OBJECT but was: {}", sort_of(whole));
            return Err(body.mistake(whole, what));
        }
        let Members(members) = serde_json::from_str(whole.get()).map_err(|e| body.malformed(e))?;
        let mut request = Self::default();
        let mut seen: Vec<String> = Vec::new();
        for (key, value) in members {
            let name: String = serde_json::from_str(key.get()).map_err(|e| body.malformed(e))?;
            if seen.contains(&name) {
                let reason = format!("[{}] Duplicate field '{name}'", body.place(key));
                return Err(Problem::bad(PARSE_EXCEPTION, reason).into());
            }
            request.set(&body, &name, key, value)?;
            seen.push(name);
        }
        Ok(request)
    }

    fn set(&mut self, body: &Body<'_>, name: &str, key: &RawValue, value: &RawValue) -> Result<()> {
        let sort = sort_of(value);
        let wrong = || body.mistake(value, format!("{name} doesn't support values of type: {sort}"));
        let text = || match sort {
            "VALUE_STRING" => string(body, value),
            _ => Err(wrong()),
        };
        match name {
            "text" => self.texts = strings(body, name, value)?,
            "attributes" => self.attributes = strings(body, name, value)?,
            "analyzer" => self.analyzer = Some(text()?),
            "normalizer" => self.normalizer = Some(text()?),
            "field" => self.field = Some(text()?),
            "tokenizer" => match sort {
                "VALUE_STRING" | "START_OBJECT" => self.tokenizer = Some(parsed(body, value)?),
                _ => return Err(wrong()),
            },
            "filter" => self.filters = components(body, name, value)?,
            "char_filter" => self.char_filters = components(body, name, value)?,
            "explain" => {
                self.explain = match value.get() {
                    "true" | "\"true\"" => true,
                    "false" | "\"false\"" => false,
                    _ if sort == "VALUE_STRING" => {
                        let given = string(body, value)?;
                        let reason =
                            format!("Failed to parse value [{given}] as only [true] or [false] are allowed.");
                        return Err(body.mistake_in(value, name, "illegal_argument_exception", reason));
                    }
                    _ => return Err(wrong()),
                }
            }
            _ => return Err(body.mistake(key, format!("unknown field [{name}]"))),
        }
        Ok(())
    }

    fn validate(&self, has_index: bool) -> Result<()> {
        let extras = self.tokenizer.is_some() || !self.filters.is_empty() || !self.char_filters.is_empty();
        let normalizer = self.normalizer.is_some();
        let checks = [
            (self.texts.is_empty(), "text is missing"),
            (normalizer && !has_index, "index is required if normalizer is specified"),
            (
                normalizer && (self.tokenizer.is_some() || self.analyzer.is_some()),
                "tokenizer/analyze should be null if normalizer is specified",
            ),
            (extras && self.analyzer.is_some(), "cannot define extra components on a named analyzer"),
            (extras && normalizer, "cannot define extra components on a named normalizer"),
            (extras && self.field.is_some(), "cannot define extra components on a field-specific analyzer"),
        ];
        let wrong = checks.iter().filter(|(wrong, _)| *wrong).enumerate();
        let reasons: String = wrong.map(|(i, (_, reason))| format!("{}: {reason};", i + 1)).collect();
        if reasons.is_empty() {
            return Ok(());
        }
        let reason = format!("Validation Failed: {reasons}");
        Err(Problem::bad("action_request_validation_exception", reason).into())
    }

    fn answer(&self, index: Option<&IndexConfig>) -> Result<String> {
        let registry = match index {
            Some(index) => Registry::for_requests(&index.analysis, settings::gram_limits(index))?,
            None => Registry::global(),
        };
        let limits = index.map(settings::analyze_limits).unwrap_or_default();
        let (name, analyzer) = self.choose(index, &registry)?;
        let answer = if !self.explain {
            let tokens = analyzer.analyze(&self.texts, &limits)?.tokens;
            serde_json::to_string(&Answer { tokens: tokens.iter().map(Brief).collect() })
        } else {
            let show = |stage| StageShown { stage, attributes: &self.attributes };
            if analyzer.is_custom() {
                let analysis = analyzer.explain(&self.texts, &limits)?;
                let char_filters = analysis.char_filters.iter();
                serde_json::to_string(&Explained {
                    detail: Detail::Custom {
                        custom_analyzer: true,
                        charfilters: char_filters
                            .map(|(name, texts)| CharFilterShown { name, filtered_text: texts })
                            .collect(),
                        tokenizer: show(&analysis.tokenizer),
                        tokenfilters: analysis.filters.iter().map(show).collect(),
                    },
                })
            } else {
                let stage = Stage { name, ..analyzer.analyze(&self.texts, &limits)? };
                serde_json::to_string(&Explained {
                    detail: Detail::Named { custom_analyzer: false, analyzer: show(&stage) },
                })
            }
        };
        answer.map_err(Error::internal)
    }

    /// The analyzer to use, and what it is called.
    fn choose(&self, index: Option<&IndexConfig>, registry: &Registry) -> Result<(String, Analyzer)> {
        let global = if index.is_none() { "global " } else { "" };
        let analyzer = |name: &str| match registry.find_analyzer(name)? {
            Some(analyzer) => Ok((name.to_string(), analyzer)),
            None => Err(Error::invalid(format!("failed to find {global}analyzer [{name}]"))),
        };
        let normalizer = |name: &str| match registry.find_normalizer(name)? {
            Some(normalizer) => Ok((name.to_string(), normalizer)),
            None => Err(Error::invalid(format!("failed to find normalizer under [{name}]"))),
        };
        if let Some(name) = &self.normalizer {
            return normalizer(name);
        }
        if let Some(name) = &self.analyzer {
            return analyzer(name);
        }
        if let Some(field) = &self.field {
            let index = index
                .ok_or_else(|| Error::invalid("analysis based on a specific field requires an index"))?;
            let Some(mapping) = index.mapping.get(field) else { return analyzer("default") };
            return match mapping.kind.field_type() {
                Some(FieldType::Text) => analyzer(mapping.text("analyzer").unwrap_or("default")),
                Some(FieldType::Keyword) => match mapping.text("normalizer") {
                    Some(name) => normalizer(name),
                    None => analyzer("keyword"),
                },
                _ => Err(Error::invalid(format!(
                    "Can't process field [{field}], Analysis requests are only supported on tokenized fields"
                ))),
            };
        }
        if self.tokenizer.is_none() && self.filters.is_empty() && self.char_filters.is_empty() {
            return analyzer("default");
        }
        let custom = Custom {
            tokenizer: self.tokenizer.as_ref(),
            char_filters: &self.char_filters,
            filters: &self.filters,
        };
        Ok((String::new(), registry.custom(&custom)?))
    }
}

fn parsed(body: &Body<'_>, value: &RawValue) -> Result<Value> {
    // The whole body has been read once, so only what stands for a
    // character can still be wrong, such as half of a surrogate pair.
    serde_json::from_str(value.get()).map_err(|e| {
        let text = e.to_string();
        body.mistake(value, text.split(" at line ").next().unwrap_or_default())
    })
}

fn string(body: &Body<'_>, value: &RawValue) -> Result<String> {
    Ok(match parsed(body, value)? {
        Value::String(text) => text,
        // As it was written.
        _ => value.get().to_string(),
    })
}

/// The entries of a list, or the one there is without a list.
fn items<'a>(body: &Body<'_>, value: &'a RawValue) -> Result<Vec<&'a RawValue>> {
    match sort_of(value) {
        "START_ARRAY" => serde_json::from_str(value.get()).map_err(|e| body.malformed(e)),
        _ => Ok(vec![value]),
    }
}

/// A string or a list of them.
fn strings(body: &Body<'_>, name: &str, value: &RawValue) -> Result<Vec<String>> {
    let sort = sort_of(value);
    if !matches!(sort, "VALUE_STRING" | "START_ARRAY") {
        return Err(body.mistake(value, format!("{name} doesn't support values of type: {sort}")));
    }
    let one = |item: &&RawValue| match sort_of(item) {
        sort @ ("START_ARRAY" | "START_OBJECT" | "VALUE_NULL") => {
            let reason = format!("Expected text at {} but found {sort}", body.place(item));
            Err(body.mistake_in(item, name, "illegal_argument_exception", reason))
        }
        _ => string(body, item),
    };
    items(body, value)?.iter().map(one).collect()
}

/// Filters: names and definitions.
fn components(body: &Body<'_>, name: &str, value: &RawValue) -> Result<Vec<Value>> {
    let sort = sort_of(value);
    if !matches!(sort, "START_OBJECT" | "START_ARRAY") {
        return Err(body.mistake(value, format!("{name} doesn't support values of type: {sort}")));
    }
    let one = |item: &&RawValue| match sort_of(item) {
        "VALUE_STRING" | "START_OBJECT" => parsed(body, item),
        sort => {
            let reason =
                format!("[{}] Expected [VALUE_STRING] or [START_OBJECT], got {sort}", body.place(item));
            Err(body.mistake_in(item, name, PARSE_EXCEPTION, reason))
        }
    };
    items(body, value)?.iter().map(one).collect()
}

#[derive(serde::Serialize)]
struct Answer<'a> {
    tokens: Vec<Brief<'a>>,
}

#[derive(serde::Serialize)]
struct Explained<'a> {
    detail: Detail<'a>,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Detail<'a> {
    Named {
        custom_analyzer: bool,
        analyzer: StageShown<'a>,
    },
    Custom {
        custom_analyzer: bool,
        charfilters: Vec<CharFilterShown<'a>>,
        tokenizer: StageShown<'a>,
        tokenfilters: Vec<StageShown<'a>>,
    },
}

#[derive(serde::Serialize)]
struct CharFilterShown<'a> {
    name: &'a str,
    filtered_text: &'a [String],
}

fn common<M: SerializeMap>(map: &mut M, token: &Shown) -> Result<(), M::Error> {
    map.serialize_entry("token", &token.text)?;
    map.serialize_entry("start_offset", &token.start)?;
    map.serialize_entry("end_offset", &token.end)?;
    map.serialize_entry("type", token.kind)?;
    map.serialize_entry("position", &token.position)
}

/// A token without the details.
struct Brief<'a>(&'a Shown);

impl Serialize for Brief<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        common(&mut map, self.0)?;
        if self.0.length > 1 {
            map.serialize_entry("positionLength", &self.0.length)?;
        }
        map.end()
    }
}

/// A step and its tokens with those of their details that are wanted.
struct StageShown<'a> {
    stage: &'a Stage,
    attributes: &'a [String],
}

impl Serialize for StageShown<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let detailed = |token| Detailed { token, stage: self.stage, attributes: self.attributes };
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("name", &self.stage.name)?;
        map.serialize_entry("tokens", &self.stage.tokens.iter().map(detailed).collect::<Vec<_>>())?;
        map.end()
    }
}

struct Detailed<'a> {
    token: &'a Shown,
    stage: &'a Stage,
    attributes: &'a [String],
}

impl Serialize for Detailed<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let token = self.token;
        let wanted = |name: &str| {
            self.attributes.is_empty() || self.attributes.iter().any(|given| given.eq_ignore_ascii_case(name))
        };
        let mut map = serializer.serialize_map(None)?;
        common(&mut map, token)?;
        if wanted("bytes") {
            map.serialize_entry("bytes", &hex(token.text.as_bytes()))?;
        }
        if self.stage.shows_keyword && wanted("keyword") {
            map.serialize_entry("keyword", &token.keyword)?;
        }
        if self.stage.shows_payload && wanted("payload") {
            map.serialize_entry("payload", &token.payload.as_deref().map(hex))?;
        }
        if wanted("positionLength") {
            map.serialize_entry("positionLength", &token.length)?;
        }
        if self.stage.shows_frequency && wanted("termFrequency") {
            // No filter here counts repeated words into one token.
            map.serialize_entry("termFrequency", &1)?;
        }
        map.end()
    }
}

/// `[66 6f 6f]`.
fn hex(bytes: &[u8]) -> String {
    let digits: Vec<String> = bytes.iter().map(|byte| format!("{byte:x}")).collect();
    format!("[{}]", digits.join(" "))
}
