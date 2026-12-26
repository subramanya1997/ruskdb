//! `_tasks`, and what `_reindex` has of its own to manage its tasks: which
//! are running, on any node, and what has come of those nobody waited for.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::names::matches;
use ruskdb_search::request::time_value;
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::nodes::{has_node, is_selected, outline};
use super::options::{Params, flag, strict_flag};
use super::settings::date_text;
use crate::Node;
use crate::auth::Role;
use crate::by_query::{COPY, per_second};
use crate::snapshots::ACTIONS;
use crate::tasks::{About, Id, Record, Silent};
use crate::units::{add_readable, time_text};

const LISTING: &str = "cluster:monitor/tasks/lists";

/// How long is waited for a task unless the client says so.
const USUAL_WAIT: Duration = Duration::from_secs(30);
const LONGEST_WAIT: Duration = Duration::from_secs(86_400);
/// How long a task may take to end once it is told to.
const LAST_WAIT: Duration = Duration::from_secs(600);

/// What the client calls its request.
pub(super) fn opaque_id(headers: &HeaderMap) -> Option<String> {
    headers.get("x-opaque-id").and_then(|id| id.to_str().ok()).map(str::to_owned)
}

/// A node as lists of tasks show it.
pub(crate) fn who(node: &Node) -> Value {
    let mut who = outline(node);
    who["host"] = node.identity.host.as_str().into();
    who["ip"] = node.identity.address().into();
    who
}

