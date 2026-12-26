//! `_nodes/stats` and `_info`: what the node that answers has done, and how
//! it is doing. What it does not count it does not tell.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Manifest, now_ms};
use serde_json::{Map, Value, json};

use super::cluster::{CLUSTER_NAME, ROLES};
use super::cluster_stats::Weight;
use super::nodes::{about, in_memory};
use super::options::{Params, flag, unrecognized};
use super::stats::Wanted;
use super::{ApiResult, ingest};
use crate::auth::Role;
use crate::counters::{Count, Tally};
use crate::units::add_readable;
use crate::{Node, machine};

const METRICS: &[&str] = &[
    "allocations",
    "discovery",
    "fs",
    "http",
    "indexing_pressure",
    "indices",
    "ingest",
    "os",
    "process",
    "repositories",
    "script",
    "thread_pool",
    "transport",
];

/// What else Elasticsearch tells. It is about its insides, or is not counted
/// here.
const NOT_COUNTED: &[&str] = &["adaptive_selection", "breaker", "jvm", "script_cache"];

/// Those that `_info` has as well.
const TOTALS: &[&str] = &["http", "ingest", "script", "thread_pool"];

async fn show(
    node: &Node,
    uri: &Uri,
    list: &str,
    metrics: Option<&str>,
    of_indexes: Option<&str>,
    params: &Params,
    role: Role,
) -> ApiResult {
    let path = uri.path();
    let names: Vec<&str> = metrics.unwrap_or("_all").split(',').collect();
    let all = names.contains(&"_all");
    if all && names.len() > 1 {
        let names = names.join(",");
        let reason = format!("request [{path}] contains _all and individual metrics [{names}]");
        return Err(Error::invalid(reason).into());
    }
    if let Some(name) = names.iter().find(|name| **name != "_all" && !METRICS.contains(name)) {
        if NOT_COUNTED.contains(name) {
            let reason = format!("the metric [{name}] is not supported: nodes have nothing to tell about it");
            return Err(Error::invalid(reason).into());
        }
        let known = METRICS.iter().chain(NOT_COUNTED).copied();
        return Err(unrecognized(path, "metric", &[name], known).into());
    }
    // Who may see which repositories there are, see `auth`.
    let sees_repositories = role >= Role::Admin;
    if names.contains(&"repositories") && !sees_repositories {
        return Err(
            Error::Forbidden("only a key for administration is told about repositories".into()).into()
        );
    }
    let wants = |name: &str| all && (name != "repositories" || sees_repositories) || names.contains(&name);
    if let Some(metrics) = of_indexes.filter(|_| !wants("indices")) {
        return Err(Error::invalid(format!(
            "request [{path}] contains index metrics [{metrics}] but indices stats not requested"
        ))
        .into());
    }
    let level = params.get("level").map_or("node", String::as_str);
    if !matches!(level, "node" | "indices" | "shards") {
        return Err(Error::invalid(format!(
            "level parameter must be one of [node] or [indices] or [shards] but was [{level}]"
        ))
        .into());
    }
    let wanted = Wanted::read(path, of_indexes)?.with_details(path, params, &["types"])?;
    let mut out = json!({
        "timestamp": now_ms(),
        "name": node.identity.name,
        "transport_address": node.identity.address(),
        "host": node.identity.host,
        "ip": node.identity.address(),
        "roles": ROLES,
        "attributes": {},
    });
    if wants("indices") || wants("allocations") {
        let (found, _) = node.survey_all().await?;
        let tally = node.tally_of(&found);
        if wants("indices") {
            out["indices"] = indexes(node, &wanted, level, &found, &tally);
        }
        if wants("allocations") {
            out["allocations"] = allocations(&tally);
        }
    }
    for name in METRICS.iter().filter(|name| wants(name)) {
        let about = match *name {
            "discovery" => discovery(),
            "fs" => file_system(node),
            "indexing_pressure" => writes(node),
            "os" => operating_system(),
            "process" => process(),
            "repositories" => repositories(node).await?,
            "transport" => transport(),
            name if TOTALS.contains(&name) => total(node, name).await?,
            _ => continue,
        };
        out[*name] = about;
    }
    let mut out = about(node, list, || Ok(out))?;
    if flag(params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

/// How long this node has waited for each repository, so as not to exceed the
/// speed that it was given.
async fn repositories(node: &Node) -> Result<Value> {
    let known = node.repositories(node.config.search.manifest_staleness).await?;
    let waits = known.0.keys().map(|name| (name.clone(), node.repository_waits(name)));
    Ok(waits.collect::<Map<_, _>>().into())
}

fn indexes(node: &Node, wanted: &Wanted, level: &str, found: &[Arc<Manifest>], tally: &Tally) -> Value {
    let mappings = |out: &mut Value, some: &[Arc<Manifest>]| {
        if wanted.wants("mappings") {
            let weights = some.iter().map(|manifest| Weight::of(&manifest.config.mapping));
            let (fields, bytes) =
                weights.fold((0, 0), |(fields, bytes), one| (fields + one.fields, bytes + one.bytes));
            out["mappings"] = json!({ "total_count": fields, "total_estimated_overhead_in_bytes": bytes });
        }
    };
    let mut out = wanted.describe(tally);
    mappings(&mut out, found);
    if level != "node" {
        let held = node.search.fielddata();
        let each = found.iter().map(|manifest| {
            let mut stats = wanted.describe(&node.tally(manifest, &held));
            if level == "shards" {
                stats = json!([{ "0": stats }]);
            } else {
                mappings(&mut stats, std::slice::from_ref(manifest));
            }
            (manifest.config.name.clone(), stats)
        });
        out[level] = each.collect::<Map<_, _>>().into();
    }
    out
}

/// Every node serves every index, and nobody plans how that will change.
fn allocations(tally: &Tally) -> Value {
    json!({
        "shards": tally[Count::Shards],
        "undesired_shards": 0,
        "forecasted_ingest_load": 0.0,
        "forecasted_disk_usage_in_bytes": tally[Count::Bytes],
        "current_disk_usage_in_bytes": tally[Count::Bytes],
    })
}

/// Nodes share a bucket and send each other nothing, neither the state of the
/// cluster nor anything else. How they change what is in the bucket is not
/// counted, so nothing is said about that.
fn discovery() -> Value {
    let none = json!({ "count": 0, "uncompressed_size_in_bytes": 0, "compressed_size_in_bytes": 0 });
    json!({
        "cluster_state_queue": { "total": 0, "pending": 0, "committed": 0 },
        "published_cluster_states": { "full_states": 0, "incompatible_diffs": 0, "compatible_diffs": 0 },
        "serialized_cluster_states": { "full_states": none, "diffs": none },
    })
}

fn transport() -> Value {
    json!({
        "server_open": 0,
        "total_outbound_connections": 0,
        "rx_count": 0,
        "rx_size_in_bytes": 0,
        "tx_count": 0,
        "tx_size_in_bytes": 0,
        "inbound_handling_time_histogram": [],
        "outbound_handling_time_histogram": [],
        "actions": {},
    })
}

/// How many bytes of documents are being written, and have been. There is no
/// limit to them, so none is told and none was refused for it.
pub(super) fn writes(node: &Node) -> Value {
    let bytes = |bytes: u64| {
        json!({
            "combined_coordinating_and_primary_in_bytes": bytes,
            "coordinating_in_bytes": bytes,
            "primary_in_bytes": bytes,
            "replica_in_bytes": 0,
            "all_in_bytes": bytes,
        })
    };
    let (now, ever) = node.volume.read();
    let mut total = bytes(ever);
    for who in ["coordinating", "primary", "replica"] {
        total[format!("{who}_rejections")] = 0.into();
    }
    json!({ "memory": { "current": bytes(now), "total": total } })
}

fn operating_system() -> Value {
    let machine = machine::look();
    let mut out = json!({ "timestamp": now_ms() });
    if let Some([one, five, fifteen]) = machine.load {
        out["cpu"] = json!({ "load_average": { "1m": one, "5m": five, "15m": fifteen } });
    }
    if let Some(memory) = machine.memory {
        out["mem"] = in_memory(&memory);
    }
    out
}

fn process() -> Value {
    let process = machine::process();
    let mut out = json!({ "timestamp": now_ms() });
    if let Some(open) = process.open_files {
        out["open_file_descriptors"] = open.into();
    }
    if let Some(most) = process.most_files {
        out["max_file_descriptors"] = most.into();
    }
    if let Some(millis) = process.cpu_millis {
        out["cpu"] = json!({ "total_in_millis": millis });
    }
    if let Some(bytes) = process.virtual_bytes {
        out["mem"] = json!({ "total_virtual_in_bytes": bytes });
    }
    out
}

fn file_system(node: &Node) -> Value {
    let mut out = json!({ "timestamp": now_ms() });
    let dir = &node.config.ingest.data_dir;
    if let Some(space) = space(node) {
        out["data"] = json!([space]);
        out["data"][0]["path"] = dir.display().to_string().into();
        out["total"] = space;
    }
    out
}

/// Of the file system that has the scratch files.
pub(super) fn space(node: &Node) -> Option<Value> {
    let disk = machine::disk(&node.config.ingest.data_dir)?;
    Some(json!({
        "total_in_bytes": disk.total,
        "free_in_bytes": disk.free,
        "available_in_bytes": disk.available,
    }))
}

async fn total(node: &Node, name: &str) -> Result<Value> {
    Ok(match name {
        "http" => {
            let (open, opened) = node.connections.read();
            json!({ "current_open": open, "total_opened": opened })
        }
        "ingest" => ingest::statistics(node).await?,
        // Nothing keeps scripts from being compiled.
        "script" => {
            let (compilations, evictions) = ruskdb_script::compilations();
            json!({
                "compilations": compilations,
                "cache_evictions": evictions,
                "compilation_limit_triggered": 0,
            })
        }
        // Searches wait for their turn, however many there are.
        "thread_pool" => {
            let load = node.search.load();
            json!({ "search": {
                "threads": load.most,
                "queue": load.waiting,
                "active": load.active,
                "rejected": 0,
            } })
        }
        _ => Value::Null,
    })
}

/// `GET /_info/{targets}`: some of the statistics, added up over all nodes.
/// Each node only knows what it has done itself.
pub(super) async fn totals(
    State(node): State<Node>,
    uri: Uri,
    Path(targets): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let path = uri.path();
    let names: Vec<&str> = targets.split(',').collect();
    let all = names.contains(&"_all");
    if names.len() > 1 && all {
        return Err(Error::invalid(format!(
            "request [{path}] contains _all and individual target [{targets}]"
        ))
        .into());
    }
    if let Some(name) = names.iter().find(|name| **name != "_all" && !TOTALS.contains(name)) {
        let known = ["_all"].into_iter().chain(TOTALS.iter().copied());
        return Err(unrecognized(path, "target", &[name], known).into());
    }
    let mut out = json!({ "cluster_name": CLUSTER_NAME });
    for name in TOTALS.iter().filter(|name| all || names.contains(name)) {
        out[*name] = total(&node, name).await?;
    }
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

pub(super) async fn all(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, "_all", None, None, &params, role).await
}

pub(super) async fn metrics(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Path(metrics): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, "_all", Some(&metrics), None, &params, role).await
}

pub(super) async fn index_metrics(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Path((metrics, of_indexes)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, "_all", Some(&metrics), Some(&of_indexes), &params, role).await
}

pub(super) async fn of(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Path(list): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, &list, None, None, &params, role).await
}

pub(super) async fn metrics_of(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Path((list, metrics)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, &list, Some(&metrics), None, &params, role).await
}

pub(super) async fn index_metrics_of(
    State(node): State<Node>,
    role: Role,
    uri: Uri,
    Path((list, metrics, of_indexes)): Path<(String, String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, &list, Some(&metrics), Some(&of_indexes), &params, role).await
}
