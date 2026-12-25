//! Document ingest: `_bulk` and single-document indexing.

use std::collections::HashMap;
use std::time::Instant;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ruskdb_common::Error;
use ruskdb_ingest::{DocInput, ItemResult, Outcome};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::error::classify;
use super::{ApiError, ApiResult};
use crate::Node;

/// What became of one document: its id, the HTTP status, and either the
/// `result` or the error to report.
struct Item {
    id: String,
    status: u16,
    outcome: Result<&'static str, Value>,
}

impl Item {
    fn new(result: ItemResult) -> Self {
        let error = |kind: &str| Err(json!({ "type": kind, "reason": result.error }));
        let (status, outcome) = match result.outcome {
            Outcome::Created => (201, Ok("created")),
            Outcome::Updated => (200, Ok("updated")),
            Outcome::Exists => (409, error("version_conflict_engine_exception")),
            Outcome::Invalid => (400, error("mapper_parsing_exception")),
        };
        Self { id: result.id, status, outcome }
    }

    fn failed(id: Option<String>, error: &Error) -> Self {
        let (status, kind) = classify(error);
        let error = json!({ "type": kind, "reason": error.to_string() });
        Self { id: id.unwrap_or_default(), status: status.as_u16(), outcome: Err(error) }
    }
}

/// One parsed bulk action, or why it could not be accepted.
struct Action {
    op: &'static str,
    index: String,
    /// Taken when the document is handed to its index.
    doc: Option<Result<DocInput, Item>>,
}

/// What the actions of a bulk request may say about a document. Most of it
/// means nothing here, and `wants_create` refuses what cannot be honoured.
const BULK_OPTIONS: &[&str] = &[
    "_id",
    "_if_primary_term",
    "_if_seq_no",
    "_index",
    "_routing",
    "_source",
    "_type",
    "_version",
    "_version_type",
    "dynamic_templates",
    "if_primary_term",
    "if_seq_no",
    "list_executed_pipelines",
    "op_type",
    "pipeline",
    "require_alias",
    "require_data_stream",
    "retry_on_conflict",
    "routing",
    "version",
    "version_type",
];

/// Longest `_id` in bytes, as in Elasticsearch.
const MAX_ID_BYTES: usize = 512;

/// Whether the options of a write (parameters of the URL, or of a bulk
/// action) ask for the document to be created only. Options that make a
/// write depend on the version of the document are refused: ignoring them
/// would overwrite what the caller meant to protect.
fn wants_create(option: impl Fn(&str) -> Option<String>) -> Result<bool, Error> {
    for name in ["if_seq_no", "if_primary_term", "version", "version_type"] {
        if option(name).is_some() || option(&format!("_{name}")).is_some() {
            return Err(Error::invalid(format!("[{name}] is not supported: documents have no versions")));
        }
    }
    match option("op_type").as_deref() {
        None | Some("index") => Ok(false),
        Some("create") => Ok(true),
        Some(other) => Err(Error::invalid(format!("[op_type] must be [index] or [create], not [{other}]"))),
    }
}

fn check_id(id: &str) -> Result<(), Error> {
    if id.is_empty() {
        return Err(Error::invalid("[_id] must not be empty"));
    }
    if id.len() > MAX_ID_BYTES {
        return Err(Error::invalid(format!(
            "[_id] is too long: {} bytes, and at most {MAX_ID_BYTES} are allowed",
            id.len()
        )));
    }
    Ok(())
}

/// The `_id` of an action line as it was written. Numbers are taken digit by
/// digit: two that differ must not become the same id by being rounded.
fn id_as_written(line: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Meta<'a> {
        #[serde(borrow, rename = "_id")]
        id: Option<&'a RawValue>,
    }
    let action: HashMap<std::borrow::Cow<'_, str>, Meta<'_>> = serde_json::from_str(line).ok()?;
    action.into_values().next()?.id.map(|id| id.get().to_string())
}

/// Parses an NDJSON bulk body into actions, in order.
fn parse_bulk(body: &str, default_index: Option<&str>) -> Result<Vec<Action>, Error> {
    let mut actions = Vec::new();
    let mut lines = body.lines().enumerate();
    while let Some((number, line)) = lines.next() {
        // Between documents, not in place of one: that would store the next
        // action as the document of this one.
        if line.trim().is_empty() {
            continue;
        }
        let header: Value = serde_json::from_str(line)
            .map_err(|e| Error::invalid(format!("malformed action on line {}: {e}", number + 1)))?;
        let mut fields = header.as_object().into_iter().flatten();
        let (Some((op, meta)), None) = (fields.next(), fields.next()) else {
            return Err(Error::invalid(format!(
                "malformed action on line {}: expected one action",
                number + 1
            )));
        };
        let Some(meta) = meta.as_object() else {
            return Err(Error::invalid(format!(
                "malformed action on line {}: expected an object",
                number + 1
            )));
        };
        // A misspelt [_index] or [_id] would write something else, or
        // elsewhere, than was meant.
        if let Some(other) = meta.keys().find(|key| !BULK_OPTIONS.contains(&key.as_str())) {
            let reason = format!("action on line {} contains an unknown parameter [{other}]", number + 1);
            return Err(Error::invalid(reason));
        }
        let op = match op.as_str() {
            "index" => "index",
            "create" => "create",
            other => {
                return Err(Error::invalid(format!(
                    "bulk action [{other}] on line {} is not supported; only index and create are",
                    number + 1
                )));
            }
        };
        let index = match meta.get("_index") {
            None | Some(Value::Null) => default_index,
            Some(Value::String(name)) => Some(name.as_str()),
            Some(other) => {
                return Err(Error::invalid(format!("invalid _index {other} on line {}", number + 1)));
            }
        };
        let index = index
            .ok_or_else(|| Error::invalid(format!("action on line {} has no _index", number + 1)))?
            .to_string();
        let id = match meta.get("_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(Value::Number(id)) => Some(id_as_written(line).unwrap_or_else(|| id.to_string())),
            Some(other) => return Err(Error::invalid(format!("invalid _id {other}"))),
        };
        let Some((_, source)) = lines.next() else {
            return Err(Error::invalid(format!("action on line {} has no document", number + 1)));
        };
        // What is wrong with one document does not concern the others.
        let option = |name: &str| match meta.get(name) {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value.clone()),
            Some(value) => Some(value.to_string()),
        };
        let create = wants_create(option).and_then(|create| {
            id.as_deref().map_or(Ok(()), check_id)?;
            Ok(create || op == "create")
        });
        let doc = match create {
            Ok(create) => Ok(DocInput { id, raw: source.to_string(), create }),
            Err(error) => Err(Item::failed(id, &error)),
        };
        actions.push(Action { op, index, doc: Some(doc) });
    }
    Ok(actions)
}

