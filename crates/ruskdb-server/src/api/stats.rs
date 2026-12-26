//! `_stats`: what indexes hold, and what this node has done for them.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Expand, Manifest};
use ruskdb_search::FielddataSizes;
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::maintain::shards;
use super::options::{Params, expand, flag, strict_flag, unrecognized};
use crate::Node;
use crate::counters::{Count, Group, Tally};
use crate::units::add_readable;

/// What can be asked for, and under which name it is returned.
const METRICS: &[(&str, &str)] = &[
    ("bulk", "bulk"),
    ("completion", "completion"),
    ("dense_vector", "dense_vector"),
    ("docs", "docs"),
    ("fielddata", "fielddata"),
    ("flush", "flush"),
    ("get", "get"),
    ("indexing", "indexing"),
    (MAPPINGS, MAPPINGS),
    ("merge", "merges"),
    ("query_cache", "query_cache"),
    ("recovery", "recovery"),
    ("refresh", "refresh"),
    ("request_cache", "request_cache"),
    ("search", "search"),
    ("segments", "segments"),
    ("shard_stats", "shard_stats"),
    ("sparse_vector", "sparse_vector"),
    ("store", "store"),
    ("translog", "translog"),
    ("warmer", "warmer"),
];

/// Can be asked for, and is only told of nodes.
const MAPPINGS: &str = "mappings";

/// Parameters of every request about statistics.
const PARAMS: &[&str] = &[
    "allow_no_indices",
    "error_trace",
    "expand_wildcards",
    "filter_path",
    "forbid_closed_indices",
    "format",
    "human",
    "ignore_unavailable",
    "include_segment_file_sizes",
    "include_unloaded_segments",
    "level",
    "pretty",
    "timeout",
];

/// Which statistics, and in how much detail.
#[derive(Debug, Clone, Default)]
pub(super) struct Wanted {
    metrics: Vec<&'static str>,
    /// Patterns for the groups of searches to list.
    groups: Vec<String>,
    /// Patterns for the fields to list, of suggestions and of what is held
    /// in memory.
    fields: (Vec<String>, Vec<String>),
    file_sizes: bool,
}

impl Wanted {
    pub(super) fn everything() -> Self {
        Self { metrics: METRICS.iter().map(|(name, _)| *name).collect(), ..Self::default() }
    }

    /// Reads the names of metrics from the path of a request.
    pub(super) fn read(path: &str, names: Option<&str>) -> Result<Self> {
        let names: Vec<&str> = names.into_iter().flat_map(|names| names.split(',')).collect();
        if names.is_empty() || names == ["_all"] {
            return Ok(Self::everything());
        }
        if names.contains(&"_all") {
            let names = names.join(",");
            return Err(Error::invalid(format!(
                "request [{path}] contains _all and individual metrics [{names}]"
            )));
        }
        let mut wanted = Self::default();
        let mut unknown = Vec::new();
        for name in names {
            match METRICS.iter().find(|(known, _)| *known == name) {
                Some((known, _)) => wanted.metrics.push(known),
                None => unknown.push(name),
            }
        }
        if !unknown.is_empty() {
            let known = METRICS.iter().map(|(name, _)| *name);
            return Err(unrecognized(path, "metric", &unknown, known));
        }
        Ok(wanted)
    }

    pub(super) fn wants(&self, metric: &str) -> bool {
        self.metrics.contains(&metric)
    }

    /// Reads what is wanted of single metrics. A parameter that has nothing
    /// to do with any of them is refused.
    pub(super) fn with_details(mut self, path: &str, params: &Params, others: &[&str]) -> Result<Self> {
        let list = |name: &str| params.get(name).map(|names| names.split(',').map(str::to_string).collect());
        let mut known: Vec<&str> = PARAMS.iter().chain(others).copied().collect();
        if self.wants("search") {
            known.push("groups");
            self.groups = list("groups").unwrap_or_default();
        }
        for (metric, name) in [("completion", "completion_fields"), ("fielddata", "fielddata_fields")] {
            if self.wants(metric) {
                known.extend(["fields", name]);
            }
        }
        let fields = |own: &str| {
            let names = params.get(own).or_else(|| params.get("fields")).filter(|names| !names.is_empty());
            names.map(|names| names.split(',').map(str::to_string).collect()).unwrap_or_default()
        };
        self.fields = (fields("completion_fields"), fields("fielddata_fields"));
        self.file_sizes = strict_flag(params, "include_segment_file_sizes")?.unwrap_or(false);
        let mut unknown: Vec<&str> =
            params.keys().map(String::as_str).filter(|name| !known.contains(name)).collect();
        if unknown.is_empty() {
            return Ok(self);
        }
        unknown.sort_unstable();
        Err(unrecognized(path, "parameter", &unknown, known.iter().copied()))
    }

