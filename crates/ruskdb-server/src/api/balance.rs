//! `_internal/desired_balance`: where shards should be, and where they are.
//! Any node can serve every index, so all of them are where they should be:
//! nothing is ever computed or moved, and nothing is forecast.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use ruskdb_common::Result;
use ruskdb_metastore::{Expand, Manifest};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::allocation::cluster_info;
use super::cluster::ROLES;
use super::options::{Params, only_known};
use crate::Node;
use crate::counters::Count;
use crate::units::parse_time;

const PATH: &str = "/_internal/desired_balance";

fn check(params: &Params) -> Result<()> {
    only_known(PATH, params, &["master_timeout"])?;
    let time = params.get("master_timeout").filter(|time| *time != "-1");
    time.map_or(Ok(()), |time| parse_time("master_timeout", time).map(drop))
}

/// Something that the one node there is has all of.
fn all_on_one(total: f64) -> Value {
    json!({ "total": total, "min": total, "max": total, "average": total, "std_dev": 0.0 })
}

/// Where the shard of an index is, unless no node can use it.
fn placed(node: &Node, index: &str, manifest: Option<&Manifest>) -> Value {
    let id = &node.identity.id;
    let is_there = manifest.is_some();
    let tiers = manifest
        .and_then(|manifest| manifest.config.settings.get("routing.allocation.include._tier_preference"))
        .and_then(Value::as_str)
        .map_or_else(Vec::new, |tiers| tiers.split(',').map(str::trim).collect());
    json!({ "0": {
        "current": [{
            "index": index,
            "shard_id": 0,
            "state": if is_there { "STARTED" } else { "UNASSIGNED" },
            "primary": true,
            "node": is_there.then_some(id),
            "node_is_desired": is_there,
            "relocating_node": null,
            "relocating_node_is_desired": null,
            "forecast_write_load": null,
            "forecast_shard_size_in_bytes": null,
            "tier_preference": tiers,
        }],
        "desired": {
            "node_ids": if is_there { vec![id] } else { Vec::new() },
            "total": 1,
            "unassigned": u8::from(!is_there),
            "ignored": 0,
        },
    } })
}

pub(super) async fn get(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    check(&params)?;
    let (found, damaged): (Vec<Arc<Manifest>>, _) = node.survey_shards("*", &Expand::EVERYTHING).await?;
    let all = node.tally_of(&found);
    let (shards, bytes) = (all[Count::Shards], all[Count::Bytes]);
    let there = found.iter().map(|manifest| (&manifest.config.name, Some(&**manifest)));
    let lost = damaged.iter().map(|(name, _)| (name, None));
    let table = there.chain(lost).map(|(name, manifest)| (name.clone(), placed(&node, name, manifest)));
    let tier = json!({
        "shard_count": all_on_one(shards as f64),
        "undesired_shard_allocation_count": all_on_one(0.0),
        "forecast_write_load": all_on_one(0.0),
        // As large as they are, for all that is known.
        "forecast_disk_usage": all_on_one(bytes as f64),
        "actual_disk_usage": all_on_one(bytes as f64),
    });
    let tiers = ["data", "data_cold", "data_content", "data_frozen", "data_hot", "data_warm"];
    let who = &node.identity;
    Ok(Json(json!({
        "stats": {
            "computation_active": false,
            "computation_submitted": 0,
            "computation_executed": 0,
            "computation_converged": 0,
            "computation_iterations": 0,
            "computation_converged_index": 0,
            "computed_shard_movements": 0,
            "computation_time_in_millis": 0,
            "reconciliation_time_in_millis": 0,
            "unassigned_shards": damaged.len(),
            "total_allocations": found.len(),
            "undesired_allocations": 0,
            "undesired_allocations_ratio": 0.0,
        },
        "cluster_balance_stats": {
            "shard_count": shards,
            "undesired_shard_allocation_count": 0,
            // A node that has data has that of every tier.
            "tiers": tiers.map(|name| (name.to_string(), tier.clone())).into_iter().collect::<Map<_, _>>(),
            "nodes": { &who.name: {
                "node_id": who.id,
                "roles": ROLES,
                "shard_count": shards,
                "undesired_shard_allocation_count": 0,
                "forecast_write_load": 0.0,
                "forecast_disk_usage_bytes": bytes,
                "actual_disk_usage_bytes": bytes,
            } },
        },
        "routing_table": table.collect::<Map<_, _>>(),
        "cluster_info": cluster_info(&node, &found),
    })))
}

/// Has the balance computed anew, which nothing depends on.
pub(super) async fn reset(Query(params): Query<Params>) -> ApiResult<()> {
    Ok(check(&params)?)
}
