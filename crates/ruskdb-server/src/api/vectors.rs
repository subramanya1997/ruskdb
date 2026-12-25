//! `_termvectors` and `_mtermvectors`: the words of single documents.

use std::collections::HashMap;
use std::time::Instant;

use axum::Json;
use axum::extract::{Path, State};
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_search::request::failed;
use ruskdb_search::{VectorsAsked, WordFilter};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::asked::Asked;
use super::conditions::Versioning;
use super::documents::look_up;
use super::error::error_body;
use crate::Node;

/// Documents one request may be about.
const MAX_DOCUMENTS: usize = 1_000;
/// Words of all of them together.
const MAX_WORDS: usize = 1_000_000;

const OPTIONS: &[&str] = &[
    "field_statistics",
    "fields",
    "offsets",
    "payloads",
    "positions",
    "preference",
    "realtime",
    "routing",
    "source",
    "source_content_type",
    "term_statistics",
    "version",
    "version_type",
];

/// A document, and what is wanted of it.
#[derive(Debug, Clone, Default)]
struct Wanted {
    index: Option<String>,
    id: Option<String>,
    /// One that is not in the index.
    document: Option<Value>,
    routing: Option<String>,
    version: Option<i64>,
    asked: VectorsAsked,
}

fn malformed(what: &str) -> Error {
    let reason = format!("failed to parse term vectors request. {what}");
    Problem::bad("parse_exception", reason).into()
}

