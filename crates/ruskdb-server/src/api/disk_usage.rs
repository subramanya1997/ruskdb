//! `_disk_usage`: what the data of indexes takes up, by field and kind.

use std::cmp::Reverse;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Expand, Manifest};
use ruskdb_search::FieldUsage;
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::options::{Params, expand, only_known, strict_flag};
use crate::Node;
use crate::units::add_readable;

const SOURCE: &str = "_source";

/// `GET /{index}/_disk_usage`: the largest fields first, by what this engine
/// keeps for them.
pub(super) async fn brief(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    let manifest = node.metastore.refresh(&index).await?;
    let usage = node.search.disk_usage(&manifest).await?;
    let describe = |sizes: &FieldUsage| {
        json!({
            "terms": sizes.terms, "postings": sizes.postings, "positions": sizes.positions,
            "columns": sizes.columns, "norms": sizes.norms, "vectors": sizes.vectors,
        })
    };
    let mut fields: Vec<(&String, &FieldUsage)> = usage.fields.iter().collect();
    fields.sort_by_key(|(_, sizes)| Reverse(sizes.total()));
    let mut all = FieldUsage::default();
    fields.iter().for_each(|(_, sizes)| all.add(sizes));
    let mut out = describe(&all);
    let one = |(name, sizes): (&String, &FieldUsage)| {
        let mut out = describe(sizes);
        out["field"] = name.as_str().into();
        out["total"] = sizes.total().into();
        out
    };
    out["fields"] = fields.into_iter().map(one).collect();
    out["splits"] = manifest.splits.len().into();
    out["docs"] = manifest.num_docs().into();
    out["total"] = usage.total.into();
    out["store"] = usage.store.into();
    Ok(Json(out))
}

/// The same under Elasticsearch's names, with the bytes of the documents
/// themselves. Numbers are looked up in lists of terms as words are, but what
/// they take up is that of points there.
fn in_kinds(sizes: &FieldUsage, points: u64, stored: u64) -> Value {
    json!({
        "total_in_bytes": sizes.total() + stored,
        "inverted_index": { "total_in_bytes": sizes.index() - points },
        "stored_fields_in_bytes": stored,
        "doc_values_in_bytes": sizes.columns,
        "points_in_bytes": points,
        "norms_in_bytes": sizes.norms,
        "term_vectors_in_bytes": 0,
        "knn_vectors_in_bytes": sizes.vectors,
        "bloom_filter_in_bytes": 0,
    })
}

/// `POST /{index}/_disk_usage?run_expensive_tasks=true`.
pub(super) async fn analyze(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let known =
        ["run_expensive_tasks", "flush", "ignore_unavailable", "allow_no_indices", "expand_wildcards"];
    only_known(&format!("/{index}/_disk_usage"), &params, &known)?;
    // All that was written is in splits already.
    strict_flag(&params, "flush")?;
    if strict_flag(&params, "run_expensive_tasks")? != Some(true) {
        return Err(Error::invalid(
            "analyzing the disk usage of an index is expensive and resource-intensive, the parameter \
             [run_expensive_tasks] must be set to [true] in order for the task to be performed.",
        )
        .into());
    }
    let usual = Expand { allow_no_indices: false, closed: true, ..Expand::INDEXES };
    let (found, damaged) = node.survey(&index, &expand(&params, usual)?).await?;
    if let Some((_, error)) = damaged.into_iter().next() {
        return Err(error.into());
    }
    let mut out = Map::new();
    for manifest in &found {
        out.insert(manifest.config.name.clone(), of_index(&node, manifest).await?);
    }
    let count = found.len();
    out.insert("_shards".into(), json!({ "total": count, "successful": count, "failed": 0 }));
    let mut out = Value::Object(out);
    add_readable(&mut out);
    Ok(Json(out))
}

async fn of_index(node: &Node, manifest: &Arc<Manifest>) -> Result<Value> {
    let usage = node.search.disk_usage(manifest).await?;
    let mut fields = usage.by_field();
    if usage.store > 0 {
        fields.entry(SOURCE).or_default();
    }
    let points = |sizes: &FieldUsage| if sizes.is_number { sizes.index() } else { 0 };
    let mut all = FieldUsage::default();
    fields.values().for_each(|sizes| all.add(sizes));
    let all = in_kinds(&all, fields.values().map(points).sum(), usage.store);
    // Ids are kept with the documents.
    let stored = |name: &str| if name == SOURCE { usage.store } else { 0 };
    let one = |(name, sizes): (&&str, &FieldUsage)| {
        (name.to_string(), in_kinds(sizes, points(sizes), stored(name)))
    };
    let fields: Map<String, Value> = fields.iter().map(one).collect();
    Ok(json!({ "store_size_in_bytes": manifest.size_bytes(), "all_fields": all, "fields": fields }))
}
