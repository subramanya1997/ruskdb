//! `_ingest`: ingest pipelines, and trying them out.

use std::fmt::Write;
use std::sync::atomic::Ordering::Relaxed;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_dates::{DateFormat, TimeZone};
use ruskdb_extract::{Naming, dictionary};
use ruskdb_pipeline::{
    Counted, Counter, Document, Flow, METADATA, Map, Pipeline, Pipelines as _, Run, Seen, Status, Value,
    read, write_map, write_text,
};
use serde_json::json;

use super::ApiResult;
use super::error::error_body;
use super::options::{Params, flag, only_known, strict_flag};
use super::shape;
use super::simulate::LARGEST_ANSWER;
use crate::Node;
use crate::pipelines::{Kept, Waiting, timestamp};

/// Reads a body that has to be an object. No body at all is none.
pub(super) fn object(body: &Bytes) -> Result<Option<Map>> {
    let text = std::str::from_utf8(body).map_err(|_| Error::invalid("the body is not UTF-8"))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    match read(text.trim()).map_err(|why| why.of(text))? {
        Value::Map(map) => Ok(Some(map)),
        _ => Ok(Some(Map::new())),
    }
}

pub(super) fn no_body() -> Error {
    Problem::bad("parse_exception", "request body or source parameter is required").into()
}

fn parse_exception(property: &str, reason: String) -> Error {
    Problem::bad("parse_exception", format!("[{property}] {reason}")).with("property_name", property).into()
}

pub(super) fn required(property: &str) -> Error {
    parse_exception(property, "required property is missing".into())
}

pub(super) fn not_a(what: &str, property: &str, value: &Value) -> Error {
    parse_exception(property, format!("property isn't a {what}, but of type [{}]", value.class()))
}

pub(super) fn answer(text: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}

/// `2026-12-25T13:59:47.334Z`
pub(super) fn date(millis: u64) -> String {
    let format = DateFormat::parse_pattern("uuuu-MM-dd'T'HH:mm:ss.SSSX");
    let nanos = i128::from(millis) * 1_000_000;
    format.ok().and_then(|format| format.format(nanos, Some(&TimeZone::UTC)).ok()).unwrap_or_default()
}

