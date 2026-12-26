//! Data stream endpoints.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, IndexConfig, IndexMode, Problem, Result, TIMESTAMP, java_text};
use ruskdb_metastore::names::{check_plain, is_an_alias};
use ruskdb_metastore::streams::{Selected, no_such_stream};
use ruskdb_metastore::{Backing, Expand, Own, Row, Stream};
use ruskdb_search::{Scope, SearchRequest};
use ruskdb_split::{Period, instant};
use serde_json::{Value, json};

use super::conditions::validation_failed;
use super::error::describe;
use super::lifecycle::{add_policy, managed_by};
use super::options::{Params, expand, flag, strict_flag};
use super::settings::{describe_given, flatten_in_full, nest};
use super::{ApiResult, json_body};
use crate::Node;
use crate::streams::{
    ActionKind, Aging, Limits, Outlook, Reach, StreamAction, describe as describe_lifecycle, joined,
    lifecycle_of, next_config, reach,
};
use crate::templates::problem;
use crate::units::size_text;

pub(super) fn done() -> ApiResult {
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

/// `DELETE /_data_stream/{names}`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let chosen = select(&node, &names, &params, Duration::ZERO).await?;
    if chosen.is_empty() && !names.contains('*') && !names.split(',').any(|name| name == "_all") {
        let reason = format!("data streams [{names}] not found");
        return Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into());
    }
    node.delete_streams(chosen.into_iter().map(|(name, _)| name).collect()).await?;
    done()
}

/// `GET /_data_stream`.
pub(super) async fn get_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get(state, Path("*".into()), params).await
}

/// The streams that `names` means, as they were a moment ago.
pub(super) async fn chosen(node: &Node, names: &str, params: &Params) -> Result<Vec<(String, Stream)>> {
    select(node, names, params, node.config.search.manifest_staleness).await
}

pub(super) async fn select(
    node: &Node,
    names: &str,
    params: &Params,
    staleness: Duration,
) -> Result<Vec<(String, Stream)>> {
    check_plain(names)?;
    let expand = expand(params, Expand::INDEXES)?;
    let streams = node.metastore.streams(staleness).await?;
    let Selected { streams: chosen, missing, unmatched } = streams.select(names, expand.hidden);
    if let Some(pattern) = unmatched.first().filter(|_| !expand.allow_no_indices) {
        return Err(no_such_stream(pattern));
    }
    for name in missing.into_iter().filter(|_| !expand.ignore_unavailable) {
        if node.metastore.is_alias(name, staleness).await? {
            return Err(is_an_alias(name));
        }
        // An index is no data stream, but it is there.
        if node.metastore.manifest(name, staleness).await.is_err() {
            return Err(no_such_stream(name));
        }
    }
    Ok(chosen.into_iter().map(|(name, stream)| (name.to_string(), stream.clone())).collect())
}

/// The failure store of a stream.
async fn failure_store(
    node: &Node,
    name: &str,
    stream: &Stream,
    limits: &Limits,
    defaults: bool,
) -> Result<Value> {
    let store = &stream.failures;
    let enabled = node.keeps_failures(name, store.options.as_ref()).await?;
    let own = lifecycle_of(stream, Row::Failures);
    let aging = Aging::of(name, Row::Failures, own, limits)?;
    let indexes = store.indexes.iter().map(|Backing { index, uuid, .. }| {
        json!({ "index_name": index, "index_uuid": uuid, "managed_by": managed_by(None, aging.as_ref()) })
    });
    let mut out = json!({
        "enabled": enabled,
        // The first failure makes the first index.
        "rollover_on_write": store.rollover_on_write || store.indexes.is_empty(),
        "indices": indexes.collect::<Vec<_>>(),
    });
    if enabled || own.is_some() || !store.indexes.is_empty() {
        out["lifecycle"] = describe_lifecycle(own, aging.as_ref(), defaults);
    }
    Ok(out)
}

