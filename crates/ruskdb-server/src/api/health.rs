//! `_health_report`: what is well about the cluster and what is not.
//!
//! Of the indicators clients know, those are here that have something to
//! tell. The lifecycles of indexes and of snapshots are not among them,
//! because there are none.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use futures::StreamExt;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Expand;
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::cluster::CLUSTER_NAME;
use super::options::{Params, strict_flag};
use crate::auth::Role;
use crate::{Node, machine};

/// Free bytes below which a node should be looked at. Merges write their
/// result to the disk before it goes to the bucket.
const LITTLE_SPACE: u64 = 5 << 30;
/// Free bytes below which indexing is about to fail.
const NO_SPACE: u64 = 512 << 20;

/// Indexes named at most in a sentence.
const MAX_NAMED: usize = 10;
/// Resources listed at most if a request does not say how many.
const USUAL_SIZE: usize = 1000;

/// Repositories that are looked at at once, and for how long.
const REPOSITORIES: usize = 16;
const REPOSITORY_WAIT: Duration = Duration::from_secs(10);

/// From best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Green,
    Unknown,
    Yellow,
    Red,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Unknown => "unknown",
            Self::Yellow => "yellow",
            Self::Red => "red",
        }
    }
}

struct Trouble {
    /// What cannot be done because of it.
    impact: String,
    severity: u8,
    areas: &'static [&'static str],
    cause: &'static str,
    action: &'static str,
    /// Of which kind the resources are, and their names.
    affected: (&'static str, Vec<String>),
}

struct Indicator {
    name: &'static str,
    status: Status,
    symptom: String,
    details: Value,
    trouble: Option<Trouble>,
}

impl Indicator {
    fn green(name: &'static str, symptom: &str, details: Value) -> Self {
        Self { name, status: Status::Green, symptom: symptom.into(), details, trouble: None }
    }

    fn describe(&self, verbose: bool, size: usize) -> Value {
        let mut out = json!({ "status": self.status.name(), "symptom": self.symptom });
        if verbose && !self.details.is_null() {
            out["details"] = self.details.clone();
        }
        let Some(trouble) = &self.trouble else { return out };
        let id = |what: &str| format!("ruskdb:health:{}:{what}", self.name);
        out["impacts"] = json!([{
            "id": id("impact"),
            "severity": trouble.severity,
            "description": trouble.impact,
            "impact_areas": trouble.areas,
        }]);
        if verbose && size > 0 {
            let (kind, names) = &trouble.affected;
            out["diagnosis"] = json!([{
                "id": id("diagnosis"),
                "cause": trouble.cause,
                "action": trouble.action,
                "affected_resources": { *kind: names[..names.len().min(size)] },
            }]);
        }
        out
    }
}

fn plural(count: usize, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}

/// Every index is one shard, which is there unless its manifest is damaged.
fn shards_availability(there: usize, damaged: Vec<String>) -> Indicator {
    let lost = damaged.len();
    let details = json!({
        "unassigned_primaries": lost,
        "initializing_primaries": 0,
        "creating_primaries": 0,
        "restarting_primaries": 0,
        "started_primaries": there,
        "unassigned_replicas": 0,
        "initializing_replicas": 0,
        "creating_replicas": 0,
        "restarting_replicas": 0,
        "started_replicas": 0,
    });
    let name = "shards_availability";
    if lost == 0 {
        return Indicator::green(name, "This cluster has all shards available.", details);
    }
    let mut named = damaged[..lost.min(MAX_NAMED)].join(", ");
    if lost > MAX_NAMED {
        named += ", ...";
    }
    Indicator {
        name,
        status: Status::Red,
        symptom: format!("This cluster has {}.", plural(lost, "unavailable primary shard")),
        details,
        trouble: Some(Trouble {
            impact: format!("Indexes that can be neither searched nor written to: [{named}]."),
            severity: 1,
            areas: &["ingest", "search"],
            cause: "The newest manifest of these indexes, which says what they consist of, cannot be read, or \
                    an analyzer cannot work with its synonyms sets.",
            action: "Ask [/_cluster/allocation/explain] about an index for what is wrong with it. Correct the \
                     synonyms sets and open the index again. Put a manifest back from a copy of the bucket, or \
                     delete the index and create it anew.",
            affected: ("indices", damaged),
        }),
    }
}