fn flag(value: &Value) -> Result<bool> {
    match java_text(value).as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

fn filter(value: &Value) -> Result<WordFilter> {
    let options = value.as_object().ok_or_else(|| malformed("field [filter] must be an object"))?;
    let mut filter = WordFilter::default();
    for (name, value) in options {
        let bound = || {
            let number = java_text(value).parse::<u64>();
            number.map_err(|_| malformed(&format!("[{name}] has to be a whole number that is not negative")))
        };
        match name.as_str() {
            "max_num_terms" => filter.most = usize::try_from(bound()?).unwrap_or(usize::MAX),
            "min_term_freq" => filter.term_freq.0 = bound()?,
            "max_term_freq" => filter.term_freq.1 = bound()?,
            "min_doc_freq" => filter.doc_freq.0 = bound()?,
            "max_doc_freq" => filter.doc_freq.1 = bound()?,
            "min_word_length" => filter.length.0 = bound()?,
            "max_word_length" => filter.length.1 = bound()?,
            other => {
                return Err(malformed(&format!(
                    "the field [{other}] is not valid for filter parameter for term vector request"
                )));
            }
        }
    }
    Ok(filter)
}

impl Wanted {
    fn from_url(asked: &Asked) -> Result<Self> {
        let params = &asked.params;
        let mut wanted = Self {
            routing: params.get("routing").filter(|routing| !routing.is_empty()).map(str::to_owned),
            version: Versioning::read(|name| params.get(name).map(str::to_owned))?.wanted(),
            ..Self::default()
        };
        wanted.asked.fields = params.list("fields");
        wanted.flags_from_url(asked)?;
        Ok(wanted)
    }

    fn flags_from_url(&mut self, asked: &Asked) -> Result<()> {
        let VectorsAsked { offsets, positions, field_statistics, term_statistics, .. } = &mut self.asked;
        for (name, option) in [
            ("offsets", offsets),
            ("positions", positions),
            ("field_statistics", field_statistics),
            ("term_statistics", term_statistics),
            // The index has none.
            ("payloads", &mut false),
        ] {
            *option = asked.params.flag(name)?.unwrap_or(*option);
        }
        Ok(())
    }

    /// Takes over what a body says.
    fn read(&mut self, body: &Map<String, Value>) -> Result<()> {
        let version = |name: &str| body.get(name).filter(|value| !value.is_null()).map(java_text);
        if ["version", "version_type"].iter().any(|name| body.contains_key(*name)) {
            self.version = Versioning::read(version)?.wanted();
        }
        for (name, value) in body {
            match name.as_str() {
                "fields" => {
                    let names =
                        value.as_array().ok_or_else(|| malformed("field [fields] must be an array"))?;
                    if names.iter().any(|name| name.is_null() || name.is_array() || name.is_object()) {
                        return Err(malformed("[fields] must hold names"));
                    }
                    let names: Vec<String> = names.iter().map(java_text).collect();
                    self.asked.fields = Some(names).filter(|names| !names.is_empty());
                }
                "offsets" => self.asked.offsets = flag(value)?,
                "positions" => self.asked.positions = flag(value)?,
                "payloads" => _ = flag(value)?,
                "field_statistics" => self.asked.field_statistics = flag(value)?,
                "term_statistics" => self.asked.term_statistics = flag(value)?,
                "dfs" => {
                    let reason = "distributed frequencies is not supported anymore for term vectors";
                    return Err(Problem::bad("illegal_argument_exception", reason).into());
                }
                "per_field_analyzer" => {
                    let names = value
                        .as_object()
                        .ok_or_else(|| malformed("field [per_field_analyzer] must be an object"))?;
                    let names = names.iter().map(|(field, analyzer)| (field.clone(), java_text(analyzer)));
                    self.asked.analyzers = names.collect::<HashMap<_, _>>();
                }
                "filter" => self.asked.filter = Some(filter(value)?),
                "_index" => self.index = Some(java_text(value)),
                "_id" => self.id = Some(java_text(value)),
                "doc" if value.is_object() => self.document = Some(value.clone()),
                "doc" => return Err(malformed("field [doc] must be an object")),
                "routing" => self.routing = Some(value).filter(|value| !value.is_null()).map(java_text),
                "version" | "version_type" => {}
                other => return Err(malformed(&format!("unknown field [{other}]"))),
            }
        }
        if self.id.is_some() && self.document.is_some() {
            return Err(malformed("either [id] or [doc] can be specified, but not both!"));
        }
        Ok(())
    }

    /// What is missing, for a list of such.
    fn missing(&self) -> Option<&'static str> {
        match self {
            Self { index: None, .. } => Some("index is missing"),
            Self { id: None, document: None, .. } => Some("id or doc is missing"),
            _ => None,
        }
    }

    /// `left` is how many words the answer may still have.
    async fn answer(&self, node: &Node, asked: &Asked, left: &mut usize) -> Result<Value> {
        let started = Instant::now();
        let name = self.index.as_deref().unwrap_or_default();
        let (index, held) = match (&self.id, &self.document) {
            (Some(id), _) => {
                let realtime = asked.params.get("realtime");
                look_up(node, name, id, realtime, self.routing.clone(), self.version).await?
            }
            (None, document) => {
                let staleness = node.config.search.manifest_staleness;
                let index = node.metastore.index_to_read(name, staleness).await?.into_owned();
                (index, document.as_ref().map(|document| (0, Some(document.to_string()))))
            }
        };
        let mut out = json!({ "_index": index });
        if let Some(id) = &self.id {
            out["_id"] = json!(id);
        }
        out["_version"] = json!(held.as_ref().map_or(0, |(version, _)| *version));
        out["found"] = json!(held.is_some());
        let vectors = match &held {
            Some((_, source)) => {
                let source = source.as_deref().ok_or_else(|| {
                    Error::invalid(format!(
                        "term vectors are not supported yet for [{index}], which does not keep the [_source]"
                    ))
                })?;
                let is_held = self.id.is_some();
                let (vectors, words) =
                    node.search.vectors(&index, source, is_held, &self.asked, *left).await?;
                *left -= words;
                Some(vectors)
            }
            None => None,
        };
        out["took"] = json!(started.elapsed().as_millis() as u64);
        if let Some(vectors) = vectors {
            out["term_vectors"] = vectors;
        }
        Ok(out)
    }
}

/// `GET /{index}/_termvectors/{id}`.
pub(super) async fn of(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    asked: Asked,
) -> ApiResult {
    one(&node, index, Some(id), &asked).await
}

/// `GET /{index}/_termvectors`, with the document in the body.
pub(super) async fn of_given(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    one(&node, index, None, &asked).await
}

