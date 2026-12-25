//! `/` and `_nodes`: about the node that answers. It knows of no others.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Expand, now_ms};
use serde_json::{Map, Value, json};

use super::cluster::{CLUSTER_NAME, ROLES};
use super::ingest;
use super::options::{Params, flag, unrecognized};
use super::settings::nest;
use super::stats::Wanted;
use super::{ApiResult, MAX_BODY_BYTES};
use crate::auth::Known;
use crate::units::add_readable;
use crate::{Node, machine};

/// The version of Elasticsearch whose interface this one follows.
const COMPATIBLE_VERSION: &str = "9.0.0";

impl Node {
    /// The version clients are told.
    pub(super) fn version(&self) -> &'static str {
        if self.config.es_compatible_info { COMPATIBLE_VERSION } else { env!("CARGO_PKG_VERSION") }
    }
}

/// `GET /`. Clients look here for what they are talking to.
pub(super) async fn info(State(node): State<Node>, Known(known): Known) -> Json<Value> {
    let posing = node.config.es_compatible_info;
    let mut out = json!({
        "auth_required": node.auth.is_some(),
        "name": node.identity.name,
        "cluster_name": CLUSTER_NAME,
        "version": {
            "number": node.version(),
            "compatible_version": COMPATIBLE_VERSION,
            "build_flavor": if posing { "default" } else { "ruskdb" },
            "build_type": "unknown",
            "build_hash": "unknown",
            "build_snapshot": false,
        },
        "tagline": if posing { "You Know, for Search" } else { "Search on object storage" },
    });
    if posing {
        out["version"]["ruskdb"] = env!("CARGO_PKG_VERSION").into();
    }
    if known {
        out["cluster_uuid"] = node.cluster_uuid().await.into();
    }
    Json(out)
}

/// Settings of the node itself, given when it was started.
pub(super) fn own_settings(node: &Node) -> impl Iterator<Item = (String, String)> {
    let own = [("cluster.name", CLUSTER_NAME.to_string()), ("node.name", node.identity.name.clone())];
    own.into_iter().map(|(name, value)| (name.to_string(), value))
}

/// Who a node is, in as few words as other answers have for it.
pub(super) fn outline(node: &Node) -> Value {
    let who = &node.identity;
    json!({
        "name": who.name,
        "ephemeral_id": who.id,
        "transport_address": who.address(),
        "attributes": {},
        "roles": ROLES,
        "version": node.version(),
    })
}

/// Memory and load, where the operating system tells.
pub(super) fn operating_system() -> Value {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let machine = machine::look();
    let mut out = json!({
        "available_processors": cores,
        "allocated_processors": cores,
        "names": [{ "name": std::env::consts::OS, "count": 1 }],
        "architectures": [{ "arch": std::env::consts::ARCH, "count": 1 }],
    });
    if let Some(memory) = machine.memory {
        out["mem"] = in_memory(&memory);
    }
    out
}

fn in_memory(memory: &machine::Memory) -> Value {
    json!({
        "total_in_bytes": memory.total,
        "free_in_bytes": memory.free,
        "used_in_bytes": memory.total.saturating_sub(memory.free),
        "free_percent": 100 - memory.used_percent(),
        "used_percent": memory.used_percent(),
    })
}

/// Whether a list of nodes has this one in it.
pub(super) fn is_selected(node: &Node, list: &str) -> bool {
    let who = &node.identity;
    has_node(list, &[&who.id, &who.name, &who.host, who.ip(), "_local"])
}

/// Whether a list of nodes has one in it that goes by any of these names.
/// Later entries have the last word, as in `_all,master:false`.
pub(super) fn has_node(list: &str, names: &[&str]) -> bool {
    let mut selected = false;
    for entry in list.split(',').map(str::trim) {
        if let Some((what, value)) = entry.split_once(':') {
            let has = match what {
                "coordinating_only" | "voting_only" => value == "false",
                _ if ROLES.contains(&what) => value == "true",
                _ => false,
            };
            match (has, value) {
                (true, _) => selected = true,
                // `master:false` takes away who is one.
                (false, "false") => selected = false,
                _ => {}
            }
            continue;
        }
        selected |= matches!(entry, "" | "_all" | "_master") || names.iter().any(|name| matches(entry, name));
    }
    selected
}

/// An answer that says something about every node that was asked for.
fn about(node: &Node, list: &str, describe: impl FnOnce() -> Result<Value>) -> Result<Value> {
    let mut nodes = Map::new();
    if is_selected(node, list) {
        nodes.insert(node.identity.id.clone(), describe()?);
    }
    Ok(json!({
        "_nodes": { "total": nodes.len(), "successful": nodes.len(), "failed": 0 },
        "cluster_name": CLUSTER_NAME,
        "nodes": nodes,
    }))
}