async fn run_bulk(node: &Node, body: Bytes, default_index: Option<&str>) -> ApiResult {
    let started = Instant::now();
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("bulk body is not UTF-8"))?;
    let mut actions = parse_bulk(body, default_index)?;

    // Group documents by index, remembering where each came from.
    let mut outcomes: Vec<Option<Item>> = (0..actions.len()).map(|_| None).collect();
    let mut by_index: HashMap<String, Vec<(usize, DocInput)>> = HashMap::new();
    for (position, action) in actions.iter_mut().enumerate() {
        match action.doc.take() {
            Some(Ok(doc)) => by_index.entry(action.index.clone()).or_default().push((position, doc)),
            Some(Err(item)) => outcomes[position] = Some(item),
            None => {}
        }
    }

    let tasks = by_index.into_iter().map(|(index, docs)| async move {
        let (positions, inputs): (Vec<usize>, Vec<DocInput>) = docs.into_iter().unzip();
        let ids: Vec<Option<String>> = inputs.iter().map(|doc| doc.id.clone()).collect();
        (positions, ids, node.ingest.write(&index, inputs).await)
    });
    for (positions, ids, result) in futures::future::join_all(tasks).await {
        match result {
            Ok(items) => {
                for (position, item) in positions.into_iter().zip(items) {
                    outcomes[position] = Some(Item::new(item));
                }
            }
            Err(error) => {
                for (position, id) in positions.into_iter().zip(ids) {
                    outcomes[position] = Some(Item::failed(id, &error));
                }
            }
        }
    }

    let mut errors = false;
    let items: Vec<Value> = actions
        .iter()
        .zip(outcomes)
        .map(|(action, outcome)| {
            // Every document was accounted for above.
            let Item { id, status, outcome } =
                outcome.unwrap_or_else(|| Item::failed(None, &Error::internal("ingest returned no result")));
            let body = match outcome {
                Ok(result) => {
                    json!({ "_index": action.index, "_id": id, "result": result, "status": status })
                }
                Err(error) => {
                    errors = true;
                    json!({ "_index": action.index, "_id": id, "status": status, "error": error })
                }
            };
            json!({ action.op: body })
        })
        .collect();
    Ok(Json(json!({
        "took": started.elapsed().as_millis() as u64,
        "errors": errors,
        "items": items,
    })))
}

pub(super) async fn bulk(State(node): State<Node>, body: Bytes) -> ApiResult {
    run_bulk(&node, body, None).await
}

pub(super) async fn bulk_into(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
    run_bulk(&node, body, Some(&index)).await
}

async fn index_one(
    node: &Node,
    index: String,
    id: Option<String>,
    create: bool,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if let Some(id) = &id {
        check_id(id)?;
    }
    let raw = String::from_utf8(body.to_vec()).map_err(|_| Error::invalid("document is not UTF-8"))?;
    let item = node
        .ingest
        .write(&index, vec![DocInput { id, raw, create }])
        .await?
        .pop()
        .ok_or_else(|| Error::internal("ingest returned no result"))?;
    let (status, result) = match (item.outcome, item.error) {
        (Outcome::Created, _) => (StatusCode::CREATED, "created"),
        (Outcome::Updated, _) => (StatusCode::OK, "updated"),
        (Outcome::Exists, reason) => return Err(ApiError(Error::Conflict(reason.unwrap_or_default()))),
        (Outcome::Invalid, reason) => return Err(ApiError(Error::invalid(reason.unwrap_or_default()))),
    };
    Ok((status, Json(json!({ "_index": index, "_id": item.id, "result": result }))))
}

type Params = Query<HashMap<String, String>>;

pub(super) async fn index_doc(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Params,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    // Without an id every document is new, so creating is all it can do.
    let create = wants_create(|name| params.get(name).cloned())?;
    index_one(&node, index, None, create, body).await
}

pub(super) async fn index_doc_with_id(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Params,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let create = wants_create(|name| params.get(name).cloned())?;
    index_one(&node, index, Some(id), create, body).await
}

/// `PUT /{index}/_create/{id}`: only if there is no document with this id.
pub(super) async fn create_doc(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Params,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    wants_create(|name| params.get(name).cloned())?;
    index_one(&node, index, Some(id), true, body).await
}
