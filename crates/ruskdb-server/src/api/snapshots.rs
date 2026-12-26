//! Repositories and snapshots.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use futures::StreamExt;
use ruskdb_common::{Error, Problem, Result, flag as flag_value, java_text, names};
use ruskdb_metastore::Expand;
use ruskdb_metastore::names::matches;
use ruskdb_snapshots::{Id, Line, Progress, Record, Repository, State as Is};
use serde_json::{Map, Value, json};

use super::conditions::validation_failed;
use super::data_streams::done;
use super::ingest::date;
use super::options::{Params, expand, flag, hint, only_known, strict_flag};
use super::settings::{flatten_in_full, nest};
use super::tasks::opaque_id;
use super::{ApiResult, json_body};
use crate::Node;
use crate::snapshots::{Definition, Wanted, metadata, names_in, shards};
use crate::units::add_readable;

/// Records that are read at once.
const READS: usize = 16;

/// `PUT /_snapshot/{repository}`.
pub(super) async fn put_repository(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    only_known(&format!("/_snapshot/{name}"), &params, &["verify", "master_timeout", "timeout"])?;
    let body = json_body(&body)?;
    let empty = Map::new();
    let given = body.as_object().unwrap_or(&empty);
    if let Some(other) = given.keys().find(|key| !matches!(key.as_str(), "type" | "settings")) {
        return Err(Error::invalid(format!(
            "unknown field [{other}] of a repository{}",
            hint(other, &["type", "settings"])
        ))
        .into());
    }
    let Some(kind) = given.get("type").and_then(Value::as_str).filter(|kind| !kind.is_empty()) else {
        return Err(validation_failed(&["type is missing".into()]).into());
    };
    let settings = match given.get("settings") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(settings @ Value::Object(_)) => {
            let given = flatten_in_full(settings).into_iter().filter(|(_, value)| !value.is_null());
            let mut out = BTreeMap::new();
            for (name, value) in given {
                if value.is_array() || value.is_object() {
                    return Err(Error::invalid(format!("setting [{name}] takes a single value")).into());
                }
                out.insert(name, java_text(&value));
            }
            out
        }
        Some(_) => return Err(Error::invalid("[settings] has to be an object").into()),
    };
    let verify = strict_flag(&params, "verify")?.unwrap_or(true);
    node.put_repository(&name, Definition { kind: kind.to_string(), settings }, verify).await?;
    done()
}

/// `GET /_snapshot/{repositories}`.
pub(super) async fn get_repositories(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    only_known(&format!("/_snapshot/{names}"), &params, &["local", "master_timeout"])?;
    let known = node.repositories(Duration::ZERO).await?;
    let mut out = Map::new();
    for (name, definition) in known.select(&names)? {
        let settings = definition.settings.iter().map(|(name, value)| (name.clone(), value.as_str().into()));
        let mut described = json!({ "type": definition.kind, "settings": nest(settings.collect()) });
        // It is there to be seen, whether or not it can be reached.
        let uuid = async { node.open_repository(name, definition)?.uuid(Duration::ZERO).await };
        if let Ok(Some(uuid)) = uuid.await {
            described["uuid"] = uuid.into();
        }
        out.insert(name.clone(), described);
    }
    Ok(Json(out.into()))
}

pub(super) async fn get_all_repositories(node: State<Node>, params: Query<Params>) -> ApiResult {
    get_repositories(node, Path("_all".into()), params).await
}

/// `DELETE /_snapshot/{repositories}`.
pub(super) async fn delete_repositories(State(node): State<Node>, Path(names): Path<String>) -> ApiResult {
    node.delete_repositories(&names).await?;
    done()
}

/// `POST /_snapshot/{repository}/_verify`.
pub(super) async fn verify(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    node.repository(&name).await?.verify().await?;
    Ok(Json(json!({ "nodes": { node.identity.id.as_str(): { "name": node.identity.name } } })))
}