    /// The statistics as they are returned.
    pub(super) fn describe(&self, tally: &Tally) -> Value {
        let mut out = Map::new();
        let known = METRICS.iter().filter(|(metric, _)| *metric != MAPPINGS && self.wants(metric));
        for (metric, name) in known {
            out.insert(name.to_string(), self.metric(metric, tally));
        }
        Value::Object(out)
    }

    fn metric(&self, metric: &str, tally: &Tally) -> Value {
        let n = |count: Count| tally[count];
        let millis = |count: Count| tally.millis(count);
        match metric {
            "bulk" => json!({
                "total_operations": n(Count::Bulks),
                "total_time_in_millis": millis(Count::BulkMicros),
                "total_size_in_bytes": n(Count::BulkBytes),
                "avg_time_in_millis": millis(Count::BulkMicros) / n(Count::Bulks).max(1),
                "avg_size_in_bytes": n(Count::BulkBytes) / n(Count::Bulks).max(1),
            }),
            "docs" => json!({
                "count": n(Count::Docs),
                "deleted": n(Count::DeletedDocs),
                "total_size_in_bytes": n(Count::Bytes),
            }),
            // Only of texts whose mapping asks for it. All else is read from
            // columns in the files of the splits.
            "fielddata" => {
                let FielddataSizes { fields, evictions } = &tally.fielddata;
                let mut out =
                    json!({ "memory_size_in_bytes": tally.fielddata.bytes(), "evictions": evictions });
                add_sizes(&mut out, "memory_size_in_bytes", fields, &self.fields.1);
                out
            }
            "completion" => {
                let all = &tally.suggested_bytes;
                let mut out = json!({ "size_in_bytes": all.values().sum::<u64>() });
                add_sizes(&mut out, "size_in_bytes", all, &self.fields.0);
                out
            }
            // Vectors are compared as they are stored, and all of them: there
            // is nothing else that should be in memory.
            "dense_vector" => {
                let bytes = n(Count::DenseVectorBytes);
                json!({ "value_count": n(Count::DenseVectors), "off_heap": {
                    "total_size_bytes": bytes,
                    "total_veb_size_bytes": 0,
                    "total_vec_size_bytes": bytes,
                    "total_veq_size_bytes": 0,
                    "total_vex_size_bytes": 0,
                    "total_cenivf_size_bytes": 0,
                    "total_clivf_size_bytes": 0,
                } })
            }
            "flush" => json!({
                "total": n(Count::Flushes),
                "periodic": 0,
                "total_time_in_millis": millis(Count::FlushMicros),
            }),
            "get" => json!({
                "total": n(Count::Found) + n(Count::Missing),
                "time_in_millis": millis(Count::FoundMicros) + millis(Count::MissingMicros),
                "exists_total": n(Count::Found),
                "exists_time_in_millis": millis(Count::FoundMicros),
                "missing_total": n(Count::Missing),
                "missing_time_in_millis": millis(Count::MissingMicros),
                "current": 0,
            }),
            "indexing" => json!({
                "index_total": n(Count::Indexed),
                "index_time_in_millis": millis(Count::IndexMicros),
                "index_current": n(Count::IndexingNow),
                "index_failed": n(Count::IndexFailed),
                "index_failed_due_to_version_conflict": n(Count::VersionConflicts),
                "delete_total": n(Count::Deleted),
                "delete_time_in_millis": millis(Count::DeleteMicros),
                "delete_current": 0,
                "noop_update_total": n(Count::Noops),
                "is_throttled": false,
                "throttle_time_in_millis": 0,
                "write_load": tally.write_load(),
                "recent_write_load": tally.loads.writes,
            }),
            // Of splits. They are held back while documents arrive, but not
            // slowed down.
            "merge" => json!({
                "current": n(Count::MergesNow),
                "current_docs": n(Count::DocsMergedNow),
                "current_size_in_bytes": n(Count::BytesMergedNow),
                "total": n(Count::Merges),
                "total_time_in_millis": millis(Count::MergeMicros),
                "total_docs": n(Count::MergedDocs),
                "total_size_in_bytes": n(Count::MergedBytes),
                "total_stopped_time_in_millis": 0,
                "total_throttled_time_in_millis": 0,
                "total_auto_throttle_in_bytes": 0,
            }),
            // Only whole responses are cached, see `request_cache`.
            "query_cache" => json!({
                "memory_size_in_bytes": 0, "total_count": 0, "hit_count": 0, "miss_count": 0,
                "cache_size": 0, "cache_count": 0, "evictions": 0,
            }),
            // Any node can use the files in the bucket as they are.
            "recovery" => json!({
                "current_as_source": 0, "current_as_target": 0, "throttle_time_in_millis": 0,
            }),
            "refresh" => json!({
                "total": n(Count::Refreshes),
                "total_time_in_millis": millis(Count::RefreshMicros),
                "external_total": n(Count::Refreshes),
                "external_total_time_in_millis": millis(Count::RefreshMicros),
                "listeners": 0,
            }),
            "request_cache" => json!({
                "memory_size_in_bytes": n(Count::CacheBytes),
                "hit_count": n(Count::CacheHits),
                "miss_count": n(Count::CacheMisses),
            }),
            "search" => {
                let all = Group {
                    queries: n(Count::Queries),
                    micros: n(Count::QueryMicros),
                    failures: n(Count::QueryFailures),
                    fetches: n(Count::Fetches),
                };
                let mut out = searches(&all);
                out["open_contexts"] = 0.into();
                out["query_current"] = n(Count::QueriesNow).into();
                out["recent_search_load"] = tally.loads.searches.into();
                if !self.groups.is_empty() {
                    let is_wanted = |name: &str| {
                        self.groups.iter().any(|pattern| pattern == "_all" || matches(pattern, name))
                    };
                    let groups = tally.groups.iter().filter(|(name, _)| is_wanted(name));
                    let groups: Map<String, Value> =
                        groups.map(|(name, group)| (name.clone(), searches(group))).collect();
                    if !groups.is_empty() {
                        out["groups"] = groups.into();
                    }
                }
                out
            }
            "segments" => json!({
                "count": n(Count::Splits),
                "memory_in_bytes": 0,
                "index_writer_memory_in_bytes": 0,
                "version_map_memory_in_bytes": 0,
                "fixed_bit_set_memory_in_bytes": 0,
                "file_sizes": self.split_files(tally),
            }),
            "shard_stats" => json!({ "total_count": n(Count::Shards) }),
            "sparse_vector" => json!({ "value_count": n(Count::SparseVectors) }),
            "store" => json!({
                "size_in_bytes": n(Count::Bytes),
                "total_data_set_size_in_bytes": n(Count::Bytes),
                "reserved_in_bytes": 0,
            }),
            // There is no log: a write is in a split before it is
            // acknowledged.
            "translog" => json!({
                "operations": 0, "size_in_bytes": 0, "uncommitted_operations": 0,
                "uncommitted_size_in_bytes": 0, "earliest_last_modified_age": 0,
            }),
            "warmer" => json!({ "current": 0, "total": 0, "total_time_in_millis": 0 }),
            _ => Value::Null,
        }
    }