/// Parts of what there is to know about a node. For those with `false` there
/// is nothing here to tell.
const PARTS: &[(&str, bool)] = &[
    ("aggregations", true),
    ("http", true),
    ("indices", false),
    ("ingest", true),
    ("jvm", false),
    ("os", true),
    ("plugins", true),
    ("process", true),
    ("settings", true),
    ("thread_pool", true),
    ("transport", false),
];

/// Those of Elasticsearch's modules whose work is done here too. Clients look
/// for some of them.
const MODULES: &[&str] =
    &["aggregations", "analysis-common", "lang-expression", "lang-mustache", "lang-painless", "reindex"];

fn describe(node: &Node, parts: &str, params: &Params) -> Value {
    let who = &node.identity;
    let wants = |part: &str| parts.split(',').any(|wanted| wanted == "_all" || wanted == part);
    let mut out = json!({
        "name": who.name,
        "transport_address": who.address(),
        "host": who.host,
        "ip": who.ip(),
        "version": node.version(),
        "build_flavor": "ruskdb",
        "build_type": "unknown",
        "build_hash": "unknown",
        "roles": ROLES,
        "attributes": {},
    });
    if wants("settings") {
        let settings = own_settings(node).map(|(name, value)| (name, value.into())).collect();
        out["settings"] =
            if flag(params, "flat_settings") { Value::Object(settings) } else { nest(settings) };
    }
    if wants("os") {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        out["os"] = json!({
            "name": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "available_processors": cores,
            "allocated_processors": cores,
        });
    }
    if wants("process") {
        out["process"] = json!({ "id": std::process::id(), "mlockall": false });
    }
    if wants("thread_pool") {
        out["thread_pool"] = json!({
            "search": { "type": "fixed", "size": node.config.search.search_threads },
            "write": { "type": "fixed", "size": node.config.ingest.writer_threads },
        });
    }
    if wants("http") {
        out["http"] = json!({ "max_content_length_in_bytes": MAX_BODY_BYTES });
        if let Some(address) = &who.http_address {
            out["http"]["bound_address"] = json!([address]);
            out["http"]["publish_address"] = address.as_str().into();
        }
    }
    if wants("ingest") {
        let processors: Vec<Value> = ruskdb_pipeline::names().map(|name| json!({ "type": name })).collect();
        out["ingest"] = json!({ "processors": processors });
    }
    if wants("aggregations") {
        let kinds = ruskdb_search::aggregations();
        out["aggregations"] = kinds.map(|(kind, types)| (kind, json!({ "types": types }))).collect();
    }
    if wants("plugins") {
        out["plugins"] = json!([]);
        let module = |name: &&str| json!({ "name": name, "version": node.version() });
        out["modules"] = MODULES.iter().map(module).collect();
    }
    if wants("_all") {
        out["total_indexing_buffer_in_bytes"] = node.config.ingest.writer_memory_bytes.into();
    }
    out
}