/// `POST /_snapshot/{repository}/_cleanup`.
pub(super) async fn clean_up(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    let cleared = node.repository(&name).await?.clean_up().await?;
    Ok(Json(json!({ "results": { "deleted_bytes": cleared.bytes, "deleted_blobs": cleared.files } })))
}

/// The feature whose state can be in a snapshot.
const SYNONYMS: &str = "synonyms";

/// Whether the sets of synonyms are meant by a list of features. They go with
/// the state of the cluster if nothing is said about them.
fn has_synonyms(features: &[String], global: bool) -> Result<bool> {
    let is_none = |feature: &String| feature.eq_ignore_ascii_case("none");
    if features.iter().any(is_none) && features.len() > 1 {
        return Err(Error::invalid(format!(
            "the feature_states value [none] is for no feature at all, but there are others: [{}]",
            features.join(", ")
        )));
    }
    if let Some(feature) = features.iter().find(|feature| !is_none(feature) && *feature != SYNONYMS) {
        return Err(Error::invalid(format!(
            "the state of feature [{feature}] is not supported in snapshots: there is that of [{SYNONYMS}]"
        )));
    }
    Ok(match features.first() {
        None => global,
        Some(feature) => !is_none(feature),
    })
}

/// What a snapshot is to have in it, from the body of a request.
fn wanted(body: &Value) -> Result<Wanted> {
    const KNOWN: [&str; 9] = [
        "allow_no_indices",
        "expand_wildcards",
        "feature_states",
        "ignore_unavailable",
        "include_global_state",
        "indices",
        "metadata",
        "partial",
        // Of restoring one. It says nothing here, and clients send it.
        "index_settings",
    ];
    let mut wanted = Wanted {
        indexes: String::new(),
        expand: Expand::EVERYTHING,
        partial: false,
        global: true,
        synonyms: true,
        metadata: None,
    };
    let given = match body {
        Value::Null => return Ok(wanted),
        Value::Object(given) => given,
        _ => return Err(Error::invalid("the body of a snapshot has to be an object")),
    };
    let mut options = Params::new();
    let mut features = Vec::new();
    for (key, value) in given {
        match key.as_str() {
            "indices" => wanted.indexes = names(key, value)?.join(","),
            "allow_no_indices" | "ignore_unavailable" => {
                options.insert(key.clone(), flag_value(key, value)?.to_string());
            }
            "expand_wildcards" => {
                options.insert(key.clone(), names(key, value)?.join(","));
            }
            "include_global_state" => wanted.global = flag_value(key, value)?,
            "partial" => wanted.partial = flag_value(key, value)?,
            "feature_states" => features = names(key, value)?,
            "metadata" if value.is_null() => {}
            "metadata" if value.is_object() => wanted.metadata = Some(value.clone()),
            "metadata" => return Err(Error::invalid("malformed metadata, should be an object")),
            "index_settings" => {}
            other => {
                return Err(Error::invalid(format!(
                    "unknown field [{other}] of a snapshot{}",
                    hint(other, &KNOWN)
                )));
            }
        }
    }
    wanted.expand = expand(&options, wanted.expand)?;
    wanted.synonyms = has_synonyms(&features, wanted.global)?;
    Ok(wanted)
}

/// `PUT /_snapshot/{repository}/{snapshot}`.
pub(super) async fn create(
    State(node): State<Node>,
    Path((repository, name)): Path<(String, String)>,
    Query(params): Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let path = format!("/_snapshot/{repository}/{name}");
    only_known(&path, &params, &["wait_for_completion", "master_timeout"])?;
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(false);
    let wanted = wanted(&json_body(&body)?)?;
    let (id, making) = node.begin_snapshot(&repository, &name, wanted, opaque_id(&headers)).await?;
    if !waits {
        return Ok(Json(json!({ "accepted": true })));
    }
    let record = making.await.map_err(Error::internal)??;
    let described = Shown::default().complete(&repository, &id, &record);
    Ok(Json(json!({ "snapshot": described })))
}

fn is_pattern(name: &str) -> bool {
    name == "_all" || name.contains('*')
}

