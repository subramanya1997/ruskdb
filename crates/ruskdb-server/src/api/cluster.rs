//! `_cluster`: all indexes together, and the settings that go for all of them.
//!
//! Nodes do not know each other, so what is told here about nodes is always
//! about the one that answers.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ruskdb_analysis::SynonymSources;
use ruskdb_common::{DenseVector, Error, FieldMapping, Problem, Result};
use ruskdb_metastore::names::aliases_of;
use ruskdb_metastore::{Expand, Manifest, now_ms};
use serde_json::{Map, Value, json};

use super::allocation::NotVoting;
use super::options::{Params, expand, flag, strict_flag};
use super::settings::{self, nest};
use super::stats::{Wanted, routing};
use super::{ApiResult, json_body, nodes};
use crate::Node;
use crate::auth::Known;
use crate::cluster::{self, DEFAULTS, Settings};
use crate::counters::{Count, Tally};
use crate::units::{add_readable, parse_time};

pub(super) const CLUSTER_NAME: &str = "ruskdb";
/// What every node does.
pub(super) const ROLES: &[&str] = &["data", "ingest", "master"];

/// How long a request waits for something to come about unless it says so.
const USUAL_WAIT: Duration = Duration::from_secs(30);
/// However long it wants to wait: after this it is told that it was in vain.
const LONGEST_WAIT: Duration = Duration::from_secs(600);

/// From best to worst.
const STATUSES: [&str; 3] = ["green", "yellow", "red"];

pub(super) fn health_status(name: &str) -> Result<&'static str> {
    let known = STATUSES.into_iter().find(|status| status.eq_ignore_ascii_case(name));
    known.ok_or_else(|| Error::invalid(format!("unknown cluster health status [{name}]")))
}

/// A number of nodes to wait for, such as `2`, `>=2` or `ge(2)`.
fn enough_nodes(wanted: &str, nodes: u64) -> Result<bool> {
    type Compare = fn(&u64, &u64) -> bool;
    const COMPARE: [(&str, &str, Compare); 4] = [
        (">=", "ge(", |a, b| a >= b),
        ("<=", "le(", |a, b| a <= b),
        (">", "gt(", |a, b| a > b),
        ("<", "lt(", |a, b| a < b),
    ];
    let found = COMPARE.iter().find_map(|(sign, word, compare)| {
        let in_brackets = || wanted.strip_prefix(word)?.strip_suffix(')');
        Some((wanted.strip_prefix(sign).or_else(in_brackets)?, *compare))
    });
    let (number, compare) = found.unwrap_or((wanted, |a, b| a == b));
    match number.trim().parse() {
        Ok(number) => Ok(compare(&nodes, &number)),
        Err(_) => Err(Error::invalid(format!("[wait_for_nodes] is not a number of nodes: [{wanted}]"))),
    }
}

/// What a request about health waits for.
struct Waits {
    status: Option<&'static str>,
    /// Whether there are as many nodes as it wants, which does not change.
    nodes: bool,
    /// `None` for all shards there are.
    shards: Option<u64>,
    timeout: Duration,
}

impl Waits {
    fn read(params: &Params) -> Result<Self> {
        // Nothing is ever moved, set up or queued, so these are always so.
        for name in ["wait_for_no_relocating_shards", "wait_for_no_initializing_shards"] {
            strict_flag(params, name)?;
        }
        if let Some(events) = params.get("wait_for_events") {
            let known = ["immediate", "urgent", "high", "normal", "low", "languid"];
            if !known.iter().any(|known| known.eq_ignore_ascii_case(events)) {
                return Err(Error::invalid(format!("[wait_for_events] has no priority [{events}]")));
            }
        }
        let shards = match params.get("wait_for_active_shards").map(String::as_str) {
            None => Some(0),
            Some("all") => None,
            Some(number) => Some(
                number
                    .parse()
                    .map_err(|_| Error::invalid(format!("cannot parse ActiveShardCount[{number}]")))?,
            ),
        };
        let timeout = match params.get("timeout") {
            Some(text) => {
                let nanos = parse_time("timeout", text)?;
                Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX)).min(LONGEST_WAIT)
            }
            None => USUAL_WAIT,
        };
        Ok(Self {
            status: params.get("wait_for_status").map(|status| health_status(status)).transpose()?,
            nodes: params.get("wait_for_nodes").map_or(Ok(true), |wanted| enough_nodes(wanted, 1))?,
            shards,
            timeout,
        })
    }
}

