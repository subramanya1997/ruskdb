//! `/` and `_nodes`: about the node that answers. It knows of no others.

use axum::Json;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::names::matches;
use serde_json::{Map, Value, json};

use super::cluster::{CLUSTER_NAME, ROLES};
use super::options::{Params, flag};
use super::settings::nest;
use super::{ApiResult, MAX_BODY_BYTES};
use crate::auth::Known;
use crate::units::{add_readable, size_text};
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

pub(super) fn in_memory(memory: &machine::Memory) -> Value {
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
pub(super) fn about(node: &Node, list: &str, describe: impl FnOnce() -> Result<Value>) -> Result<Value> {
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
    ("indices", true),
    ("ingest", true),
    ("jvm", false),
    ("os", true),
    ("plugins", true),
    ("process", true),
    ("settings", true),
    ("thread_pool", true),
    ("transport", true),
];

/// Those of Elasticsearch's modules whose work is done here too. Clients look
/// for some of them.
const MODULES: &[&str] = &[
    "aggregations",
    "analysis-common",
    "lang-expression",
    "lang-mustache",
    "lang-painless",
    "reindex",
    "repository-s3",
];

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
    if wants("indices") {
        // Clients know the number by this name, and the text by the other.
        let bytes = node.config.ingest.writer_memory_bytes;
        out["total_indexing_buffer"] = bytes.into();
        if flag(params, "human") {
            out["total_indexing_buffer_in_bytes"] = size_text(bytes as u64).into();
        }
    }
    // Nodes do not talk to each other.
    if wants("transport") {
        out["transport"] = json!({ "profiles": {} });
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
