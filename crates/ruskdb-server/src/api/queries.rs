//! What becomes of a query: whether it is sound, and how it scores a
//! document.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result, Routing};
use ruskdb_search::request::failed;
use ruskdb_search::{Params, SearchRequest, TrackTotal, Validation};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::asked::Asked;
use super::error::describe;
use super::search::only_query;
use crate::Node;
use crate::streams::routed;

/// An error and what caused it, in one line.
fn in_a_line(error: &Problem) -> String {
    let mut line = format!("{}: {}", error.kind, error.reason);
    let mut next = error.cause.as_deref();
    while let Some(cause) = next {
        line.push_str(&format!("; {}: {}", cause.kind, cause.reason));
        next = cause.cause.as_deref();
    }
    line
}

/// `GET /_validate/query`: against every index.
pub(super) async fn validate_all(state: State<Node>, asked: Asked) -> ApiResult {
    validate(state, Path("_all".to_string()), asked).await
}

/// `GET /{index}/_validate/query`. What is wrong with a query is an answer
/// here, not an error.
pub(super) async fn validate(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    const OPTIONS: &[&str] = &["all_shards", "explain", "rewrite", "source", "source_content_type"];
    asked.allow(&[Params::INDICES, asked.uri_query(), OPTIONS])?;
    let flag = |name: &str| Ok::<_, Error>(asked.params.flag(name)? == Some(true));
    let (by_shard, explain) = (flag("all_shards")?, flag("explain")?);
    let explain = explain || by_shard || flag("rewrite")?;
    let scope = asked.scope(&index)?;
    let query = match query_of(&asked) {
        Ok(Some(None)) => return Err(failed(&["query cannot be null"]).into()),
        Ok(query) => Ok(query.flatten()),
        Err(error) => Err(error),
    };
    let validated = match query {
        Ok(query) => node.search.validate(scope, query.as_ref()).await,
        Err(error) => Err(error),
    };
    let validated = match validated {
        Ok(Validation::By(validated)) => validated,
        // Said whether or not it was asked for.
        Ok(Validation::Missing(problem)) => {
            let explanations = json!([{ "valid": false, "error": problem.reason }]);
            let shards = json!({ "total": 0, "successful": 0, "failed": 0 });
            return Ok(Json(json!({ "_shards": shards, "valid": false, "explanations": explanations })));
        }
        Err(error @ (Error::InvalidRequest(_) | Error::Problem(_))) if describe(&error).status == 400 => {
            return Ok(Json(match explain {
                true => json!({ "valid": false, "error": in_a_line(&describe(&error)) }),
                false => json!({ "valid": false }),
            }));
        }
        Err(error) => return Err(error.into()),
    };
    let valid = validated.iter().all(|validated| validated.outcome.is_ok());
    let shards = json!({ "total": validated.len(), "successful": validated.len(), "failed": 0 });
    let mut out = json!({ "_shards": shards, "valid": valid });
    if explain && !validated.is_empty() {
        let explanations = validated.iter().map(|validated| {
            let mut line = json!({ "index": validated.index, "valid": validated.outcome.is_ok() });
            if by_shard {
                line["shard"] = json!(0);
            }
            match &validated.outcome {
                Ok(text) => line["explanation"] = json!(text),
                Err(problem) => {
                    let place = format!("[{}/{}]", validated.index, validated.uuid);
                    line["error"] = json!(format!("{place} {}", in_a_line(problem)));
                }
            }
            line
        });
        out["explanations"] = explanations.collect();
    }
    Ok(Json(out))
}

/// The query of a request: `None` if there is nothing at all, `Some(None)`
/// if there is a body without one. The URL counts only without a body.
fn query_of(asked: &Asked) -> Result<Option<Option<Value>>> {
    let body = asked.json()?;
    match body.is_null() || asked.body.is_empty() {
        true => Ok(asked.params.query()?.map(Some)),
        false => only_query(&body).map(Some),
    }
}

/// What went wrong in the only index there is.
fn of_one_index(error: Error) -> Error {
    match error {
        Error::Problem(problem) if problem.kind == "search_phase_execution_exception" => {
            Error::Problem(problem.cause.clone().unwrap_or(problem))
        }
        error => error,
    }
}

/// `GET /{index}/_explain/{id}`: whether a document matches a query, and
/// how it comes by its score.
pub(super) async fn explain(
    State(node): State<Node>,
    Path((name, id)): Path<(String, String)>,
    asked: Asked,
) -> ApiResult<Response> {
    const OPTIONS: &[&str] = &[
        "_source",
        "_source_exclude_vectors",
        "_source_excludes",
        "_source_includes",
        "preference",
        // Without a say if there is a body.
        "q",
        "routing",
        "source",
        "source_content_type",
        "stored_fields",
    ];
    asked.allow(&[asked.uri_query(), OPTIONS])?;
    let query = query_of(&asked)?.flatten().ok_or_else(|| failed(&["query is missing"]))?;
    let staleness = node.config.search.manifest_staleness;
    let index = node.metastore.index_to_read(&name, staleness).await?;
    let own = node.metastore.routing_of(&name, staleness).await?;
    let given = asked.params.get("routing").filter(|routing| !routing.is_empty());
    routed(&name, own.as_ref(), given.map(str::to_owned))?;
    // Neither a list nor a pattern.
    let routing = Routing::of(&node.metastore.manifest(&index, staleness).await?.config);
    let given = asked.params.get("routing");
    routing.check(&id, given).and_then(|()| routing.check_known(&id)).map_err(Error::from)?;
    // An alias says which documents it is about, so it is searched by name.
    let scope = asked.scope(&name)?;
    let only = json!({ "ids": { "values": [id] } });
    let mut request = SearchRequest {
        post_filter: Some(only.clone()),
        size: 1,
        explain: true,
        seq_no_primary_term: true,
        track_total: TrackTotal::No,
        ..SearchRequest::default()
    };
    let wants_document = OPTIONS[..4].iter().any(|name| asked.params.get(name).is_some())
        && asked.params.get("_source") != Some("false");
    request.apply(&asked.params)?;
    request.query = Some(query);
    let mut out = json!({ "_index": index, "_id": id });
    let found = node.search.search(scope, &request).await.map_err(of_one_index)?;
    let Some(hit) = found.hits.into_iter().next() else {
        let exists = SearchRequest { query: Some(only), size: 0, ..SearchRequest::default() };
        let exists = node.search.search(&*index, &exists).await?.total > 0;
        out["matched"] = json!(false);
        if !exists {
            return Ok((StatusCode::NOT_FOUND, Json(out)).into_response());
        }
        let why = "the document does not match the query";
        out["explanation"] = json!({ "value": 0.0, "description": why, "details": [] });
        return Ok(Json(out).into_response());
    };
    out["matched"] = json!(true);
    out["explanation"] = hit.explanation.clone().unwrap_or_default();
    if wants_document || asked.params.get("stored_fields").is_some() {
        let mut document = Map::from_iter([("found".to_string(), json!(true))]);
        if let Some(seq_no) = hit.seq_no {
            document.insert("_seq_no".into(), json!(seq_no));
            document.insert("_primary_term".into(), json!(i64::from(seq_no >= 0)));
        }
        if let Some(source) = &hit.source {
            document.insert("_source".into(), serde_json::from_str(source.get()).map_err(Error::internal)?);
        }
        if !hit.fields.is_empty() {
            document.insert("fields".into(), json!(hit.fields));
        }
        out["get"] = Value::Object(document);
    }
    Ok(Json(out).into_response())
}