/// What there is to say about the health of some indexes.
struct Health {
    /// The indexes that can be used, and how many replicas they say they have.
    active: Vec<(String, u64)>,
    /// Those that cannot, most likely because their manifest is damaged.
    broken: Vec<String>,
    /// Whether an index that was named does not exist.
    missing: bool,
}

impl Health {
    async fn look(node: &Node, expression: &str, expand: &Expand) -> Result<Self> {
        let (found, broken, missing) = match node.survey_shards(expression, expand).await {
            Ok((found, broken)) => (found, broken, false),
            Err(Error::NotFound(_)) => {
                let there = Expand { ignore_unavailable: true, allow_no_indices: true, ..*expand };
                let (found, broken) = node.survey_shards(expression, &there).await?;
                (found, broken, true)
            }
            Err(error) => return Err(error),
        };
        let active =
            found.iter().map(|manifest| (manifest.config.name.clone(), settings::replicas(&manifest.config)));
        Ok(Self {
            active: active.collect(),
            broken: broken.into_iter().map(|(name, _)| name).collect(),
            missing,
        })
    }

    /// Never yellow: copies are up to the bucket, and it is never short of
    /// them.
    fn status(&self) -> &'static str {
        if self.broken.is_empty() && !self.missing { "green" } else { "red" }
    }

    fn has(&self, waits: &Waits) -> bool {
        let place = |status| STATUSES.iter().position(|known| *known == status);
        let shards = match waits.shards {
            Some(number) => self.active.len() as u64 >= number,
            None => self.broken.is_empty(),
        };
        !self.missing
            && waits.nodes
            && shards
            && waits.status.is_none_or(|wanted| place(self.status()) <= place(wanted))
    }

    fn describe(&self, timed_out: bool, level: Level) -> Value {
        let (active, broken) = (self.active.len(), self.broken.len());
        let percent = if broken == 0 { 100.0 } else { 100.0 * active as f64 / (active + broken) as f64 };
        let mut out = json!({
            "cluster_name": CLUSTER_NAME,
            "status": self.status(),
            "timed_out": timed_out,
            "number_of_nodes": 1,
            "number_of_data_nodes": 1,
            "active_primary_shards": active,
            "active_shards": active,
            "relocating_shards": 0,
            "initializing_shards": 0,
            "unassigned_shards": broken,
            "unassigned_primary_shards": broken,
            "delayed_unassigned_shards": 0,
            "number_of_pending_tasks": 0,
            "number_of_in_flight_fetch": 0,
            "task_max_waiting_in_queue_millis": 0,
            "active_shards_percent_as_number": percent,
        });
        if level != Level::Cluster {
            let active = self.active.iter().map(|(name, replicas)| (name, *replicas, true));
            let broken = self.broken.iter().map(|name| (name, 0, false));
            let indexes = active.chain(broken).map(|(name, replicas, active)| {
                (name.clone(), health_of_index(replicas, active, level == Level::Shards))
            });
            out["indices"] = indexes.collect::<Map<_, _>>().into();
        }
        out
    }
}