    /// Splits are the only kind of file.
    fn split_files(&self, tally: &Tally) -> Value {
        match tally.split_sizes {
            Some((least, most)) if self.file_sizes => {
                let (bytes, count) = (tally[Count::Bytes], tally[Count::Splits]);
                json!({ "split": {
                    "description": "Splits", "size_in_bytes": bytes, "min_size_in_bytes": least,
                    "max_size_in_bytes": most, "average_size_in_bytes": bytes / count.max(1), "count": count,
                } })
            }
            _ => json!({}),
        }
    }
}

fn searches(group: &Group) -> Value {
    json!({
        "query_total": group.queries,
        "query_time_in_millis": group.micros / 1000,
        "query_current": 0,
        "query_failure": group.failures,
        "fetch_total": group.fetches,
        // Part of the time of the queries.
        "fetch_time_in_millis": 0,
        "fetch_current": 0,
        "fetch_failure": 0,
        "scroll_total": 0,
        "scroll_time_in_millis": 0,
        "scroll_current": 0,
        "suggest_total": 0,
        "suggest_time_in_millis": 0,
        "suggest_current": 0,
    })
}

/// How far statistics are broken down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Cluster,
    Indices,
    Shards,
}

impl Level {
    pub(super) fn read(params: &Params, usual: Self) -> Result<Self> {
        match params.get("level").map(String::as_str) {
            None => Ok(usual),
            Some("cluster") => Ok(Self::Cluster),
            Some("indices") => Ok(Self::Indices),
            Some("shards") => Ok(Self::Shards),
            Some(other) => Err(Error::invalid(format!(
                "level parameter must be one of [cluster] or [indices] or [shards] but was [{other}]"
            ))),
        }
    }
}