fn show(kept: &Kept, human: bool, out: &mut String) {
    out.push_str(&kept.config[..kept.config.len() - 1]);
    for (name, millis) in [("created_date", kept.created), ("modified_date", kept.modified)] {
        out.push_str(if out.ends_with('{') { "" } else { "," });
        if human {
            let _ = write!(out, r#""{name}":"{}","#, date(millis));
        }
        let _ = write!(out, r#""{name}_millis":{millis}"#);
    }
    out.push('}');
}

async fn find(node: &Node, uri: &Uri, expression: &str, params: &Params) -> ApiResult<Response> {
    only_known(uri.path(), params, &["summary", "master_timeout", "local"])?;
    let summary = strict_flag(params, "summary")?.unwrap_or(false);
    let pipelines = node.pipelines(std::time::Duration::ZERO).await?;
    let mut out = String::from("{");
    for (id, kept) in pipelines.select(expression) {
        out.push_str(if out.len() > 1 { "," } else { "" });
        write_text(id, &mut out);
        out.push(':');
        match summary {
            true => out.push_str("{}"),
            false => show(kept, flag(params, "human"), &mut out),
        }
    }
    let status = match out.len() > 1 || expression == "*" {
        true => StatusCode::OK,
        false => StatusCode::NOT_FOUND,
    };
    out.push('}');
    Ok((status, answer(out)).into_response())
}

/// `GET /_ingest/pipeline`.
pub(super) async fn get_all(
    State(node): State<Node>,
    uri: Uri,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    find(&node, &uri, "*", &params).await
}

/// `GET /_ingest/pipeline/{id}`.
pub(super) async fn get(
    State(node): State<Node>,
    uri: Uri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    find(&node, &uri, &id, &params).await
}

/// What only the server says about a pipeline.
pub(super) fn check_dates(config: &Map) -> Result<()> {
    let dates = ["created_date", "created_date_millis", "modified_date", "modified_date_millis"];
    match dates.iter().find(|name| config.contains_key(**name)) {
        None => Ok(()),
        Some(name) => {
            let reason = format!("Provided a pipeline property which is managed by the system: {name}.");
            Err(Problem::bad("parse_exception", reason).into())
        }
    }
}

/// `PUT /_ingest/pipeline/{id}`.
pub(super) async fn put(
    State(node): State<Node>,
    uri: Uri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    only_known(uri.path(), &params, &["if_version", "master_timeout", "timeout"])?;
    let if_version = match params.get("if_version") {
        None => None,
        Some(version) => Some(version.parse::<i32>().map_err(|_| {
            Error::invalid(format!(
                "invalid value [{version}] specified for [if_version]. must be an integer value"
            ))
        })?),
    };
    let config = object(&body)?.ok_or_else(no_body)?;
    check_dates(&config)?;
    node.put_pipeline(id, config, body.len(), if_version.map(i64::from)).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `DELETE /_ingest/pipeline/{id}`.
pub(super) async fn delete(State(node): State<Node>, Path(id): Path<String>) -> ApiResult {
    node.delete_pipelines(&id).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `GET /_ingest/processor/grok`: the patterns there are.
pub(super) async fn grok(uri: Uri, Query(params): Query<Params>) -> ApiResult<Response> {
    only_known(uri.path(), &params, &["ecs_compatibility", "s"])?;
    let naming = match params.get("ecs_compatibility").map(String::as_str) {
        None | Some("disabled") => Naming::Legacy,
        Some("v1") => Naming::Ecs,
        Some(other) => {
            return Err(Error::invalid(format!("unsupported ECS compatibility mode [{other}]")).into());
        }
    };
    // They are in the order of their names anyway.
    strict_flag(&params, "s")?;
    let mut out = String::from(r#"{"patterns":{"#);
    // Names with a line before them are parts of others.
    for (name, pattern) in dictionary(naming).iter().filter(|(name, _)| !name.starts_with('_')) {
        out.push_str(if out.ends_with('{') { "" } else { "," });
        write_text(name, &mut out);
        out.push(':');
        write_text(pattern, &mut out);
    }
    Ok(answer(out + "}}"))
}

/// Reads a document of a request to simulate something.
fn read_document(doc: Value) -> Result<Document> {
    let Value::Map(mut doc) = doc else {
        return Err(Error::invalid("malformed [docs] section, should include an inner object"));
    };
    let source = match doc.shift_remove("_source") {
        None | Some(Value::Null) => return Err(required("_source")),
        Some(Value::Map(source)) => source,
        Some(other) => return Err(not_a("map", "_source", &other)),
    };
    let mut meta = |name: &str| doc.shift_remove(name).filter(|value| !value.is_null());
    let mut text = |name: &str| meta(name).map(|value| value.show());
    let index = text("_index").unwrap_or_else(|| "_index".into());
    let id = text("_id").unwrap_or_else(|| "_id".into());
    let (routing, version, kind) = (text("_routing"), text("_version"), text("_version_type"));
    let conditions = [("_if_seq_no", text("_if_seq_no")), ("_if_primary_term", text("_if_primary_term"))];
    let templates = meta("_dynamic_templates");

    let mut document = Document::new(&index, Some(&id), source)?;
    let mut set = |name: &str, value: Value| document.set_meta(name, value);
    if let Some(routing) = routing {
        set("_routing", routing.into())?;
    }
    let number = |text: String| {
        let number = text.parse::<i64>();
        number.map(Value::Long).map_err(|_| {
            Error::from(Problem::bad("number_format_exception", format!("For input string: \"{text}\"")))
        })
    };
    // As if the document had no version.
    set("_version", version.map_or(Ok(Value::Long(-3)), number)?)?;
    if let Some(kind) = kind {
        if !["internal", "external", "external_gte"].contains(&kind.as_str()) {
            return Err(Error::invalid(format!("No version type match [{kind}]")));
        }
        set("_version_type", kind.into())?;
    }
    for (name, value) in conditions {
        if let Some(value) = value {
            set(name, number(value)?)?;
        }
    }
    if let Some(templates) = templates {
        set("_dynamic_templates", templates)?;
    }
    Ok(document)
}

fn read_documents(body: &mut Map) -> Result<Vec<Document>> {
    match body.shift_remove("docs") {
        None | Some(Value::Null) => Err(required("docs")),
        Some(Value::List(docs)) if docs.is_empty() => {
            Err(Error::invalid("must specify at least one document in [docs]"))
        }
        Some(Value::List(docs)) => docs.into_iter().map(read_document).collect(),
        Some(other) => Err(not_a("list", "docs", &other)),
    }
}

fn write_document(document: &Document, out: &mut String) {
    out.push('{');
    for name in METADATA {
        if let Some(value) = document.meta().get(name).filter(|value| !value.is_null()) {
            let _ = write!(out, r#""{name}":"#);
            write_text(&value.show(), out);
            out.push(',');
        }
    }
    out.push_str(r#""_source":"#);
    write_map(document.source(), out);
    out.push_str(r#","_ingest":"#);
    write_map(&document.ingest, out);
    out.push('}');
}

fn write_error(problem: Problem, out: &mut String) {
    out.push_str(&serde_json::to_string(&error_body(&problem.into())).unwrap_or_default());
}

fn write_seen(seen: Seen, out: &mut String) {
    let status = match seen.status {
        Status::Success => "success",
        Status::Error => "error",
        Status::ErrorIgnored => "error_ignored",
        Status::Skipped => "skipped",
        Status::Dropped => "dropped",
    };
    let _ = write!(out, r#"{{"processor_type":"{}","status":"{status}""#, seen.kind);
    for (name, value) in [("description", &seen.description), ("tag", &seen.tag)] {
        if let Some(value) = value {
            let _ = write!(out, r#","{name}":"#);
            write_text(value, out);
        }
    }
    if let Some((condition, held)) = &seen.condition {
        out.push_str(r#","if":{"condition":"#);
        write_text(condition, out);
        let _ = write!(out, r#","result":{held}}}"#);
    }
    match (seen.error, seen.status) {
        (Some(problem), Status::ErrorIgnored) => {
            out.push_str(r#","ignored_error":{"error":"#);
            write_error(problem, out);
            out.push('}');
        }
        (Some(problem), _) => {
            out.push_str(r#","error":"#);
            write_error(problem, out);
        }
        (None, _) => {}
    }
    if let Some(document) = &seen.document {
        out.push_str(r#","doc":"#);
        write_document(document, out);
    }
    out.push('}');
}

/// Runs documents through a pipeline and tells what became of them.
fn simulate_all(
    mut run: Run,
    pipeline: &Pipeline,
    documents: Vec<Document>,
    verbose: bool,
) -> Result<String> {
    let mut out = String::from(r#"{"docs":["#);
    for (at, mut document) in documents.into_iter().enumerate() {
        out.push_str(if at == 0 { "" } else { "," });
        document.ingest.insert("timestamp".into(), timestamp().into());
        let before = out.len();
        if verbose {
            let (seen, _) = run.watched(pipeline, &mut document);
            out.push_str(r#"{"processor_results":["#);
            for (at, seen) in seen.into_iter().enumerate() {
                out.push_str(if at == 0 { "" } else { "," });
                write_seen(seen, &mut out);
            }
            out.push_str("]}");
        } else {
            match run.pipeline(pipeline, &mut document) {
                Ok(Flow::Drop) => out.push_str("null"),
                Ok(_) => {
                    out.push_str(r#"{"doc":"#);
                    write_document(&document, &mut out);
                    out.push('}');
                }
                Err(problem) => {
                    out.push_str(r#"{"error":"#);
                    write_error(problem, &mut out);
                    out.push('}');
                }
            }
        }
        run.keep(out.len() - before)?;
        run.check()?;
    }
    Ok(out + "]}")
}

async fn try_out(
    node: Node,
    uri: Uri,
    id: Option<String>,
    params: Params,
    body: Bytes,
) -> ApiResult<Response> {
    only_known(uri.path(), &params, &["verbose"])?;
    let verbose = params.get("verbose").map_or(Ok(false), |value| shape::flag(value))?;
    let book = node.book(id.iter().map(String::as_str)).await?;
    let waiting = Waiting::default();
    let gone = waiting.gone();
    let work = move || -> Result<String> {
        let mut body = object(&body)?.ok_or_else(no_body)?;
        let pipeline = match &id {
            Some(id) => {
                book.find(id)?.ok_or_else(|| Error::invalid(format!("pipeline [{id}] does not exist")))?
            }
            None => match body.shift_remove("pipeline") {
                None | Some(Value::Null) => return Err(required("pipeline")),
                Some(Value::Map(mut config)) => {
                    for date in ["created_date_millis", "modified_date_millis"] {
                        config.shift_remove(date);
                    }
                    Pipeline::new("_simulate_pipeline", &config, &book.scripts)?.into()
                }
                Some(other) => return Err(not_a("map", "pipeline", &other)),
            },
        };
        let documents = read_documents(&mut body)?;
        let run = Run::new(&book, &book.scripts).within(LARGEST_ANSWER).cancelled_by(gone);
        simulate_all(run, &pipeline, documents, verbose)
    };
    Ok(answer(tokio::task::spawn_blocking(work).await.map_err(Error::internal)??))
}

/// `POST /_ingest/pipeline/_simulate`.
pub(super) async fn simulate(
    State(node): State<Node>,
    uri: Uri,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    try_out(node, uri, None, params, body).await
}

/// `POST /_ingest/pipeline/{id}/_simulate`.
pub(super) async fn simulate_known(
    State(node): State<Node>,
    uri: Uri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    try_out(node, uri, Some(id), params, body).await
}

/// What pipelines have done on this node, for `_nodes/stats`.
pub(super) async fn statistics(node: &Node) -> Result<serde_json::Value> {
    let count = |counter: &Counter| {
        let Counted { count, failed, time, current } = counter.read();
        json!({
            "count": count,
            "time_in_millis": time.as_millis() as u64,
            "current": current,
            "failed": failed,
        })
    };
    let pipelines = node.pipelines(node.config.search.manifest_staleness).await?;
    let mut shown = serde_json::Map::new();
    let stats = &node.workshop.stats;
    for (id, counters) in stats.of(|id, born| pipelines.get(id).is_some_and(|kept| kept.created == born)) {
        let mut pipeline = count(&counters.all);
        pipeline["ingested_as_first_pipeline_in_bytes"] = counters.taken.load(Relaxed).into();
        pipeline["produced_as_first_pipeline_in_bytes"] = counters.made.load(Relaxed).into();
        let steps = counters.steps.iter();
        let steps = steps.map(|(name, counter)| {
            json!({ (name.label.as_str()): { "type": name.kind, "stats": count(counter) } })
        });
        pipeline["processors"] = steps.collect();
        shown.insert(id, pipeline);
    }
    Ok(json!({ "total": count(&stats.all), "pipelines": shown }))
}