/// The tasks a request is about, those of other nodes included. The one that
/// asks is among them.
pub(super) async fn listed(
    node: &Node,
    role: Role,
    params: &Params,
    headers: &HeaderMap,
) -> Result<Vec<Record>> {
    let actions = params.get("actions").map_or("*", String::as_str);
    let nodes = params.get("nodes").or_else(|| params.get("node_id")).map_or("_all", String::as_str);
    // None is part of another.
    if params.get("parent_task_id").is_some_and(|parent| !parent.is_empty()) {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    if is_selected(node, nodes) {
        let about = About {
            action: LISTING,
            description: "".into(),
            cancellable: false,
            opaque_id: opaque_id(headers),
        };
        found.push(node.record(&node.tasks.unlisted(&node.identity.id, about, Arc::new(Silent))));
        found.extend(node.tasks.running().iter().map(|task| node.record(task)));
    }
    found.extend(node.tasks_of_others().await?.into_iter().filter(|record| {
        let names = ["name", "host", "ip"].map(|name| record.who[name].as_str().unwrap_or_default());
        has_node(nodes, &[record.node(), names[0], names[1], names[2]])
    }));
    found.retain(|record| {
        actions.split(',').any(|action| action.is_empty() || matches(action, record.action()))
    });
    Ok(found.into_iter().map(|record| told_to(role, record)).collect())
}

/// Adds times as people read them.
fn readable(task: &mut Value) {
    if let Some(started) = task["start_time_in_millis"].as_u64()
        && let Ok(text) = date_text(started)
    {
        task["start_time"] = text.into();
    }
    if let Some(nanos) = task["running_time_in_nanos"].as_u64() {
        task["running_time"] = time_text(nanos.into()).into();
    }
    if let Some(status) = task.get_mut("status") {
        add_readable(status);
    }
}

/// A task as part of a list.
fn shown(record: &Record, detailed: bool, human: bool) -> Value {
    let mut task = record.task.clone();
    if let Some(task) = task.as_object_mut().filter(|_| !detailed) {
        task.remove("status");
        task.remove("description");
    }
    if human {
        readable(&mut task);
    }
    task
}

fn is_for_admins(record: &Record) -> bool {
    record.action().starts_with(ACTIONS)
}

/// What a key may know of a task. Those about snapshots name repositories and
/// indexes of the past, which are for an admin only.
fn told_to(role: Role, mut record: Record) -> Record {
    if role != Role::Admin && is_for_admins(&record) {
        if let Some(task) = record.task.as_object_mut() {
            task.retain(|member, _| !["description", "status"].contains(&member.as_str()));
            // What the client calls its request.
            task.insert("headers".into(), json!({}));
        }
        record.response = None;
        let reason = "only a key for administration is told the reason";
        record.error = record.error.map(|error| json!({ "type": error["type"], "reason": reason }));
    }
    record
}

/// Tasks by the node that runs them.
fn by_node(records: &[Record], detailed: bool, human: bool) -> Value {
    let mut nodes = Map::new();
    for record in records {
        let node = nodes.entry(record.node()).or_insert_with(|| {
            let mut who = record.who.clone();
            who["tasks"] = json!({});
            who
        });
        node["tasks"][record.id()] = shown(record, detailed, human);
    }
    json!({ "nodes": nodes })
}

/// `GET /_tasks`.
pub(super) async fn list(
    State(node): State<Node>,
    role: Role,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult {
    let records = listed(&node, role, &params, &headers).await?;
    let (detailed, human) = (flag(&params, "detailed"), flag(&params, "human"));
    let tasks = || records.iter().map(|record| (record.id(), shown(record, detailed, human)));
    Ok(Json(match params.get("group_by").map(String::as_str) {
        None | Some("nodes") => by_node(&records, detailed, human),
        Some("parents") => json!({ "tasks": tasks().collect::<Map<_, _>>() }),
        Some("none") => json!({ "tasks": tasks().map(|(_, task)| task).collect::<Vec<_>>() }),
        Some(other) => {
            return Err(Error::invalid(format!(
                "[group_by] must be one of [nodes], [parents] or [none] but was [{other}]"
            ))
            .into());
        }
    }))
}

fn not_found(reason: String) -> Problem {
    Problem::new(404, "resource_not_found_exception", reason)
}

fn no_task(node: &Node, id: &Id) -> Error {
    let problem = not_found(format!("task [{id}] isn't running and hasn't stored its results"));
    if id.node == node.identity.id {
        return problem.into();
    }
    let reason = format!(
        "task [{id}] belongs to the node [{}] which isn't part of the cluster and there is no record of the task",
        id.node
    );
    not_found(reason).because(problem).into()
}

/// The task, once it is done if the request says to wait for that.
async fn find(node: &Node, id: &Id, params: &Params) -> Result<Option<Record>> {
    let most = match params.get("timeout") {
        None => USUAL_WAIT,
        Some(text) => time_value("timeout", text)?.map_or(LONGEST_WAIT, |most| most.min(LONGEST_WAIT)),
    };
    match strict_flag(params, "wait_for_completion")?.unwrap_or(false) {
        true => node.await_task(id, most).await,
        false => node.find_task(id).await,
    }
}

/// `GET /_tasks/{id}`.
pub(super) async fn get(
    State(node): State<Node>,
    role: Role,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let id = Id::read(&id)?;
    let record = find(&node, &id, &params).await?.ok_or_else(|| no_task(&node, &id))?;
    let record = told_to(role, record);
    let mut out = json!({
        "completed": record.completed,
        "task": shown(&record, true, flag(&params, "human")),
    });
    add_outcome(&mut out, record);
    Ok(Json(out))
}

fn add_outcome(out: &mut Value, record: Record) {
    for (name, what) in [("response", record.response), ("error", record.error)] {
        if let Some(what) = what {
            out[name] = what;
        }
    }
}

/// An answer about a task that something could not be done with.
fn node_failure(node: &str, cause: Problem) -> Value {
    let failed = Problem::new(500, "failed_node_exception", format!("Failed node [{node}]"));
    json!({ "node_failures": [failed.with("node_id", node).because(cause)], "nodes": {} })
}

/// `POST /_tasks/{id}/_cancel`.
pub(super) async fn cancel(
    State(node): State<Node>,
    role: Role,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let id = Id::read(&id)?;
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(false);
    let not_there = || node_failure(&id.node, not_found(format!("task [{id}] is not found")));
    // What is not there yet may be about snapshots once it is.
    let Some(found) = node.find_task(&id).await? else { return Ok(Json(not_there())) };
    if role != Role::Admin && is_for_admins(&found) {
        let reason = format!("task [{id}] is about snapshots, which takes a key for administration");
        return Err(Error::Forbidden(reason).into());
    }
    if !found.completed && found.task["cancellable"] == false {
        let reason = format!("task [{id}] doesn't support cancellation");
        return Ok(Json(node_failure(&id.node, Problem::bad("illegal_argument_exception", reason))));
    }
    let Some(record) = node.cancel_task(&id).await? else { return Ok(Json(not_there())) };
    if waits {
        node.await_task(&id, LAST_WAIT).await?;
    }
    Ok(Json(by_node(&[record], false, false)))
}

/// `POST /_tasks/_cancel`.
pub(super) async fn cancel_all(
    State(node): State<Node>,
    role: Role,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult {
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(false);
    let mut cancelled = Vec::new();
    for record in listed(&node, role, &params, &headers).await? {
        if record.task["cancellable"] == true {
            cancelled.extend(node.cancel_task(&Id::read(&record.id())?).await?);
        }
    }
    for record in cancelled.iter().filter(|_| waits) {
        node.await_task(&Id::read(&record.id())?, LAST_WAIT).await?;
    }
    Ok(Json(by_node(&cancelled, false, false)))
}

/// `POST /_reindex/{id}/_rethrottle`, and the same for the others that go
/// through documents.
pub(super) async fn rethrottle(
    State(node): State<Node>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let id = Id::read(&id)?;
    let speed = params
        .get("requests_per_second")
        .ok_or_else(|| Error::invalid("requests_per_second is a required parameter"))?;
    let changed = node.rethrottle_task(&id, per_second(speed)?).await?;
    Ok(Json(match changed {
        Some(record) => by_node(&[record], true, false),
        None if id.node == node.identity.id || node.find_task(&id).await?.is_some() => {
            node_failure(&id.node, not_found(format!("task [{id}] is missing")))
        }
        None => {
            let reason = format!("No such node [{}]", id.node);
            let problem = Problem::new(404, "no_such_node_exception", reason);
            node_failure(&id.node, problem.with("node_id", id.node.as_str()))
        }
    }))
}

/// A task that copies, as `_reindex` tells about it.
fn copying(record: &Record, detailed: bool, human: bool) -> Value {
    let mut task = shown(record, detailed, human);
    if let Some(task) = task.as_object_mut() {
        ["node", "type", "action", "cancellable", "headers"].iter().for_each(|name| drop(task.remove(*name)));
    }
    task["id"] = record.id().into();
    task
}

/// `GET /_reindex`.
pub(super) async fn list_copying(
    State(node): State<Node>,
    role: Role,
    Query(params): Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    if !body.is_empty() {
        return Err(Error::invalid("request [GET /_reindex] does not support having a body").into());
    }
    let (detailed, human) = (flag(&params, "detailed"), flag(&params, "human"));
    let actions = Params::from([("actions".to_string(), COPY.to_string())]);
    let records = listed(&node, role, &actions, &headers).await?;
    let copying: Vec<Value> = records.iter().map(|record| copying(record, detailed, human)).collect();
    Ok(Json(json!({ "reindex": copying })))
}

fn whole(record: Record, human: bool) -> Value {
    let mut out = copying(&record, true, human);
    out["completed"] = record.completed.into();
    add_outcome(&mut out, record);
    out
}

/// `GET /_reindex/{id}`.
pub(super) async fn get_copying(
    State(node): State<Node>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let id = Id::read(&id)?;
    let is_one = |record: &Record| record.action() == COPY;
    let missing = || Error::from(not_found(format!("Reindex operation [{id}] not found")));
    // Nobody has to wait to hear that it is something else.
    node.find_task(&id).await?.filter(is_one).ok_or_else(missing)?;
    let record = find(&node, &id, &params).await?.filter(is_one).ok_or_else(missing)?;
    Ok(Json(whole(record, flag(&params, "human"))))
}

/// `POST /_reindex/{id}/_cancel`.
pub(super) async fn cancel_copying(
    State(node): State<Node>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let id = Id::read(&id)?;
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(true);
    let missing = || Error::from(not_found(format!("reindex task [{id}] either not found or completed")));
    let found = node.find_task(&id).await?;
    found.filter(|record| record.action() == COPY && !record.completed).ok_or_else(missing)?;
    node.cancel_task(&id).await?.ok_or_else(missing)?;
    if !waits {
        return Ok(Json(json!({ "acknowledged": true })));
    }
    let mut record = node.await_task(&id, LAST_WAIT).await?.ok_or_else(missing)?;
    record.task["cancelled"] = true.into();
    Ok(Json(whole(record, flag(&params, "human"))))
}
