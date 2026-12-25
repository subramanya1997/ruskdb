//! Data stream endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem, Result, TIMESTAMP};
use ruskdb_metastore::streams::no_such_stream;
use ruskdb_metastore::{Backing, Expand, Stream};
use ruskdb_search::{Scope, SearchRequest};
use serde_json::{Value, json};

use super::options::{Params, expand, flag};
use super::{ApiResult, json_body};
use crate::Node;
use crate::streams::StreamAction;
use crate::templates::problem;
use crate::units::size_text;

fn done() -> ApiResult {
    Ok(Json(json!({ "acknowledged": true })))
}

/// `PUT /_data_stream/{name}`.
pub(super) async fn create(State(node): State<Node>, Path(name): Path<String>, body: Bytes) -> ApiResult {
    if !body.is_empty() {
        let reason = format!("request [PUT /_data_stream/{name}] does not support having a body");
        return Err(Error::invalid(reason).into());
    }
    node.create_stream(&name).await?;
    done()
}

fn sees_hidden(params: &Params) -> Result<bool> {
    Ok(expand(params, Expand::INDEXES)?.hidden)
}

/// `DELETE /_data_stream/{names}`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    node.delete_streams(&names, sees_hidden(&params)?).await?;
    done()
}

/// `GET /_data_stream`.
pub(super) async fn get_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get(state, Path("*".into()), params).await
}

/// The streams that `names` means, as they were a moment ago.
async fn chosen(node: &Node, names: &str, params: &Params) -> Result<Vec<(String, Stream)>> {
    let hidden = sees_hidden(params)?;
    let streams = node.metastore.streams(node.config.search.manifest_staleness).await?;
    let (chosen, missing) = streams.select(names, hidden);
    match missing.first() {
        Some(missing) => Err(no_such_stream(missing)),
        None => Ok(chosen.into_iter().map(|(name, stream)| (name.to_string(), stream.clone())).collect()),
    }
}

/// `GET /_data_stream/{names}`. Nothing manages the age of indexes here, so
/// none of them is managed.
pub(super) async fn get(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let templates = node.templates().await?;
    let staleness = node.config.search.manifest_staleness;
    let mut out = Vec::new();
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut status = "GREEN";
        for Backing { index, .. } in &stream.indexes {
            if matches!(node.metastore.manifest(index, staleness).await, Err(Error::Internal(_))) {
                status = "RED";
            }
        }
        let indexes = stream.indexes.iter().map(|Backing { index, uuid }| {
            json!({
                "index_name": index,
                "index_uuid": uuid,
                "prefer_ilm": true,
                "managed_by": "Unmanaged",
                "index_mode": "standard",
            })
        });
        let mut described = json!({
            "name": name,
            "timestamp_field": { "name": TIMESTAMP },
            "indices": indexes.collect::<Vec<_>>(),
            "generation": stream.generation,
            "status": status,
            "next_generation_managed_by": "Unmanaged",
            "prefer_ilm": true,
            "hidden": stream.hidden,
            "system": false,
            "allow_custom_routing": stream.allow_custom_routing,
            "replicated": false,
            "rollover_on_write": stream.rollover_on_write,
            "index_mode": "standard",
            "settings": {},
            "mappings": {},
            "failure_store": { "enabled": false, "rollover_on_write": false, "indices": [] },
        });
        if let Some((template, about)) = templates.matching(&name, false) {
            described["template"] = template.as_str().into();
            if let Some(meta) = &about.meta {
                described["_meta"] = meta.clone();
            }
        }
        if flag(&params, "verbose") {
            described["maximum_timestamp"] = last_time(&node, &name).await?.into();
        }
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

/// The latest time of all documents in a stream, zero if there is none.
async fn last_time(node: &Node, stream: &str) -> Result<i64> {
    let body = json!({
        "size": 1,
        "sort": [{ TIMESTAMP: "desc" }],
        "_source": false,
        "docvalue_fields": [{ "field": TIMESTAMP, "format": "epoch_millis" }],
    });
    let scope =
        Scope { expression: stream, expand: Expand { ignore_unavailable: true, ..Expand::DOCUMENTS } };
    let found = node.search.search(scope, &SearchRequest::from_json(&body)?).await?;
    let last = found.hits.first().and_then(|hit| hit.fields.get(TIMESTAMP)?.get(0)?.as_str());
    Ok(last.and_then(|last| last.parse().ok()).unwrap_or(0))
}

/// `GET /_data_stream/_stats`.
pub(super) async fn stats_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    stats(state, Path("*".into()), params).await
}