/// The disk is only for work in progress and for copies of what is in the
/// bucket, but without it there is no indexing.
fn disk(node: &str, disk: Option<machine::Disk>, read_only: usize) -> Indicator {
    let status = match disk.map(|disk| disk.available) {
        None => Status::Unknown,
        Some(..NO_SPACE) => Status::Red,
        Some(..LITTLE_SPACE) => Status::Yellow,
        Some(_) => Status::Green,
    };
    let is = |wanted| u8::from(status == wanted);
    let details = json!({
        "indices_with_readonly_block": read_only,
        "nodes_with_enough_disk_space": is(Status::Green),
        "nodes_with_unknown_disk_status": is(Status::Unknown),
        "nodes_over_high_watermark": is(Status::Yellow),
        "nodes_over_flood_stage_watermark": is(Status::Red),
    });
    let symptom = match status {
        Status::Green => "The cluster has enough available disk space.",
        Status::Unknown => "The operating system does not say how much disk space there is.",
        Status::Yellow => "This node is running low on disk space.",
        Status::Red => "This node has almost no disk space left.",
    };
    let trouble = matches!(status, Status::Yellow | Status::Red).then(|| Trouble {
        impact: "Once the disk is full, documents are refused and segments are not merged.".into(),
        severity: if status == Status::Red { 1 } else { 3 },
        areas: &["ingest"],
        cause: "The file system of the scratch directory is nearly full.",
        action: "Free some space, or start the node with a smaller disk cache or a scratch directory elsewhere.",
        affected: ("nodes", vec![node.to_string()]),
    });
    Indicator { name: "disk", status, symptom: symptom.into(), details, trouble }
}

/// Whether the lists of snapshots can be read. What is in the snapshots is
/// only looked at when they are restored.
async fn repository_integrity(node: &Node, role: Role) -> Result<Indicator> {
    let staleness = node.config.search.manifest_staleness;
    let known = node.repositories(staleness).await?;
    let name = "repository_integrity";
    if known.0.is_empty() {
        return Ok(Indicator::green(name, "No snapshot repositories configured.", Value::Null));
    }
    let looking = known.0.iter().map(|(name, definition)| async move {
        let reading = async { node.open_repository(name, definition)?.catalogue(staleness).await };
        match tokio::time::timeout(REPOSITORY_WAIT, reading).await {
            Ok(Ok(_)) => return None,
            Ok(Err(error)) => tracing::warn!(repository = name, %error, "repository cannot be read"),
            Err(_) => tracing::warn!(repository = name, "repository does not answer"),
        }
        Some(name.clone())
    });
    let looking: Vec<_> = looking.collect();
    let looked: Vec<Option<String>> = futures::stream::iter(looking).buffered(REPOSITORIES).collect().await;
    let mut lost: Vec<String> = looked.into_iter().flatten().collect();
    let mut details = json!({ "total_repositories": known.0.len() });
    if lost.is_empty() {
        return Ok(Indicator::green(name, "All repositories are healthy.", details));
    }
    details["unreadable_repositories"] = lost.len().into();
    let what = if lost.len() == 1 { "repository" } else { "repositories" };
    let symptom = format!("This cluster has {} snapshot {what} that cannot be read.", lost.len());
    // Who may see what they are called, see `auth`.
    if role < Role::Admin {
        lost.clear();
    }
    Ok(Indicator {
        name,
        status: Status::Yellow,
        symptom,
        details,
        trouble: Some(Trouble {
            impact: "Snapshots in these repositories can be neither made nor restored.".into(),
            severity: 2,
            areas: &["backup"],
            cause: "This node may not go to the place of the repository, does not reach it, or cannot read the \
                    list of its snapshots.",
            action: "See the log of this node for the reason. All nodes have to be started with the same \
                     folders and buckets for snapshots.",
            affected: ("snapshot_repositories", lost),
        }),
    })
}

/// Whether data streams get to their next indexes and lose their old ones, by
/// what this node found when it last looked.
async fn data_stream_lifecycle(node: &Node) -> Result<Indicator> {
    let streams = node.metastore.streams(node.config.search.manifest_staleness).await?;
    let managed = streams.iter().filter(|(_, stream)| {
        stream.lifecycle.as_ref().is_some_and(|it| it.enabled) || !stream.failures.indexes.is_empty()
    });
    let stuck: Vec<String> = node.stuck.lock().iter().cloned().collect();
    let symptom = match (managed.count(), stuck.is_empty()) {
        (0, _) => "No data stream has a lifecycle",
        (_, false) => "Some indexes of data streams could not be deleted or followed by a new one.",
        _ if !node.config.lifecycles => "This node was started without seeing to the age of data streams",
        _ => "Data streams keep to their lifecycles",
    };
    Ok(Indicator {
        name: "data_stream_lifecycle",
        status: if stuck.is_empty() { Status::Green } else { Status::Yellow },
        symptom: symptom.into(),
        details: json!({
            "stagnating_backing_indices_count": stuck.len(),
            "total_backing_indices_in_error": stuck.len(),
        }),
        trouble: (!stuck.is_empty()).then(|| Trouble {
            impact: "Old documents are kept for longer than they should be.".into(),
            severity: 3,
            areas: &["deployment_management"],
            cause: "An index may not be deleted, or its data stream has no template any more.",
            action: "See the log of this node for the reason, and what blocks the indexes have.",
            affected: ("indices", stuck),
        }),
    })
}