/// Where the one shard of an index is: on whichever node is asked.
pub(super) fn routing(node: &Node) -> Value {
    json!({ "state": "STARTED", "primary": true, "node": node.identity.id, "relocating_node": null })
}

/// What there is to say about the one shard of an index besides its
/// statistics.
fn shard(node: &Node, manifest: &Manifest, mut stats: Value) -> Value {
    let last = manifest.next_seq_no.checked_sub(1).map_or(-1, |last| i64::try_from(last).unwrap_or(i64::MAX));
    stats["routing"] = routing(node);
    stats["commit"] = json!({
        "id": format!("{}/{}", manifest.uuid, manifest.version),
        "generation": manifest.version,
        "user_data": {},
        "num_docs": manifest.num_docs(),
    });
    stats["seq_no"] = json!({ "max_seq_no": last, "local_checkpoint": last, "global_checkpoint": last });
    stats["search_idle"] = false.into();
    stats["search_idle_time"] = 0.into();
    stats
}

/// Adds the sizes of the fields that were asked for, if any were.
fn add_sizes(out: &mut Value, size: &str, all: &BTreeMap<String, u64>, wanted: &[String]) {
    if wanted.is_empty() {
        return;
    }
    let is_wanted = |name: &str| wanted.iter().any(|pattern| matches(pattern, name));
    let fields = all.iter().filter(|(name, _)| is_wanted(name));
    out["fields"] =
        fields.map(|(name, bytes)| (name.clone(), json!({ size: bytes }))).collect::<Map<_, _>>().into();
}

/// `GET /{index}/_stats/{metrics}`.
async fn show(node: &Node, uri: &Uri, index: &str, metrics: Option<&str>, params: &Params) -> ApiResult {
    let wanted = Wanted::read(uri.path(), metrics)?.with_details(uri.path(), params, &[])?;
    let level = Level::read(params, Level::Indices)?;
    let usual = match strict_flag(params, "forbid_closed_indices")?.unwrap_or(true) {
        true => Expand::DOCUMENTS,
        false => Expand::INDEXES,
    };
    let unloaded = strict_flag(params, "include_unloaded_segments")?.unwrap_or(false);
    let (found, damaged) = node.survey_shards(index, &expand(params, usual)?).await?;
    let cached = if wanted.wants("request_cache") { node.cached_bytes() } else { Default::default() };
    let (mut all, held) = (Tally::default(), node.search.fielddata());
    let mut indexes = Map::new();
    for manifest in &found {
        let config = &manifest.config;
        let mut tally = node.tally(manifest, &held);
        tally[Count::CacheBytes] = cached.get(&config.name).copied().unwrap_or(0);
        if config.closed && !unloaded {
            tally[Count::Splits] = 0;
            tally.split_sizes = None;
            tally.suggested_bytes.clear();
        }
        all.add(&tally);
        if level == Level::Cluster {
            continue;
        }
        let stats = wanted.describe(&tally);
        let mut out = json!({
            "uuid": manifest.uuid,
            "health": "green",
            "status": if config.closed { "close" } else { "open" },
            "primaries": stats,
            "total": stats,
        });
        if level == Level::Shards {
            out["shards"] = json!({ "0": [shard(node, manifest, stats)] });
        }
        indexes.insert(config.name.clone(), out);
    }
    let all = if found.is_empty() { json!({}) } else { wanted.describe(&all) };
    let mut shards = shards(&found);
    if !damaged.is_empty() {
        shards["total"] = (shards["total"].as_u64().unwrap_or(0) + damaged.len() as u64).into();
        shards["failed"] = damaged.len().into();
    }
    let mut out = json!({ "_shards": shards, "_all": { "primaries": all, "total": all } });
    if level > Level::Cluster {
        out["indices"] = indexes.into();
    }
    if flag(params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

pub(super) async fn all(State(node): State<Node>, uri: Uri, Query(params): Query<Params>) -> ApiResult {
    show(&node, &uri, "_all", None, &params).await
}

pub(super) async fn all_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path(metrics): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, "_all", Some(&metrics), &params).await
}

pub(super) async fn of_index(
    State(node): State<Node>,
    uri: Uri,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, &index, None, &params).await
}

pub(super) async fn of_index_metrics(
    State(node): State<Node>,
    uri: Uri,
    Path((index, metrics)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    show(&node, &uri, &index, Some(&metrics), &params).await
}