/// `GET /_data_stream/{names}/_stats`.
pub(super) async fn stats(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let human = flag(&params, "human");
    let sized = |mut out: Value, prefix: &str, bytes: u64| {
        out[format!("{prefix}_bytes")] = bytes.into();
        if human {
            out[prefix] = size_text(bytes).into();
        }
        out
    };
    let (mut out, mut total, mut shards) = (Vec::new(), 0, 0);
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut bytes = 0;
        for backing in &stream.indexes {
            let manifest =
                node.metastore.manifest(&backing.index, node.config.search.manifest_staleness).await;
            bytes += manifest.map_or(0, |manifest| manifest.size_bytes());
        }
        let described = json!({
            "data_stream": name,
            "backing_indices": stream.indexes.len(),
            "maximum_timestamp": last_time(&node, &name).await?,
        });
        out.push(sized(described, "store_size", bytes));
        total += bytes;
        shards += stream.indexes.len();
    }
    let all = json!({
        "_shards": { "total": shards, "successful": shards, "failed": 0 },
        "data_stream_count": out.len(),
        "backing_indices": shards,
        "data_streams": out,
    });
    Ok(Json(sized(all, "total_store_size", total)))
}

/// `POST /_data_stream/_migrate/{alias}`.
pub(super) async fn migrate(State(node): State<Node>, Path(alias): Path<String>) -> ApiResult {
    node.migrate_to_stream(&alias).await?;
    done()
}

/// `POST /_data_stream/_modify`.
pub(super) async fn modify(State(node): State<Node>, body: Bytes) -> ApiResult {
    node.modify_streams(&read_actions(&json_body(&body)?)?).await?;
    done()
}

fn read_actions(body: &Value) -> Result<Vec<StreamAction>> {
    let unknown = |place: &str, name: &str| -> Error {
        Problem::bad("x_content_parse_exception", format!("[{place}] unknown field [{name}]")).into()
    };
    if let Some(other) =
        body.as_object().into_iter().flatten().map(|(key, _)| key).find(|key| *key != "actions")
    {
        return Err(unknown("data_stream_actions", other));
    }
    let Some(actions) = body.get("actions").and_then(Value::as_array) else {
        return Err(Error::invalid("Required [actions]"));
    };
    if actions.is_empty() {
        return Err(Error::invalid("no data stream actions specified, at least one must be specified"));
    }
    let read = |action: &Value| {
        let mut entries = action.as_object().into_iter().flatten();
        let (Some((kind, about)), None) = (entries.next(), entries.next()) else {
            return Err(Error::invalid("an action has to be an object with one entry"));
        };
        let about_all = about.as_object().into_iter().flatten().map(|(key, _)| key);
        if let Some(other) =
            about_all.into_iter().find(|key| !matches!(key.as_str(), "data_stream" | "index"))
        {
            return Err(unknown("data_stream_action", other));
        }
        let name = |key: &str| {
            let name = about.get(key).and_then(Value::as_str).map(str::to_string);
            name.ok_or_else(|| Error::invalid(format!("[{key}] of [{kind}] must be a name")))
        };
        let make: fn(String, String) -> StreamAction = match kind.as_str() {
            "add_backing_index" => |stream, index| StreamAction::Add { stream, index },
            "remove_backing_index" => |stream, index| StreamAction::Remove { stream, index },
            "delete_backing_index" => |stream, index| StreamAction::Delete { stream, index },
            other => return Err(unknown("data_stream_action", other)),
        };
        Ok(make(name("data_stream")?, name("index")?))
    };
    actions.iter().map(read).collect::<Result<_>>().map_err(|cause| {
        let reason = "[data_stream_actions] failed to parse field [actions]";
        Problem::bad("x_content_parse_exception", reason).because(problem(cause)).into()
    })
}