async fn look(node: &Node, role: Role) -> Result<Vec<Indicator>> {
    let (found, damaged) = node.survey_shards("*", &Expand::EVERYTHING).await?;
    for (index, error) in &damaged {
        tracing::warn!(index, %error, "index cannot be used");
    }
    let read_only = found
        .iter()
        .filter(|manifest| {
            manifest.config.settings.get("blocks.read_only_allow_delete") == Some(&json!("true"))
        })
        .count();
    let who = json!({ "node_id": node.identity.id, "name": node.identity.name });
    Ok(vec![
        Indicator::green(
            "master_is_stable",
            "The cluster has a stable master node",
            json!({ "current_master": who, "recent_masters": [who] }),
        ),
        repository_integrity(node, role).await?,
        disk(&node.identity.name, machine::disk(&node.config.ingest.data_dir), read_only),
        Indicator::green(
            "shards_capacity",
            "The cluster has enough room to add new shards.",
            json!({ "data": { "current_used_shards": found.len() + damaged.len() } }),
        ),
        Indicator::green("file_settings", "No file-based setting changes have occurred", Value::Null),
        data_stream_lifecycle(node).await?,
        shards_availability(found.len(), damaged.into_iter().map(|(index, _)| index).collect()),
    ])
}

async fn report(node: &Node, role: Role, feature: Option<&str>, params: &Params) -> ApiResult {
    let verbose = strict_flag(params, "verbose")?.unwrap_or(true);
    let size = match params.get("size").map(|size| (size, size.parse::<i32>())) {
        None => USUAL_SIZE,
        Some((_, Ok(size))) => usize::try_from(size).map_err(|_| {
            let reason = "Validation Failed: 1: The size parameter must be a positive integer;";
            Error::from(Problem::bad("action_request_validation_exception", reason))
        })?,
        Some((size, Err(_))) => {
            let reason = format!("Failed to parse int parameter [size] with value [{size}]");
            return Err(Error::invalid(reason).into());
        }
    };
    let mut indicators = look(node, role).await?;
    if let Some(feature) = feature {
        indicators.retain(|indicator| indicator.name == feature);
        if indicators.is_empty() {
            let reason = format!("Did not find indicator {feature}");
            return Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into());
        }
    }
    let described = indicators.iter().map(|it| (it.name.to_string(), it.describe(verbose, size)));
    let mut out = json!({ "cluster_name": CLUSTER_NAME, "indicators": described.collect::<Map<_, _>>() });
    if feature.is_none() {
        let worst = indicators.iter().map(|indicator| indicator.status).max();
        out["status"] = worst.unwrap_or(Status::Unknown).name().into();
    }
    Ok(Json(out))
}

/// `GET /_health_report`.
pub(super) async fn everything(
    State(node): State<Node>,
    role: Role,
    Query(params): Query<Params>,
) -> ApiResult {
    report(&node, role, None, &params).await
}

/// `GET /_health_report/{indicator}`.
pub(super) async fn one(
    State(node): State<Node>,
    role: Role,
    Path(feature): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    report(&node, role, Some(&feature), &params).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_disks_are_reported() {
        let of = |available| {
            let space = Some(machine::Disk { total: 1 << 40, free: 1 << 39, available });
            disk("n", space, 0)
        };
        assert_eq!(of(LITTLE_SPACE).status, Status::Green);
        assert_eq!((of(LITTLE_SPACE - 1).status, of(NO_SPACE - 1).status), (Status::Yellow, Status::Red));
        assert_eq!(disk("n", None, 0).status, Status::Unknown);
        let described = of(0).describe(true, 1);
        assert_eq!(described["diagnosis"][0]["affected_resources"], json!({ "nodes": ["n"] }));
        assert_eq!(described["details"]["nodes_over_flood_stage_watermark"], 1);
        assert!(of(LITTLE_SPACE).describe(true, 1).get("impacts").is_none());
    }

    #[test]
    fn damaged_indexes_are_named_as_far_as_wanted() {
        let damaged: Vec<String> = (0..12).map(|n| format!("i{n}")).collect();
        let ill = shards_availability(3, damaged);
        let described = ill.describe(true, 2);
        assert_eq!(described["symptom"], "This cluster has 12 unavailable primary shards.");
        assert_eq!(described["diagnosis"][0]["affected_resources"]["indices"], json!(["i0", "i1"]));
        assert!(described["impacts"][0]["description"].as_str().unwrap().contains("i9, ...]"));
        let brief = ill.describe(false, 2);
        assert!(brief.get("details").is_none() && brief.get("diagnosis").is_none(), "{brief}");
    }
}