/// `GET /_data_stream/{names}`.
pub(super) async fn get(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let templates = node.templates().await?;
    let staleness = node.config.search.manifest_staleness;
    let (limits, defaults) = (node.limits(staleness).await?, flag(&params, "include_defaults"));
    let mut out = Vec::new();
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut status = "GREEN";
        let aging = Aging::of(&name, Row::Data, stream.lifecycle.as_ref(), &limits)?;
        let mut indexes = Vec::with_capacity(stream.indexes.len());
        let mut last_mode = IndexMode::Standard;
        let mut periods = Vec::new();
        for Backing { index, uuid, .. } in &stream.indexes {
            let manifest = node.metastore.manifest(index, staleness).await;
            if matches!(manifest, Err(Error::Internal(_))) {
                status = "RED";
            }
            let config = manifest.as_ref().ok().map(|manifest| &manifest.config);
            last_mode = config.map_or(IndexMode::Standard, IndexConfig::mode);
            let mut described = json!({
                "index_name": index,
                "index_uuid": uuid,
                "managed_by": managed_by(config, aging.as_ref()),
                "index_mode": last_mode.name(),
            });
            add_policy(&mut described, config);
            indexes.push(described);
            if let Some(config) = config {
                periods.extend(Period::of(config)?);
            }
        }
        let failure_store = failure_store(&node, &name, &stream, &limits, defaults).await?;
        let next = next_config(&templates, &name, &stream.own);
        let mode = next.as_ref().map_or(last_mode, IndexConfig::mode);
        let mut described = json!({
            "name": name,
            "timestamp_field": { "name": TIMESTAMP },
            "indices": indexes,
            "generation": stream.generation,
            "status": status,
            "next_generation_managed_by": managed_by(next.as_ref(), aging.as_ref()),
            "hidden": stream.hidden,
            "system": false,
            "allow_custom_routing": stream.allow_custom_routing,
            "replicated": false,
            "rollover_on_write": stream.rollover_on_write,
            "index_mode": mode.name(),
            "settings": own_settings(&stream.own),
            "mappings": stream.own.mappings.unwrap_or_else(|| json!({})),
            "failure_store": failure_store,
        });
        add_policy(&mut described, next.as_ref());
        if stream.lifecycle.is_some() {
            let lifecycle = describe_lifecycle(stream.lifecycle.as_ref(), aging.as_ref(), defaults);
            described["lifecycle"] = lifecycle;
        }
        if let Some((template, about)) = templates.matching(&name, false) {
            described["template"] = template.as_str().into();
            if let Some(meta) = &about.meta {
                described["_meta"] = meta.clone();
            }
        }
        if !periods.is_empty() {
            let periods = joined(periods).into_iter();
            let periods = periods
                .map(|period| json!({ "start": instant(period.from, 3), "end": instant(period.until, 3) }));
            described["time_series"] = json!({ "temporal_ranges": periods.collect::<Vec<_>>() });
        }
        if flag(&params, "verbose") {
            described["maximum_timestamp"] = last_time(&node, &name).await?.into();
        }
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

/// The latest time of all documents of an expression, zero if there is none.
async fn last_time(node: &Node, expression: &str) -> Result<i64> {
    let body = json!({
        "size": 1,
        "sort": [{ TIMESTAMP: "desc" }],
        "_source": false,
        "docvalue_fields": [{ "field": TIMESTAMP, "format": "epoch_millis" }],
    });
    let scope = Scope { expression, expand: Expand { ignore_unavailable: true, ..Expand::DOCUMENTS } };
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
        for backing in stream.all() {
            let manifest =
                node.metastore.manifest(&backing.index, node.config.search.manifest_staleness).await;
            bytes += manifest.map_or(0, |manifest| manifest.size_bytes());
        }
        let described = json!({
            "data_stream": name,
            "backing_indices": stream.all().count(),
            // Of what it could not take as well, as with the sizes.
            "maximum_timestamp": last_time(&node, &format!("{name},{name}::failures")).await?,
        });
        out.push(sized(described, "store_size", bytes));
        total += bytes;
        shards += stream.all().count();
    }
    let all = json!({
        "_shards": { "total": shards, "successful": shards, "failed": 0 },
        "data_stream_count": out.len(),
        "backing_indices": shards,
        "data_streams": out,
    });
    Ok(Json(sized(all, "total_store_size", total)))
}

fn own_settings(own: &Own) -> Value {
    nest(own.settings.iter().map(|(name, value)| (name.clone(), value.clone().into())).collect())
}

fn settings_of(outlook: &Outlook) -> Value {
    json!({
        "settings": own_settings(&outlook.own),
        "effective_settings": describe_given(&outlook.next, false, false),
    })
}

fn mappings_of(outlook: &Outlook) -> Value {
    let mut out = json!({ "effective_mappings": outlook.next.mapping });
    if let Some(mappings) = &outlook.own.mappings {
        out["mappings"] = mappings.clone();
    }
    out
}

