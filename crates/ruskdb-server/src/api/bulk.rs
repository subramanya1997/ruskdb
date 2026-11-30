//! Document ingest: `_bulk` and single-document indexing.

use std::collections::HashMap;
use std::time::Instant;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ruskdb_common::Error;
use ruskdb_ingest::{DocInput, PreparedBatch};
use serde_json::{Value, json};

use super::error::classify;
use super::{ApiError, ApiResult};
use crate::Node;

/// The document id and, if it failed, the HTTP status and error body.
type ItemOutcome = (String, Option<(u16, Value)>);

/// One parsed bulk action, or why it could not be accepted.
struct Action {
    op: &'static str,
    index: String,
    doc: Result<DocInput, Error>,
}

/// Parses an NDJSON bulk body into actions, in order.
fn parse_bulk(body: &str, default_index: Option<&str>) -> Result<Vec<Action>, Error> {
    let mut actions = Vec::new();
    let mut lines = body.lines().filter(|line| !line.trim().is_empty()).enumerate();
    while let Some((number, line)) = lines.next() {
        let header: Value = serde_json::from_str(line)
            .map_err(|e| Error::invalid(format!("malformed action on line {}: {e}", number + 1)))?;
        let Some((op, meta)) = header.as_object().and_then(|o| o.iter().next()) else {
            return Err(Error::invalid(format!("malformed action on line {}", number + 1)));
        };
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
        let index = meta
            .get("_index")
            .and_then(Value::as_str)
            .or(default_index)
            .ok_or_else(|| Error::invalid(format!("action on line {} has no _index", number + 1)))?
            .to_string();
        let id = match meta.get("_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(Value::Number(id)) => Some(id.to_string()),
            Some(other) => return Err(Error::invalid(format!("invalid _id {other}"))),
        };
        let Some((_, source)) = lines.next() else {
            return Err(Error::invalid(format!("action on line {} has no document", number + 1)));
        };
        actions.push(Action { op, index, doc: Ok(DocInput { id, raw: source.to_string() }) });
    }
    Ok(actions)
}

fn item_error(error: &Error) -> (u16, Value) {
    let (status, kind) = classify(error);
    (status.as_u16(), json!({ "type": kind, "reason": error.to_string() }))
}

async fn run_bulk(node: &Node, body: Bytes, default_index: Option<&str>) -> ApiResult {
    let started = Instant::now();
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("bulk body is not UTF-8"))?;
    let mut actions = parse_bulk(body, default_index)?;

    // Group documents by index, remembering where each came from.
    let mut by_index: HashMap<String, Vec<(usize, DocInput)>> = HashMap::new();
    for (position, action) in actions.iter_mut().enumerate() {
        let doc = std::mem::replace(&mut action.doc, Err(Error::internal("taken")));
        if let Ok(doc) = doc {
            by_index.entry(action.index.clone()).or_default().push((position, doc));
        }
    }

    // Each slot ends as the document id plus an error, if any.
    let mut outcomes: Vec<Option<ItemOutcome>> = (0..actions.len()).map(|_| None).collect();
    let tasks = by_index.into_iter().map(|(index, docs)| async move {
        let (positions, inputs): (Vec<usize>, Vec<DocInput>) = docs.into_iter().unzip();
        let result = async {
            let mapper = node.ingest.mapper(&index).await?;
            // Parsing and analysis are CPU-bound; keep them off the reactor.
            let batch = tokio::task::spawn_blocking(move || PreparedBatch::new(&mapper, inputs))
                .await
                .map_err(Error::internal)?;
            node.ingest.ingest(&index, batch).await
        }
        .await;
        (positions, result)
    });
    for (positions, result) in futures::future::join_all(tasks).await {
        match result {
            Ok(items) => {
                for (position, item) in positions.into_iter().zip(items) {
                    let error = item
                        .error
                        .map(|reason| (400, json!({ "type": "mapper_parsing_exception", "reason": reason })));
                    outcomes[position] = Some((item.id, error));
                }
            }
            Err(error) => {
                for position in positions {
                    outcomes[position] = Some((String::new(), Some(item_error(&error))));
                }
            }
        }
    }

    let mut errors = false;
    let items: Vec<Value> = actions
        .iter()
        .zip(outcomes)
        .map(|(action, outcome)| {
            let (id, error) = outcome.unwrap_or_default();
            let body = match error {
                None => json!({ "_index": action.index, "_id": id, "result": "created", "status": 201 }),
                Some((status, error)) => {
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
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let raw = String::from_utf8(body.to_vec()).map_err(|_| Error::invalid("document is not UTF-8"))?;
    let mapper = node.ingest.mapper(&index).await?;
    let batch = PreparedBatch::new(&mapper, vec![DocInput { id, raw }]);
    let item = node
        .ingest
        .ingest(&index, batch)
        .await?
        .pop()
        .ok_or_else(|| Error::internal("ingest returned no result"))?;
    if let Some(reason) = item.error {
        return Err(ApiError(Error::invalid(reason)));
    }
    Ok((StatusCode::CREATED, Json(json!({ "_index": index, "_id": item.id, "result": "created" }))))
}

pub(super) async fn index_doc(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    index_one(&node, index, None, body).await
}

pub(super) async fn index_doc_with_id(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    index_one(&node, index, Some(id), body).await
}
