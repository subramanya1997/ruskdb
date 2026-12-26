//! `_analyze`: what an analyzer makes of a text.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use ruskdb_analysis::{Analyzer, Custom, Registry, Shown, Stage, SynonymSets, sets_of_filters};
use ruskdb_common::{AnalysisConfig, Error, FieldType, IndexConfig, Part, Problem, Result, SynonymVersion};
use ruskdb_metastore::Access;
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

use super::options::{Params, only_known};
use super::written::{Body, PARSE_EXCEPTION, sort_of};
use super::{ApiError, settings};
use crate::Node;
use crate::warnings::about_filters;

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
    only_known(&path, &params, &["index"])?;
    let request = Request::parse(&body)?;
    request.validate(index.is_some())?;
    let index = match index {
        Some(name) => {
            let index = node.metastore.index_to_read(&name, node.config.search.manifest_staleness).await?;
            let manifest = node.manifest(&index).await?;
            manifest.check(Access::Read)?;
            Some(manifest)
        }
        None => None,
    };
    let config = index.as_ref().map(|manifest| &manifest.config);
    let versions = request.synonyms(&node, config).await?;
    let sets = node.search.synonyms(&versions).await?;
    let turn = node.turn_at_showing(&versions).await?;
    // A long text takes a while, during which this thread could not answer
    // anyone else.
    let work = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        request.answer(index.as_ref().map(|manifest| &manifest.config), sets)
    });
    let answer = work.await.map_err(Error::internal)??;
    Ok(([("content-type", "application/json")], answer).into_response())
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
        let body = Body { text: bytes, name: "analyze_request" };
        let mut request = Self::default();
        body.members(body.whole()?, |name, key, value| request.set(&body, name, key, value))?;
        Ok(request)
    }

    fn set<'a>(&mut self, body: &Body<'a>, name: &str, key: &'a RawValue, value: &'a RawValue) -> Result<()> {
        let sort = sort_of(value);
        let wrong = || body.mistake(value, format!("{name} doesn't support values of type: {sort}"));
        let text = || match sort {
            "VALUE_STRING" => body.string(value),
            _ => Err(wrong()),
        };
        match name {
            "text" => self.texts = strings(body, name, value)?,
            "attributes" => self.attributes = strings(body, name, value)?,
            "analyzer" => self.analyzer = Some(text()?),
            "normalizer" => self.normalizer = Some(text()?),
            "field" => self.field = Some(text()?),
            "tokenizer" => match sort {
                "VALUE_STRING" | "START_OBJECT" => self.tokenizer = Some(body.parsed(value)?),
                _ => return Err(wrong()),
            },
            "filter" => self.filters = components(body, name, value)?,
            "char_filter" => self.char_filters = components(body, name, value)?,
            "explain" => {
                self.explain = match value.get() {
                    "true" | "\"true\"" => true,
                    "false" | "\"false\"" => false,
                    _ if sort == "VALUE_STRING" => {
                        let given = body.string(value)?;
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

    /// The sets of synonyms it takes to answer: those the index searches
    /// with, or for filters the request puts together the newest ones.
    async fn synonyms(
        &self,
        node: &Node,
        index: Option<&IndexConfig>,
    ) -> Result<BTreeMap<String, SynonymVersion>> {
        if self.filters.is_empty() {
            return Ok(index.map(|index| index.synonym_sets.clone()).unwrap_or_default());
        }
        let none = AnalysisConfig::default();
        let named = sets_of_filters(index.map_or(&none, |index| &index.analysis), &self.filters);
        node.newest_synonyms(named).await
    }

    fn answer(&self, index: Option<&IndexConfig>, sets: SynonymSets) -> Result<String> {
        let registry = match index {
            Some(index) => Registry::for_requests(&index.analysis, settings::gram_limits(index), sets),
            None => Registry::global(sets),
        };
        let limits = index.map(settings::analyze_limits).unwrap_or_default();
        let (name, analyzer) = self.choose(index, &registry)?;
        let part = self.part_asked(index);
        let answer = if !self.explain {
            let tokens = analyzer.analyze_for(part, &self.texts, &limits)?.tokens;
            serde_json::to_string(&Answer { tokens: tokens.iter().map(Brief).collect() })
        } else {
            let show = |stage| StageShown { stage, attributes: &self.attributes };
            if analyzer.is_custom() && part.is_none() {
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
                let stage = Stage { name, ..analyzer.analyze_for(part, &self.texts, &limits)? };
                serde_json::to_string(&Explained {
                    detail: Detail::Named { custom_analyzer: false, analyzer: show(&stage) },
                })
            }
        };
        answer.map_err(Error::internal)
    }

    /// Which sub-field the request is about that only finds the words of its
    /// field.
    fn part_asked(&self, index: Option<&IndexConfig>) -> Option<Part> {
        let field = self.field.as_ref().filter(|_| self.normalizer.is_none() && self.analyzer.is_none())?;
        whole_field(index?, field).1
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
            let Some(mapping) = index.mapping.get(&whole_field(index, field).0) else {
                return analyzer("default");
            };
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
        about_filters(&self.filters);
        let custom = Custom {
            tokenizer: self.tokenizer.as_ref(),
            char_filters: &self.char_filters,
            filters: &self.filters,
        };
        Ok((String::new(), registry.custom(&custom)?))
    }
}

/// The own name of a field, or that of the one it is a part of and what it
/// finds of the words of that.
fn whole_field(index: &IndexConfig, name: &str) -> (String, Option<Part>) {
    let own = index.mapping.other_names().remove(name).unwrap_or_else(|| name.to_string());
    let part = own.rsplit_once('.').and_then(|(whole, last)| {
        let (_, part) = index.mapping.get(whole)?.parts().find(|(part, _)| part == last)?;
        Some((whole.to_string(), Some(part)))
    });
    part.unwrap_or((own, None))
}

/// A string or a list of them.
fn strings<'a>(body: &Body<'a>, name: &str, value: &'a RawValue) -> Result<Vec<String>> {
    let sort = sort_of(value);
    if !matches!(sort, "VALUE_STRING" | "START_ARRAY") {
        return Err(body.mistake(value, format!("{name} doesn't support values of type: {sort}")));
    }
    let one = |item: &RawValue| match sort_of(item) {
        sort @ ("START_ARRAY" | "START_OBJECT" | "VALUE_NULL") => {
            let reason = format!("Expected text at {} but found {sort}", body.place(item));
            Err(body.mistake_in(item, name, "illegal_argument_exception", reason))
        }
        _ => body.string(item),
    };
    let mut out = Vec::new();
    body.entries(value, |item| {
        out.push(one(item)?);
        Ok(())
    })?;
    Ok(out)
}

/// Filters: names and definitions.
fn components<'a>(body: &Body<'a>, name: &str, value: &'a RawValue) -> Result<Vec<Value>> {
    let sort = sort_of(value);
    if !matches!(sort, "START_OBJECT" | "START_ARRAY") {
        return Err(body.mistake(value, format!("{name} doesn't support values of type: {sort}")));
    }
    let one = |item: &RawValue| match sort_of(item) {
        "VALUE_STRING" | "START_OBJECT" => body.parsed(item),
        sort => {
            let reason =
                format!("[{}] Expected [VALUE_STRING] or [START_OBJECT], got {sort}", body.place(item));
            Err(body.mistake_in(item, name, PARSE_EXCEPTION, reason))
        }
    };
    let mut out = Vec::new();
    body.entries(value, |item| {
        out.push(one(item)?);
        Ok(())
    })?;
    Ok(out)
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