fn health_of_index(replicas: u64, active: bool, with_shard: bool) -> Value {
    let status = if active { "green" } else { "red" };
    let (active, broken) = (u64::from(active), u64::from(!active));
    let mut out = json!({
        "status": status,
        "number_of_shards": 1,
        "number_of_replicas": replicas,
        "active_primary_shards": active,
        "active_shards": active,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": broken,
        "unassigned_primary_shards": broken,
    });
    if with_shard {
        out["shards"] = json!({ "0": {
            "status": status,
            "primary_active": active == 1,
            "active_shards": active,
            "relocating_shards": 0,
            "initializing_shards": 0,
            "unassigned_shards": broken,
            "unassigned_primary_shards": broken,
        } });
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Cluster,
    Indices,
    Shards,
}

async fn health_of(node: &Node, expression: &str, params: &Params) -> ApiResult<Response> {
    let level = match params.get("level").map(String::as_str) {
        None | Some("cluster") => Level::Cluster,
        Some("indices") => Level::Indices,
        Some("shards") => Level::Shards,
        Some(other) => {
            return Err(Error::invalid(format!(
                "level parameter must be one of [cluster] or [indices] or [shards] but was [{other}]"
            ))
            .into());
        }
    };
    let waits = Waits::read(params)?;
    let expand = expand(params, Expand::EVERYTHING)?;
    let deadline = Instant::now() + waits.timeout;
    let mut pause = Duration::from_millis(50);
    loop {
        let health = Health::look(node, expression, &expand).await?;
        if health.has(&waits) {
            return Ok(Json(health.describe(false, level)).into_response());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok((StatusCode::REQUEST_TIMEOUT, Json(health.describe(true, level))).into_response());
        }
        tokio::time::sleep(pause.min(left)).await;
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

/// `GET /_cluster/health`. Whoever has not shown a key where one is needed is
/// told that the node is up, for probes, and nothing about what it holds.
pub(super) async fn health(
    State(node): State<Node>,
    Known(known): Known,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    if known {
        return health_of(&node, "_all", &params).await;
    }
    if params.contains_key("level") {
        return Err(Error::Unauthorized("the health of single indexes takes an API key".into()).into());
    }
    let up = json!({ "cluster_name": CLUSTER_NAME, "status": "green", "number_of_nodes": 1 });
    Ok(Json(up).into_response())
}

pub(super) async fn health_of_indexes(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    health_of(&node, &index, &params).await
}

fn show_settings(settings: &Settings, flat: bool) -> Value {
    let settings = settings.iter().map(|(name, value)| (name.clone(), cluster::shown(name, value))).collect();
    if flat { Value::Object(settings) } else { nest(settings) }
}

/// `GET /_cluster/settings`.
pub(super) async fn get_settings(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    let flat = flag(&params, "flat_settings");
    let persistent = node.persistent_settings(node.config.search.manifest_staleness).await?;
    let transient = node.transient_settings();
    let mut out = json!({
        "persistent": show_settings(&persistent.settings, flat),
        "transient": show_settings(&transient, flat),
    });
    if strict_flag(&params, "include_defaults")?.unwrap_or(false) {
        let is_set = |name: &str| persistent.settings.contains_key(name) || transient.contains_key(name);
        let own = nodes::own_settings(&node);
        let defaults = DEFAULTS.iter().map(|(name, value)| (name.to_string(), value.to_string())).chain(own);
        let defaults: Settings = defaults.filter(|(name, _)| !is_set(name)).collect();
        out["defaults"] = show_settings(&defaults, flat);
    }
    Ok(Json(out))
}

/// `PUT /_cluster/settings`.
pub(super) async fn put_settings(
    State(node): State<Node>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    if body.is_null() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    if let Some(name) = body
        .as_object()
        .and_then(|body| body.keys().find(|name| !matches!(name.as_str(), "persistent" | "transient")))
    {
        let reason = format!("[cluster_update_settings_request] unknown field [{name}]");
        return Err(Error::from(Problem::bad("x_content_parse_exception", reason)).into());
    }
    let (persistent, transient) = node.change_settings(&body).await?;
    let flat = flag(&params, "flat_settings");
    Ok(Json(json!({
        "acknowledged": true,
        "persistent": show_settings(&persistent, flat),
        "transient": show_settings(&transient, flat),
    })))
}

/// `GET /_cluster/pending_tasks`: changes are made by whoever asks for them,
/// one after another in the bucket, and never queue.
pub(super) async fn pending_tasks() -> ApiResult {
    Ok(Json(json!({ "tasks": [] })))
}

impl Node {
    /// Tells this cluster from others. Until something is registered for all
    /// of it there is nothing to tell it by.
    pub(super) async fn cluster_uuid(&self) -> String {
        let uuid = self.metastore.registry().cluster_uuid(self.config.search.manifest_staleness).await;
        uuid.ok().flatten().unwrap_or_else(|| "_na_".into())
    }
}

async fn metadata(node: &Node, uuid: &str, found: &[std::sync::Arc<Manifest>]) -> Result<Value> {
    let aliases = node.metastore.aliases(node.config.search.manifest_staleness).await?;
    let view = settings::View::of(&Params::new());
    let mut indexes = Map::new();
    for manifest in found {
        let config = &manifest.config;
        indexes.insert(
            config.name.clone(),
            json!({
                "version": manifest.version,
                "state": if config.closed { "close" } else { "open" },
                "settings": view.show(manifest)?.0,
                "mappings": { "_doc": config.mapping },
                "aliases": aliases_of(&aliases, manifest).into_keys().collect::<Vec<_>>(),
            }),
        );
    }
    let templates = &node.templates().await?.legacy;
    let not_voting: std::sync::Arc<NotVoting> =
        node.metastore.registry().read(node.config.search.manifest_staleness).await?;
    Ok(json!({
        // Nobody votes on who is master.
        "cluster_coordination": {
            "term": 0,
            "last_committed_config": [],
            "last_accepted_config": [],
            "voting_config_exclusions": not_voting.nodes,
        },
        "cluster_uuid": uuid,
        "cluster_uuid_committed": uuid != "_na_",
        "templates": templates,
        "indices": indexes,
    }))
}

/// `GET /_cluster/state/{metrics}/{index}`.
async fn state_of(node: &Node, metrics: &str, index: &str, params: &Params) -> ApiResult {
    for name in ["wait_for_metadata_version", "wait_for_timeout"] {
        if params.contains_key(name) {
            return Err(Error::invalid(format!("[{name}] is not supported yet")).into());
        }
    }
    let metrics: Vec<&str> = metrics.split(',').collect();
    let wants =
        |metric: &str| metrics.iter().any(|wanted| matches!(*wanted, "_all" | "") || *wanted == metric);
    let usual = Expand { ignore_unavailable: true, ..Expand::EVERYTHING };
    let (found, _) = node.survey(index, &expand(params, usual)?).await?;
    let (id, uuid) = (&node.identity.id, node.cluster_uuid().await);
    let mut out = json!({ "cluster_name": CLUSTER_NAME, "cluster_uuid": uuid });
    if wants("version") {
        let version = node.metastore.registry().version(node.config.search.manifest_staleness).await?;
        out["version"] = version.into();
        out["state_uuid"] = format!("{uuid}/{version}").into();
    }
    if wants("master_node") {
        out["master_node"] = id.as_str().into();
    }
    if wants("blocks") {
        let blocked = found.iter().filter_map(|manifest| {
            let blocks = manifest.blocks();
            (!blocks.is_empty()).then(|| (manifest.config.name.clone(), json!(blocks)))
        });
        let blocked: Map<String, Value> = blocked.collect();
        out["blocks"] = if blocked.is_empty() { json!({}) } else { json!({ "indices": blocked }) };
    }
    if wants("nodes") {
        out["nodes"] = json!({ id: nodes::outline(node) });
    }
    if wants("metadata") {
        out["metadata"] = metadata(node, &uuid, &found).await?;
    }
    let shard = |manifest: &Manifest| {
        let mut shard = routing(node);
        if manifest.config.unusable.is_some() {
            (shard["state"], shard["node"]) = ("UNASSIGNED".into(), Value::Null);
        }
        shard["shard"] = 0.into();
        shard["index"] = manifest.config.name.as_str().into();
        shard
    };
    if wants("routing_table") {
        let tables = found
            .iter()
            .map(|manifest| (manifest.config.name.clone(), json!({ "shards": { "0": [shard(manifest)] } })));
        out["routing_table"] = json!({ "indices": tables.collect::<Map<_, _>>() });
    }
    if wants("routing_nodes") {
        let shards = found.iter().map(|manifest| shard(manifest));
        let (none, shards): (Vec<Value>, Vec<Value>) = shards.partition(|shard| shard["node"].is_null());
        out["routing_nodes"] = json!({ "unassigned": none, "nodes": { id: shards } });
    }
    Ok(Json(out))
}

pub(super) async fn state(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    state_of(&node, "_all", "_all", &params).await
}

pub(super) async fn state_metrics(
    State(node): State<Node>,
    Path(metrics): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    state_of(&node, &metrics, "_all", &params).await
}

pub(super) async fn state_of_indexes(
    State(node): State<Node>,
    Path((metrics, index)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    state_of(&node, &metrics, &index, &params).await
}

/// How many fields of each type there are, and in how many indexes.
fn field_types<'a>(types: impl Iterator<Item = (usize, &'a str)>) -> Vec<Value> {
    // Fields, indexes, and the index that was seen last.
    let mut all: BTreeMap<&str, (u64, u64, usize)> = BTreeMap::new();
    for (index, kind) in types {
        let entry = all.entry(kind).or_insert((0, 0, usize::MAX));
        entry.0 += 1;
        if entry.2 != index {
            (entry.1, entry.2) = (entry.1 + 1, index);
        }
    }
    let describe = |(kind, (count, indexes, _)): (&str, (u64, u64, usize))| json!({ "name": kind, "count": count, "index_count": indexes });
    all.into_iter().map(describe).collect()
}

/// What fields of vectors have in common, for their entry among the types.
fn describe_vectors(entry: &mut Value, fields: &[&FieldMapping]) {
    let vectors: Vec<(&FieldMapping, DenseVector)> =
        fields.iter().filter_map(|field| Some((*field, DenseVector::of(field)?))).collect();
    let indexed = || vectors.iter().filter(|(_, vector)| vector.indexed);
    let count = |names: &mut dyn Iterator<Item = String>| {
        let mut all: BTreeMap<String, u64> = BTreeMap::new();
        names.for_each(|name| *all.entry(name).or_default() += 1);
        all
    };
    let ways = &mut vectors.iter().map(|(field, vector)| match field.options.get("index_options") {
        _ if !vector.indexed => "not_indexed".to_string(),
        Some(index) => index["type"].as_str().unwrap_or("hnsw").to_string(),
        None => "hnsw".to_string(),
    });
    // -1 as long as no document has told any.
    let dims = || indexed().filter_map(|(_, vector)| vector.dims);
    let or_none = |dims: Option<usize>| dims.map_or(json!(-1), |dims| json!(dims));
    entry["indexed_vector_count"] = json!(indexed().count());
    entry["indexed_vector_dim_min"] = or_none(dims().min());
    entry["indexed_vector_dim_max"] = or_none(dims().max());
    entry["vector_index_type_count"] = json!(count(ways));
    entry["vector_similarity_type_count"] =
        json!(count(&mut indexed().map(|(_, vector)| vector.similarity.name().to_string())));
    entry["vector_element_type_count"] =
        json!(count(&mut vectors.iter().map(|(_, vector)| vector.element.name().to_string())));
}

/// Where indexes have their synonyms from: how many filters or different
/// places of each sort, and in how many indexes.
fn describe_synonyms(all: &[SynonymSources]) -> Value {
    let sort = |count: usize, has: &dyn Fn(&SynonymSources) -> bool| {
        let indexes = all.iter().filter(|one| has(one)).count();
        (indexes > 0).then(|| json!({ "count": count, "index_count": indexes }))
    };
    let distinct = |names: fn(&SynonymSources) -> &BTreeSet<String>| {
        let count = all.iter().flat_map(names).collect::<BTreeSet<_>>().len();
        sort(count, &|one| !names(one).is_empty())
    };
    let sorts = [
        ("inline", sort(all.iter().map(|one| one.inline).sum(), &|one| one.inline > 0)),
        ("paths", distinct(|one| &one.paths)),
        ("sets", distinct(|one| &one.sets)),
    ];
    let sorts = sorts.into_iter().filter_map(|(name, counts)| Some((name.to_string(), counts?)));
    let several = all.iter().map(|one| one.with_several_graphs);
    json!({
        "synonyms": sorts.collect::<Map<_, _>>(),
        "multiple_synonym_graph_filters": {
            "analyzer_count": several.clone().sum::<usize>(),
            "index_count": several.filter(|analyzers| *analyzers > 0).count(),
        },
    })
}

/// `GET /_cluster/stats`.
pub(super) async fn stats(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    let (found, damaged) = node.survey("*", &Expand::EVERYTHING).await?;
    let mut all = Tally::default();
    found.iter().for_each(|manifest| all.add(&node.tally(manifest)));
    all[Count::CacheBytes] = node.cached_bytes().values().sum();
    let count = found.len();
    // Every index is one shard, stored once.
    let same = json!({ "min": 1, "max": 1, "avg": 1.0 });
    let mut shards = json!({ "total": count, "primaries": count, "replication": 0.0 });
    if count > 0 {
        shards["index"] = json!({ "shards": same, "primaries": same, "replication": { "min": 0.0, "max": 0.0, "avg": 0.0 } });
    } else {
        shards = json!({});
    }
    let leaves: Vec<(usize, &FieldMapping)> = found
        .iter()
        .enumerate()
        .flat_map(|(i, manifest)| {
            manifest.config.mapping.leaves().into_iter().map(move |leaf| (i, leaf.field))
        })
        .collect();
    let mut types = field_types(leaves.iter().map(|(i, field)| (*i, field.kind.name())));
    if let Some(entry) = types.iter_mut().find(|entry| entry["name"] == "dense_vector") {
        describe_vectors(entry, &leaves.iter().map(|(_, field)| *field).collect::<Vec<_>>());
    }
    let synonyms: Vec<SynonymSources> =
        found.iter().map(|manifest| SynonymSources::of(&manifest.config.analysis)).collect();
    let is_well = damaged.is_empty() && found.iter().all(|manifest| manifest.config.unusable.is_none());
    let mut indices = json!({
        "count": count,
        "shards": shards,
        "mappings": {
            "total_field_count": leaves.len(),
            "field_types": types,
        },
        "analysis": describe_synonyms(&synonyms),
    });
    let every = Wanted::everything().describe(&all);
    for name in ["docs", "store", "fielddata", "query_cache", "completion", "segments"] {
        indices[name] = every[name].clone();
    }
    let version = node.version();
    let mut out = json!({
        "_nodes": { "total": 1, "successful": 1, "failed": 0 },
        "cluster_name": CLUSTER_NAME,
        "cluster_uuid": node.cluster_uuid().await,
        "timestamp": now_ms(),
        "status": if is_well { "green" } else { "red" },
        "indices": indices,
        "nodes": {
            "count": {
                "total": 1, "coordinating_only": 0, "data": 1, "ingest": 1, "master": 1, "voting_only": 0,
            },
            "versions": [version],
            "os": nodes::operating_system(),
            "plugins": [],
        },
    });
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_nodes() {
        for (wanted, enough) in [
            ("1", true),
            ("2", false),
            (">=1", true),
            (">1", false),
            ("<2", true),
            ("<=0", false),
            ("ge(1)", true),
            ("lt(1)", false),
            ("gt( 0)", true),
        ] {
            assert_eq!(enough_nodes(wanted, 1).unwrap(), enough, "{wanted}");
        }
        for bad in ["", "ge(1", "=1", "-1", "many", ">"] {
            assert!(enough_nodes(bad, 1).is_err(), "{bad}");
        }
    }

    #[test]
    fn types_are_counted_by_index() {
        let types = [(0, "text"), (0, "text"), (0, "long"), (2, "text")];
        assert_eq!(
            json!(field_types(types.into_iter())),
            json!([
                { "name": "long", "count": 1, "index_count": 1 },
                { "name": "text", "count": 3, "index_count": 2 },
            ])
        );
    }

    #[test]
    fn vectors_are_counted_by_what_they_are() {
        let field = |body: Value| serde_json::from_value::<FieldMapping>(body).unwrap();
        let fields = [
            field(json!({ "type": "dense_vector", "index": false, "dims": 900, "element_type": "byte" })),
            field(json!({ "type": "dense_vector" })),
            field(json!({ "type": "text" })),
        ];
        let mut entry = json!({});
        describe_vectors(&mut entry, &fields.iter().take(1).collect::<Vec<_>>());
        assert_eq!(entry["indexed_vector_dim_max"], -1);
        describe_vectors(&mut entry, &fields.iter().collect::<Vec<_>>());
        assert_eq!(
            entry,
            json!({
                "indexed_vector_count": 1, "indexed_vector_dim_min": -1, "indexed_vector_dim_max": -1,
                "vector_index_type_count": { "hnsw": 1, "not_indexed": 1 },
                "vector_similarity_type_count": { "cosine": 1 },
                "vector_element_type_count": { "byte": 1, "float": 1 },
            })
        );
    }

    #[test]
    fn health_is_what_was_waited_for_or_not() {
        let params = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Params>()
        };
        let well = Health { active: vec![("a".into(), 1)], broken: vec![], missing: false };
        let ill = Health { active: vec![("a".into(), 1)], broken: vec!["b".into()], missing: false };
        for (wait, by_well, by_ill) in [
            (&[][..], true, true),
            (&[("wait_for_status", "green")], true, false),
            (&[("wait_for_status", "RED")], true, true),
            (&[("wait_for_active_shards", "1")], true, true),
            (&[("wait_for_active_shards", "2")], false, false),
            (&[("wait_for_active_shards", "all")], true, false),
            (&[("wait_for_nodes", "2")], false, false),
        ] {
            let waits = Waits::read(&params(wait)).unwrap();
            assert_eq!((well.has(&waits), ill.has(&waits)), (by_well, by_ill), "{wait:?}");
        }
        for bad in [("wait_for_status", "blue"), ("wait_for_active_shards", "-1"), ("timeout", "soon")] {
            assert!(Waits::read(&params(&[bad])).is_err(), "{bad:?}");
        }
        assert_eq!(Waits::read(&params(&[("timeout", "9999999d")])).unwrap().timeout, LONGEST_WAIT);
        let described = ill.describe(true, Level::Shards);
        assert_eq!(described["active_shards_percent_as_number"], 50.0);
        assert_eq!(described["indices"]["b"]["shards"]["0"]["primary_active"], false);
    }
}