/// `GET /_data_stream/{names}/_settings`.
pub(super) async fn get_settings(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let (templates, scripts) = tokio::try_join!(node.templates(), node.stored_scripts())?;
    let mut out = Vec::new();
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut described = settings_of(&node.outlook(&templates, &name, &stream.own, &scripts)?);
        described["name"] = name.into();
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

/// `GET /_data_stream/{names}/_mappings`.
pub(super) async fn get_mappings(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let (templates, scripts) = tokio::try_join!(node.templates(), node.stored_scripts())?;
    let mut out = Vec::new();
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut described = mappings_of(&node.outlook(&templates, &name, &stream.own, &scripts)?);
        if stream.own.mappings.is_none() {
            described["mappings"] = json!({});
        }
        described["name"] = name.into();
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

fn read_object(body: &[u8]) -> Result<Value> {
    match json_body(body)? {
        Value::Null => Err(Problem::bad("parse_exception", "request body is required").into()),
        body @ Value::Object(_) => Ok(body),
        _ => Err(Problem::bad("parsing_exception", "request body must be an object").into()),
    }
}

/// `PUT /_data_stream/{names}/_settings`. What goes wrong with one stream is
/// said there, and does not keep the others from being changed.
pub(super) async fn put_settings(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let given = flatten_in_full(&read_object(&body)?);
    let dry_run = strict_flag(&params, "dry_run")?.unwrap_or(false);
    let that = |wanted: Reach| {
        let mut names: Vec<&String> = given.keys().filter(|name| reach(name) == Some(wanted)).collect();
        names.sort_unstable();
        json!(names)
    };
    let mut out = Vec::new();
    for (name, _) in select(&node, &names, &params, Duration::ZERO).await? {
        let changed = node.change_stream_settings(&name, &given, dry_run).await;
        let mut described = match &changed {
            Ok((outlook, _)) => settings_of(outlook),
            Err(error) => {
                json!({ "settings": {}, "effective_settings": {}, "error": describe(error).reason })
            }
        };
        described["name"] = name.into();
        described["applied_to_data_stream"] = changed.is_ok().into();
        let of = |reach| if changed.is_ok() { that(reach) } else { json!([]) };
        described["index_settings_results"] = json!({
            "applied_to_data_stream_only": of(Reach::None),
            "applied_to_data_stream_and_write_indices": of(Reach::Last),
            "applied_to_data_stream_and_backing_indices": of(Reach::All),
        });
        if let Ok((_, failed)) = &changed
            && !failed.is_empty()
        {
            let failed = failed.iter().map(|(index, why)| json!({ "index": index, "error": why }));
            described["index_settings_results"]["errors"] = failed.collect();
        }
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

/// `PUT /_data_stream/{names}/_mappings`. An empty body leaves only what the
/// template says.
pub(super) async fn put_mappings(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let mappings = read_object(&body)?;
    if mappings.get("_doc").is_some() {
        return Err(Error::invalid("the mappings of a data stream cannot be within [_doc]").into());
    }
    let mappings = Some(&mappings).filter(|mappings| mappings.as_object().is_some_and(|it| !it.is_empty()));
    let dry_run = strict_flag(&params, "dry_run")?.unwrap_or(false);
    let mut out = Vec::new();
    for (name, _) in select(&node, &names, &params, Duration::ZERO).await? {
        let changed = node.change_stream_mappings(&name, mappings, dry_run).await;
        let mut described = match &changed {
            Ok(outlook) => mappings_of(outlook),
            Err(error) => {
                json!({ "mappings": {}, "effective_mappings": {}, "error": describe(error).reason })
            }
        };
        described["name"] = name.into();
        described["applied_to_data_stream"] = changed.is_ok().into();
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out })))
}

/// `POST /_data_stream/_migrate/{alias}`.
pub(super) async fn migrate(State(node): State<Node>, Path(alias): Path<String>) -> ApiResult {
    node.migrate_to_stream(&alias).await?;
    done()
}

/// `POST /_data_stream/_modify`.
pub(super) async fn modify(State(node): State<Node>, body: Bytes) -> ApiResult {
    let actions = read_actions(&json_body(&body)?)?;
    let selects = actions.iter().filter(|action| check_plain(&action.stream).is_err());
    let wrong: Vec<String> = selects
        .map(|action| {
            let name = &action.stream;
            format!("selectors [::] are not supported in data stream modification actions but found [{name}]")
        })
        .collect();
    if !wrong.is_empty() {
        return Err(validation_failed(&wrong).into());
    }
    node.modify_streams(&actions).await?;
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
        if let Some(other) = about_all
            .into_iter()
            .find(|key| !matches!(key.as_str(), "data_stream" | "index" | "failure_store"))
        {
            return Err(unknown("data_stream_action", other));
        }
        let name = |key: &str| {
            let name = about.get(key).and_then(Value::as_str).map(str::to_string);
            name.ok_or_else(|| Error::invalid(format!("[{key}] of [{kind}] must be a name")))
        };
        let row = match about.get("failure_store") {
            None | Some(Value::Bool(false)) => Row::Data,
            Some(Value::Bool(true)) => Row::Failures,
            Some(Value::String(text)) if text == "true" => Row::Failures,
            Some(Value::String(text)) if text == "false" => Row::Data,
            Some(other) => {
                let other = java_text(other);
                return Err(Error::invalid(format!(
                    "Failed to parse value [{other}] as only [true] or [false] are allowed."
                )));
            }
        };
        let kind = match kind.as_str() {
            "add_backing_index" => ActionKind::Add,
            "remove_backing_index" => ActionKind::Remove,
            "delete_backing_index" => ActionKind::Delete,
            other => return Err(unknown("data_stream_action", other)),
        };
        Ok(StreamAction { kind, stream: name("data_stream")?, row, index: name("index")? })
    };
    actions.iter().map(read).collect::<Result<_>>().map_err(|cause| {
        let reason = "[data_stream_actions] failed to parse field [actions]";
        Problem::bad("x_content_parse_exception", reason).because(problem(cause)).into()
    })
}