fn show(node: &Node, list: &str, parts: &str, params: &Params) -> ApiResult {
    let mut out = about(node, list, || Ok(describe(node, parts, params)))?;
    if flag(params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

pub(super) async fn all(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    show(&node, "_all", "_all", &params)
}

/// `GET /_nodes/{nodes or parts}`.
pub(super) async fn some(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    if matches!(names.as_str(), "hot_threads" | "hotthreads" | "usage") {
        return Err(Error::invalid(format!("[_nodes/{names}] is not supported yet")).into());
    }
    if names.split(',').all(|name| name == "_all" || PARTS.iter().any(|(part, _)| *part == name)) {
        return show(&node, "_all", &names, &params);
    }
    show(&node, &names, "_all", &params)
}

pub(super) async fn some_parts(
    State(node): State<Node>,
    Path((names, parts)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &names, &parts, &params)
}

/// Statistics besides those of indexes and the operating system that
/// Elasticsearch has. They are about its insides, or are not counted here.
const NOT_COUNTED: &[&str] = &[
    "adaptive_selection",
    "allocations",
    "breaker",
    "discovery",
    "http",
    "indexing_pressure",
    "jvm",
    "process",
    "repositories",
    "script",
    "script_cache",
    "thread_pool",
    "transport",
];

async fn show_stats(
    node: &Node,
    uri: &Uri,
    list: &str,
    metrics: Option<&str>,
    of_indexes: Option<&str>,
    params: &Params,
) -> ApiResult {
    let path = uri.path();
    let names: Vec<&str> = metrics.unwrap_or("_all").split(',').collect();
    let all = names.contains(&"_all");
    if all && names.len() > 1 {
        let names = names.join(",");
        let reason = format!("request [{path}] contains _all and individual metrics [{names}]");
        return Err(Error::invalid(reason).into());
    }
    if let Some(name) =
        names.iter().find(|name| !matches!(**name, "_all" | "fs" | "indices" | "ingest" | "os"))
    {
        if NOT_COUNTED.contains(name) {
            let reason = format!("the metric [{name}] is not supported: nodes have nothing to tell about it");
            return Err(Error::invalid(reason).into());
        }
        let known = ["fs", "indices", "ingest", "os"].into_iter().chain(NOT_COUNTED.iter().copied());
        return Err(unrecognized(path, "metric", &[name], known).into());
    }
    let indices = all || names.contains(&"indices");
    if let Some(metrics) = of_indexes.filter(|_| !indices) {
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
    if indices {
        let mut described = wanted.describe(&node.tally_all().await?);
        if level != "node" {
            let (found, _) = node.survey("*", &Expand::EVERYTHING).await?;
            let each = found.iter().map(|manifest| {
                let stats = wanted.describe(&node.tally(manifest));
                let stats = if level == "shards" { json!([{ "0": stats }]) } else { stats };
                (manifest.config.name.clone(), stats)
            });
            described[level] = each.collect::<Map<_, _>>().into();
        }
        out["indices"] = described;
    }
    if all || names.contains(&"ingest") {
        out["ingest"] = ingest::statistics(node).await?;
    }
    if all || names.contains(&"os") {
        let machine = machine::look();
        out["os"] = json!({ "timestamp": now_ms() });
        if let Some([one, five, fifteen]) = machine.load {
            out["os"]["cpu"] = json!({ "load_average": { "1m": one, "5m": five, "15m": fifteen } });
        }
        if let Some(memory) = machine.memory {
            out["os"]["mem"] = in_memory(&memory);
        }
    }
    if all || names.contains(&"fs") {
        out["fs"] = json!({ "timestamp": now_ms() });
        let dir = &node.config.ingest.data_dir;
        if let Some(disk) = machine::disk(dir) {
            let space = json!({
                "total_in_bytes": disk.total,
                "free_in_bytes": disk.free,
                "available_in_bytes": disk.available,
            });
            out["fs"]["data"] = json!([space]);
            out["fs"]["data"][0]["path"] = dir.display().to_string().into();
            out["fs"]["total"] = space;
        }
    }
    let mut out = about(node, list, || Ok(out))?;
    if flag(params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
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
    if names.len() > 1 && names.contains(&"_all") {
        return Err(Error::invalid(format!(
            "request [{path}] contains _all and individual target [{targets}]"
        ))
        .into());
    }
    if let Some(name) = names.iter().find(|name| !matches!(**name, "_all" | "ingest")) {
        let uncounted = ["http", "script", "thread_pool"];
        if uncounted.contains(name) {
            let reason = format!("the target [{name}] is not supported: nodes have nothing to tell about it");
            return Err(Error::invalid(reason).into());
        }
        let known = ["_all", "ingest"].into_iter().chain(uncounted);
        return Err(unrecognized(path, "target", &[name], known).into());
    }
    let mut out = json!({ "cluster_name": CLUSTER_NAME, "ingest": ingest::statistics(&node).await? });
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

pub(super) async fn stats(State(node): State<Node>, uri: Uri, Query(params): Query<Params>) -> ApiResult {
    show_stats(&node, &uri, "_all", None, None, &params).await
}

pub(super) async fn stats_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path(metrics): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_stats(&node, &uri, "_all", Some(&metrics), None, &params).await
}

pub(super) async fn stats_index_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path((metrics, of_indexes)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_stats(&node, &uri, "_all", Some(&metrics), Some(&of_indexes), &params).await
}

pub(super) async fn stats_of(
    State(node): State<Node>,
    uri: Uri,
    Path(list): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_stats(&node, &uri, &list, None, None, &params).await
}

pub(super) async fn stats_of_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path((list, metrics)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_stats(&node, &uri, &list, Some(&metrics), None, &params).await
}

pub(super) async fn stats_of_index_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path((list, metrics, of_indexes)): Path<(String, String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_stats(&node, &uri, &list, Some(&metrics), Some(&of_indexes), &params).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeConfig;

    #[tokio::test]
    async fn lists_of_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(NodeConfig::in_memory(dir.path())).unwrap();
        for all in
            ["_all", "_local", "_master", "rusk*", "data:true", "x,ruskdb", "master:true", &node.identity.id]
        {
            assert!(is_selected(&node, all), "{all}");
        }
        for none in ["x", "_all,master:false", "ingest:false", "coordinating_only:true", "rack:1"] {
            assert!(!is_selected(&node, none), "{none}");
        }
    }
}