async fn one(node: &Node, index: String, id: Option<String>, asked: &Asked) -> ApiResult {
    asked.allow(&[OPTIONS])?;
    let mut wanted = Wanted::from_url(asked)?;
    let named = wanted.asked.fields.take();
    (wanted.index, wanted.id) = (Some(index), id);
    match asked.json()? {
        Value::Null => {}
        Value::Object(body) => wanted.read(&body)?,
        _ => return Err(malformed("the body has to be an object").into()),
    }
    // What the URL says is said last. Fields it names are looked at too.
    wanted.flags_from_url(asked)?;
    if let Some(named) = named {
        wanted.asked.fields.get_or_insert_default().extend(named);
    }
    if let Some(missing) = wanted.missing() {
        return Err(failed(&[missing]).into());
    }
    Ok(Json(wanted.answer(node, asked, &mut { MAX_WORDS }).await?))
}

/// `POST /_mtermvectors`: several at once.
pub(super) async fn of_several(state: State<Node>, asked: Asked) -> ApiResult {
    several(&state, None, &asked).await
}

/// `POST /{index}/_mtermvectors`.
pub(super) async fn of_several_in(state: State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    several(&state, Some(index), &asked).await
}

async fn several(node: &Node, index: Option<String>, asked: &Asked) -> ApiResult {
    asked.allow(&[OPTIONS, &["ids"]])?;
    let mut usual = Wanted { index, ..Wanted::from_url(asked)? };
    let body = match asked.json()? {
        Value::Null => Map::new(),
        Value::Object(body) => body,
        _ => return Err(malformed("the body has to be an object").into()),
    };
    let mut ids: Vec<String> = asked.params.list("ids").unwrap_or_default();
    let mut documents: &[Value] = &[];
    for (name, value) in &body {
        match (name.as_str(), value) {
            ("docs", Value::Array(list)) => documents = list,
            ("ids", Value::Array(list)) => ids.extend(list.iter().map(java_text)),
            ("parameters", Value::Object(options)) => usual.read(options)?,
            (name, value) => {
                let kind = match value {
                    Value::Array(_) => "ARRAY",
                    Value::Object(_) => "OBJECT",
                    _ => "VALUE",
                };
                let reason = format!("no parameter named [{name}] and type {kind}");
                return Err(Error::from(Problem::bad("parse_exception", reason)).into());
            }
        }
    }
    let count = ids.len() + documents.len();
    if count > MAX_DOCUMENTS {
        let reason = format!("[_mtermvectors] takes at most {MAX_DOCUMENTS} documents, not {count}");
        return Err(Error::invalid(reason).into());
    }
    let mut all = Vec::with_capacity(count);
    for document in documents {
        let document = document.as_object();
        let document = document.ok_or_else(|| malformed("docs array element should include an object"))?;
        let mut wanted = usual.clone();
        wanted.read(document)?;
        all.push(wanted);
    }
    all.extend(ids.into_iter().map(|id| Wanted { id: Some(id), ..usual.clone() }));
    if all.is_empty() {
        return Err(failed(&["multi term vectors: no documents requested"]).into());
    }
    let mut wrong: Vec<String> = Vec::new();
    for (at, wanted) in all.iter().enumerate() {
        if let Some(missing) = wanted.missing() {
            wrong.extend([missing.to_string(), format!("at multi term vectors for doc {at}")]);
        }
    }
    if !wrong.is_empty() {
        return Err(failed(&wrong.iter().map(String::as_str).collect::<Vec<_>>()).into());
    }
    let mut left = MAX_WORDS;
    let mut answers = Vec::with_capacity(count);
    for wanted in &all {
        answers.push(match wanted.answer(node, asked, &mut left).await {
            Ok(answer) => answer,
            Err(error) => {
                let name = wanted.index.as_deref().unwrap_or_default();
                let staleness = node.config.search.manifest_staleness;
                let index = node.metastore.index_to_read(name, staleness).await;
                let index = index.map_or_else(|_| name.to_string(), |index| index.into_owned());
                json!({ "_index": index, "_id": wanted.id, "error": error_body(&error) })
            }
        });
    }
    Ok(Json(json!({ "docs": answers })))
}