pub(super) fn no_such_snapshot(repository: &str, name: &str) -> Error {
    Problem::new(404, "snapshot_missing_exception", format!("[{repository}:{name}] is missing")).into()
}

/// Those of a repository that a list of names and patterns stands for. Those
/// after a `-` are left out, if anything comes before them.
async fn select(
    repository: &str,
    opened: &Repository,
    expression: &str,
    ignore_unavailable: bool,
) -> Result<Vec<(Id, Line)>> {
    let catalogue = opened.catalogue(Duration::ZERO).await?;
    let all: Vec<(&Id, &Line)> = catalogue.snapshots().collect();
    let mut chosen = vec![false; all.len()];
    for (at, name) in expression.split(',').map(str::trim).filter(|name| !name.is_empty()).enumerate() {
        let (takes, name) = match name.strip_prefix('-').filter(|_| at > 0) {
            Some(name) => (false, name),
            None => (true, name),
        };
        let mut found = false;
        for (chosen, (_, line)) in chosen.iter_mut().zip(&all) {
            let is_meant = match name {
                "_all" => true,
                "_current" => line.state == Is::Running,
                name => line.name == name || matches(name, &line.name),
            };
            if is_meant {
                (*chosen, found) = (takes, true);
            }
        }
        if !found && takes && !ignore_unavailable && !is_pattern(name) && name != "_current" {
            return Err(no_such_snapshot(repository, name));
        }
    }
    let chosen = all.into_iter().zip(chosen).filter(|(_, chosen)| *chosen);
    Ok(chosen.map(|((id, line), _)| (id.clone(), line.clone())).collect())
}

/// `DELETE /_snapshot/{repository}/{snapshots}`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path((repository, names)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    let path = format!("/_snapshot/{repository}/{names}");
    only_known(&path, &params, &["wait_for_completion", "master_timeout"])?;
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(true);
    let opened = node.repository(&repository).await?;
    let ids: Vec<Id> =
        select(&repository, &opened, &names, false).await?.into_iter().map(|(id, _)| id).collect();
    // Seen through even if whoever asked for it goes away.
    let deleting = tokio::spawn(async move {
        let deleted = opened.delete(&ids).await;
        match &deleted {
            Ok(()) => tracing::info!(repository, snapshots = names, "snapshots deleted"),
            Err(error) => {
                tracing::warn!(repository, snapshots = names, %error, "snapshots were not all deleted");
            }
        }
        deleted
    });
    if waits {
        deleting.await.map_err(Error::internal)??;
    }
    done()
}

/// What is told about a snapshot.
struct Shown {
    verbose: bool,
    index_names: bool,
    index_details: bool,
    repository: bool,
}

impl Default for Shown {
    fn default() -> Self {
        Self { verbose: true, index_names: true, index_details: false, repository: true }
    }
}

/// The version of a build as a number that grows with it.
fn version_id(version: &str) -> u64 {
    let mut parts = version.split(['.', '-', '+']).map(|part| part.parse::<u64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    next() * 1_000_000 + next() * 10_000 + next() * 100 + 99
}

impl Shown {
    fn read(params: &Params) -> Result<Self> {
        let flag = |name: &str, usual: bool| Ok::<_, Error>(strict_flag(params, name)?.unwrap_or(usual));
        Ok(Self {
            verbose: flag("verbose", true)?,
            index_names: flag("index_names", true)?,
            index_details: flag("index_details", false)?,
            repository: flag("include_repository", true)?,
        })
    }

    fn outline(&self, repository: &str, id: &Id, name: &str, state: &str) -> Value {
        let mut out = json!({ "snapshot": name, "uuid": id });
        if self.repository {
            out["repository"] = repository.into();
        }
        out["state"] = state.into();
        out
    }

    fn complete(&self, repository: &str, id: &Id, record: &Record) -> Value {
        let state = if record.is_partial() { "PARTIAL" } else { "SUCCESS" };
        let mut out = self.outline(repository, id, &record.name, state);
        let (indexes, streams) = names_in(record);
        if self.index_names {
            out["indices"] = indexes.into();
        }
        out["data_streams"] = streams.into();
        if !self.verbose {
            return out;
        }
        let features = record.synonyms.iter();
        let features = features.map(|_| json!({ "feature_name": SYNONYMS, "indices": [] }));
        out["feature_states"] = features.collect();
        out["version"] = record.version.as_str().into();
        out["version_id"] = version_id(&record.version).into();
        out["include_global_state"] = record.around.global.is_some().into();
        if let Some(metadata) = metadata(record) {
            out["metadata"] = metadata;
        }
        add_times(&mut out, record.started_at_ms, Some(record.ended_at_ms));
        let failures = record.failures.iter().map(|failure| {
            json!({
                "index": failure.index,
                "shard_id": 0,
                "reason": failure.reason,
                "status": "INTERNAL_SERVER_ERROR",
            })
        });
        out["failures"] = failures.collect();
        out["shards"] = shards(record.indexes.len(), record.failures.len());
        if self.index_details {
            let details = record.indexes.iter().map(|index| {
                let details = json!({
                    "shard_count": 1,
                    "size_in_bytes": index.bytes,
                    "max_segments_per_shard": index.splits,
                });
                (index.name.clone(), details)
            });
            out["index_details"] = details.collect::<Map<_, _>>().into();
        }
        out
    }

    /// One that there is no record of: it is being made, or it has failed.
    async fn incomplete(&self, repository: &str, opened: &Repository, id: &Id, line: &Line) -> Result<Value> {
        let state = state_of(opened, id, line).await?;
        let mut out = self.outline(repository, id, &line.name, state.name);
        let plan = opened.plan(id).await?;
        let indexes: Vec<String> =
            plan.into_iter().flat_map(|plan| plan.indexes).map(|(name, _)| name).collect();
        let progress = opened.progress(id).await?;
        if self.index_names {
            out["indices"] = json!(indexes);
        }
        if self.verbose {
            add_times(&mut out, line.started_at_ms, state.ended_at_ms);
            out["failures"] = json!([]);
            out["shards"] = shards(progress.indexes_done, 0);
            out["shards"]["total"] = indexes.len().into();
            if let Some(reason) = state.reason {
                out["reason"] = reason.into();
            }
        }
        Ok(out)
    }
}

fn add_times(out: &mut Value, started: u64, ended: Option<u64>) {
    out["start_time"] = date(started).into();
    out["start_time_in_millis"] = started.into();
    if let Some(ended) = ended {
        out["end_time"] = date(ended).into();
        out["end_time_in_millis"] = ended.into();
        out["duration_in_millis"] = ended.saturating_sub(started).into();
    }
}

/// How a snapshot is doing, in Elasticsearch's words.
pub(super) struct Standing {
    pub name: &'static str,
    pub ended_at_ms: Option<u64>,
    pub reason: Option<String>,
}

async fn state_of(opened: &Repository, id: &Id, line: &Line) -> Result<Standing> {
    let ended = |name, ended_at_ms| Standing { name, ended_at_ms: Some(ended_at_ms), reason: None };
    Ok(match &line.state {
        Is::Complete { ended_at_ms, partial: true } => ended("PARTIAL", *ended_at_ms),
        Is::Complete { ended_at_ms, partial: false } => ended("SUCCESS", *ended_at_ms),
        Is::Failed { ended_at_ms, reason } => {
            Standing { reason: Some(reason.clone()), ..ended("FAILED", *ended_at_ms) }
        }
        Is::Running if opened.seems_dead(id).await? => {
            let reason = "whoever was making it has given no sign for a while and has stopped".to_string();
            Standing { name: "FAILED", ended_at_ms: None, reason: Some(reason) }
        }
        Is::Running | Is::Removed { .. } => Standing { name: "IN_PROGRESS", ended_at_ms: None, reason: None },
    })
}

/// A snapshot that was asked for, and where it is.
pub(super) struct Found {
    pub repository: String,
    opened: Repository,
    pub id: Id,
    pub line: Line,
    /// What is known about it if it is complete.
    pub record: Option<Arc<Record>>,
}

impl Found {
    pub async fn standing(&self) -> Result<Standing> {
        state_of(&self.opened, &self.id, &self.line).await
    }

    async fn is_there(&self) -> Result<bool> {
        let catalogue = self.opened.catalogue(Duration::ZERO).await?;
        Ok(catalogue.line(&self.id).is_some_and(|line| line.state == self.line.state))
    }

    /// How many shards have been copied, how many could not be, and how many
    /// there were to be.
    pub async fn shards(&self) -> Result<(usize, usize, usize)> {
        if let Some(record) = &self.record {
            let (done, failed) = (record.indexes.len(), record.failures.len());
            return Ok((done, failed, done + failed));
        }
        let progress = self.opened.progress(&self.id).await?;
        Ok((progress.indexes_done, 0, progress.indexes))
    }
}

/// The snapshots that lists of names and patterns stand for. Those that
/// cannot be read are an error, unless that is to be ignored.
pub(super) async fn find(
    node: &Node,
    repositories: &str,
    names: &str,
    ignore_unavailable: bool,
) -> Result<Vec<Found>> {
    let known = node.repositories(Duration::ZERO).await?;
    let mut found = Vec::new();
    for (repository, definition) in known.select(repositories)? {
        let chosen = async {
            let opened = node.open_repository(repository, definition)?;
            let chosen = select(repository, &opened, names, ignore_unavailable).await?;
            Ok::<_, Error>(
                chosen
                    .into_iter()
                    .map(|(id, line)| Found {
                        repository: repository.clone(),
                        opened: opened.clone(),
                        id,
                        line,
                        record: None,
                    })
                    .collect::<Vec<_>>(),
            )
        };
        match chosen.await {
            Ok(chosen) => found.extend(chosen),
            Err(error) if ignore_unavailable => {
                tracing::warn!(repository, %error, "a repository cannot be read");
            }
            Err(error) => return Err(error),
        }
    }
    let by_pattern = names.split(',').any(is_pattern);
    let reading = found.into_iter().map(|mut found| async move {
        if let Is::Complete { .. } = found.line.state {
            match found.opened.record(&found.id).await {
                Ok(record) => found.record = Some(record),
                Err(_) if ignore_unavailable => return Ok(None),
                // Somebody may have deleted it since.
                Err(_) if !found.is_there().await? => {
                    let missing = no_such_snapshot(&found.repository, &found.line.name);
                    return if by_pattern { Ok(None) } else { Err(missing) };
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some(found))
    });
    let read: Vec<Result<Option<Found>>> = futures::stream::iter(reading).buffered(READS).collect().await;
    read.into_iter().filter_map(Result::transpose).collect()
}

/// What snapshots are sorted by.
#[derive(Debug, Clone, PartialEq)]
enum Rank {
    Number(u64),
    Text(String),
}

impl Rank {
    fn of(found: &Found, by: &str) -> Result<Self> {
        let record = found.record.as_deref();
        let (indexes, failed) = record.map_or((0, 0), |r| (r.indexes.len(), r.failures.len()));
        let started = found.line.started_at_ms;
        let ended = match found.line.state {
            Is::Complete { ended_at_ms, .. } | Is::Failed { ended_at_ms, .. } => ended_at_ms,
            _ => started,
        };
        Ok(match by {
            "start_time" => Self::Number(started),
            "duration" => Self::Number(ended.saturating_sub(started)),
            "name" => Self::Text(found.line.name.clone()),
            "repository" => Self::Text(found.repository.clone()),
            "index_count" => Self::Number(indexes as u64),
            "shard_count" => Self::Number((indexes + failed) as u64),
            "failed_shard_count" => Self::Number(failed as u64),
            other => return Err(Error::invalid(format!("unknown sort order [{other}]"))),
        })
    }

    /// One that was given as text.
    fn read(&self, text: &str) -> Result<Self> {
        match self {
            Self::Text(_) => Ok(Self::Text(text.to_string())),
            Self::Number(_) => text
                .parse()
                .map(Self::Number)
                .map_err(|_| Error::invalid(format!("[{text}] is no value to sort these snapshots by"))),
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.cmp(b),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
        }
    }

    fn show(&self) -> String {
        match self {
            Self::Number(number) => number.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

fn number_of(params: &Params, name: &str) -> Result<Option<i64>> {
    let parse = |text: &String| {
        text.parse().map_err(|_| {
            Error::invalid(format!("Failed to parse int parameter [{name}] with value [{text}]"))
        })
    };
    params.get(name).map(parse).transpose()
}

/// `GET /_snapshot/{repositories}/{snapshots}`.
pub(super) async fn get(
    State(node): State<Node>,
    Path((repositories, names)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    const KNOWN: [&str; 14] = [
        "after",
        "from_sort_value",
        "ignore_unavailable",
        "include_repository",
        "index_details",
        "index_names",
        "local",
        "master_timeout",
        "offset",
        "order",
        "size",
        "sort",
        "state",
        "verbose",
    ];
    only_known(&format!("/_snapshot/{repositories}/{names}"), &params, &KNOWN)?;
    let shown = Shown::read(&params)?;
    let states: Option<Vec<&str>> =
        params.get("state").map(|states| states.split(',').map(str::trim).collect());
    for state in states.iter().flatten() {
        if !matches!(*state, "IN_PROGRESS" | "SUCCESS" | "FAILED" | "PARTIAL" | "INCOMPATIBLE") {
            let reason = format!("No enum constant org.elasticsearch.snapshots.SnapshotState.{state}");
            return Err(Error::invalid(reason).into());
        }
    }
    let descends = match params.get("order").map(|order| order.to_ascii_lowercase()).as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(other) => {
            return Err(Error::invalid(format!("[order] is [asc] or [desc], not [{other}]")).into());
        }
    };
    let size = match number_of(&params, "size")? {
        None | Some(-1) => usize::MAX,
        Some(size) if size > 0 => usize::try_from(size).unwrap_or(usize::MAX),
        Some(size) => return Err(Error::invalid(format!("[size] is -1 or more than 0, not [{size}]")).into()),
    };
    let offset = number_of(&params, "offset")?.unwrap_or(0);
    let offset = usize::try_from(offset).map_err(|_| Error::invalid("[offset] cannot be less than 0"))?;

    let ignore_unavailable = strict_flag(&params, "ignore_unavailable")?.unwrap_or(false);
    let mut found = find(&node, &repositories, &names, ignore_unavailable).await?;
    if let Some(states) = &states {
        let mut wanted = Vec::new();
        for one in found {
            if states.contains(&state_of(&one.opened, &one.id, &one.line).await?.name) {
                wanted.push(one);
            }
        }
        found = wanted;
    }
    let total = found.len();
    let by = params.get("sort").map_or("start_time", String::as_str);
    let ranks: Result<Vec<Rank>> = found.iter().map(|one| Rank::of(one, by)).collect();
    let mut ranked: Vec<(Rank, Found)> = ranks?.into_iter().zip(found).collect();
    let place = |rank: &Rank, name: &str, repository: &str, other: &(Rank, Found)| {
        let order = rank.compare(&other.0).then_with(|| name.cmp(&other.1.line.name));
        let order = order.then_with(|| repository.cmp(&other.1.repository));
        if descends { order.reverse() } else { order }
    };
    ranked.sort_by(|a, b| place(&a.0, &a.1.line.name, &a.1.repository, b));
    if let (Some(from), Some((like, _))) = (params.get("from_sort_value"), ranked.first()) {
        let from = like.read(from)?;
        let before = if descends { Ordering::Greater } else { Ordering::Less };
        ranked.retain(|(rank, _)| rank.compare(&from) != before);
    }
    if let (Some(after), Some((like, _))) = (params.get("after"), ranked.first()) {
        let parts: Vec<&str> = after.splitn(3, ',').collect();
        let [rank, repository, name] = parts[..] else {
            return Err(Error::invalid("[after] has to be what [next] was in an answer").into());
        };
        let rank = like.read(rank)?;
        ranked.retain(|other| place(&rank, name, repository, other) == Ordering::Less);
    }
    let left = ranked.len().saturating_sub(offset);
    let page: Vec<(Rank, Found)> = ranked.into_iter().skip(offset).take(size).collect();
    let remaining = left - page.len();

    let mut snapshots = Vec::with_capacity(page.len());
    for (_, one) in &page {
        snapshots.push(match &one.record {
            Some(record) => shown.complete(&one.repository, &one.id, record),
            None => shown.incomplete(&one.repository, &one.opened, &one.id, &one.line).await?,
        });
    }
    let mut out = json!({ "snapshots": snapshots, "total": total, "remaining": remaining });
    if let (Some((rank, last)), true) = (page.last(), remaining > 0) {
        out["next"] = format!("{},{},{}", rank.show(), last.repository, last.line.name).into();
    }
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

fn counted(files: usize, bytes: u64) -> Value {
    json!({ "file_count": files, "size_in_bytes": bytes })
}

/// How far the shards of a snapshot have come.
fn stages(started: usize, done: usize, failed: usize) -> Value {
    json!({
        "initializing": 0,
        "started": started,
        "finalizing": 0,
        "done": done,
        "failed": failed,
        "total": started + done + failed,
    })
}

fn status_of_complete(found: &Found, record: &Record) -> Value {
    let times = |stats: &mut Value, started: u64, ended: u64| {
        stats["start_time_in_millis"] = started.into();
        stats["time_in_millis"] = ended.saturating_sub(started).into();
    };
    let (mut files, mut bytes, mut new_files, mut new_bytes) = (0, 0, 0, 0);
    let mut indexes = Map::new();
    for index in &record.indexes {
        (files, bytes) = (files + index.files, bytes + index.bytes);
        (new_files, new_bytes) = (new_files + index.new_files, new_bytes + index.new_bytes);
        let mut stats = json!({
            "incremental": counted(index.new_files, index.new_bytes),
            "total": counted(index.files, index.bytes),
        });
        times(&mut stats, index.started_at_ms, index.ended_at_ms);
        let described = json!({
            "shards_stats": stages(0, 1, 0),
            "stats": stats,
            "shards": { "0": { "stage": "DONE", "stats": stats } },
        });
        indexes.insert(index.name.clone(), described);
    }
    for failure in &record.failures {
        let nothing = json!({
            "incremental": counted(0, 0),
            "total": counted(0, 0),
            "start_time_in_millis": 0,
            "time_in_millis": 0,
        });
        let described = json!({
            "shards_stats": stages(0, 0, 1),
            "stats": nothing,
            "shards": { "0": { "stage": "FAILURE", "stats": nothing, "reason": failure.reason } },
        });
        indexes.insert(failure.index.clone(), described);
    }
    let mut stats = json!({ "incremental": counted(new_files, new_bytes), "total": counted(files, bytes) });
    times(&mut stats, record.started_at_ms, record.ended_at_ms);
    json!({
        "snapshot": record.name,
        "repository": found.repository,
        "uuid": found.id,
        "state": if record.is_partial() { "PARTIAL" } else { "SUCCESS" },
        "include_global_state": record.around.global.is_some(),
        "shards_stats": stages(0, record.indexes.len(), record.failures.len()),
        "stats": stats,
        "indices": indexes,
    })
}

async fn status_of_other(found: &Found) -> Result<Value> {
    let standing = state_of(&found.opened, &found.id, &found.line).await?;
    let Progress { indexes, indexes_done, files, bytes, new_files, new_bytes, copied_files, copied_bytes } =
        found.opened.progress(&found.id).await?;
    let started = found.line.started_at_ms;
    let until = standing.ended_at_ms.unwrap_or_else(ruskdb_metastore::now_ms);
    let mut out = json!({
        "snapshot": found.line.name,
        "repository": found.repository,
        "uuid": found.id,
        "state": if standing.name == "IN_PROGRESS" { "STARTED" } else { standing.name },
        "shards_stats": stages(indexes.saturating_sub(indexes_done), indexes_done, 0),
        "stats": {
            "incremental": counted(new_files, new_bytes),
            "processed": counted(copied_files, copied_bytes),
            "total": counted(files, bytes),
            "start_time_in_millis": started,
            "time_in_millis": until.saturating_sub(started),
        },
        // Told as a whole while it is being made.
        "indices": {},
    });
    if let Some(reason) = standing.reason {
        out["reason"] = reason.into();
    }
    Ok(out)
}

async fn show_status(node: &Node, repositories: &str, names: &str, params: &Params) -> ApiResult {
    only_known("/_snapshot/_status", params, &["ignore_unavailable", "master_timeout"])?;
    let ignore_unavailable = strict_flag(params, "ignore_unavailable")?.unwrap_or(false);
    let mut out = Vec::new();
    for found in find(node, repositories, names, ignore_unavailable).await? {
        out.push(match &found.record {
            Some(record) => status_of_complete(&found, record),
            None => status_of_other(&found).await?,
        });
    }
    let mut out = json!({ "snapshots": out });
    if flag(params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

/// `GET /_snapshot/{repository}/{snapshots}/_status`.
pub(super) async fn status(
    State(node): State<Node>,
    Path((repository, names)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_status(&node, &repository, &names, &params).await
}

/// `GET /_snapshot/{repository}/_status`: of those that are being made.
pub(super) async fn status_of_running(
    State(node): State<Node>,
    Path(repository): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_status(&node, &repository, "_current", &params).await
}

pub(super) async fn status_of_all_running(node: State<Node>, params: Query<Params>) -> ApiResult {
    status_of_running(node, Path("_all".into()), params).await
}

/// What Elasticsearch can do with snapshots besides, and is not here.
pub(super) async fn not_supported(uri: axum::http::Uri) -> ApiResult {
    let what = uri
        .path()
        .split('/')
        .find(|part| matches!(*part, "_analyze" | "_clone" | "_mount" | "_verify_integrity"));
    Err(Error::invalid(format!("[{}] of snapshots is not supported yet", what.unwrap_or_default())).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_as_numbers() {
        assert_eq!(version_id("0.0.1"), 199);
        assert!(version_id("0.1.0") > version_id("0.0.99-beta"));
        assert_eq!(version_id(""), 99);
    }

    #[test]
    fn what_goes_into_a_snapshot() {
        let all = wanted(&Value::Null).unwrap();
        assert!(all.global && !all.partial && all.expand == Expand::EVERYTHING && all.indexes.is_empty());
        let some = wanted(&json!({
            "indices": ["a", "b*"],
            "ignore_unavailable": true,
            "include_global_state": "false",
            "feature_states": ["none"],
            "partial": true,
            "metadata": { "by": "me" },
        }))
        .unwrap();
        assert_eq!((some.indexes.as_str(), some.global, some.partial), ("a,b*", false, true));
        let synonyms = |body: Value| wanted(&body).unwrap().synonyms;
        assert!(all.synonyms && !some.synonyms);
        assert!(!synonyms(json!({ "include_global_state": false, "feature_states": [] })));
        assert!(!synonyms(json!({ "feature_states": ["none"] })));
        assert!(synonyms(json!({ "include_global_state": false, "feature_states": ["synonyms"] })));
        assert!(some.expand.ignore_unavailable && some.metadata.is_some());
        for wrong in [
            json!([]),
            json!({ "indces": "a" }),
            json!({ "metadata": "a" }),
            json!({ "feature_states": ["geoip"] }),
            json!({ "feature_states": ["none", "synonyms"] }),
            json!({ "expand_wildcards": "some" }),
        ] {
            assert!(wanted(&wrong).is_err(), "{wrong}");
        }
    }
}
