//! `_cat`: what there is to know about indexes and this node, as tables.

mod table;

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::names::{aliases_of, matches};
use ruskdb_metastore::{Expand, Manifest, now_ms};
use ruskdb_search::Fielddata;
use serde_json::Value;

use self::table::{Cell, Column, Table, help};
use super::cluster::{CLUSTER_NAME, ROLES, health_status};
use super::nodes::is_selected;
use super::options::{Params, expand, flag, strict_flag};
use super::snapshots::{Found, find};
use super::stats::Wanted;
use super::{ApiResult, settings, shards};
use crate::auth::Role;
use crate::counters::{Count, Tally};
use crate::snapshots::Definition;
use crate::tasks::Record;
use crate::{Node, machine};

type Columns = &'static [(&'static str, &'static str, &'static str)];

/// Makes columns of (name, other names, meaning). Those whose meaning starts
/// with `+` are shown without being asked for.
fn columns(of: Columns) -> Vec<Column> {
    let column = |&(name, aliases, about): &(&str, &'static str, &'static str)| Column {
        name: name.to_string(),
        aliases,
        about: about.trim_start_matches('+'),
        usual: about.starts_with('+'),
    };
    of.iter().map(column).collect()
}

/// Columns made of statistics: name, other names, metric, member of it.
/// Members that hold bytes or milliseconds say so in their names.
const STATISTICS: &[(&str, &str, &str, &str)] = &[
    ("completion.size", "cs,completionSize", "completion", "size_in_bytes"),
    ("fielddata.memory_size", "fm,fielddataMemory", "fielddata", "memory_size_in_bytes"),
    ("fielddata.evictions", "fe,fielddataEvictions", "fielddata", "evictions"),
    ("query_cache.memory_size", "qcm,queryCacheMemory", "query_cache", "memory_size_in_bytes"),
    ("query_cache.evictions", "qce,queryCacheEvictions", "query_cache", "evictions"),
    ("request_cache.memory_size", "rcm,requestCacheMemory", "request_cache", "memory_size_in_bytes"),
    ("request_cache.hit_count", "rchc,requestCacheHitCount", "request_cache", "hit_count"),
    ("request_cache.miss_count", "rcmc,requestCacheMissCount", "request_cache", "miss_count"),
    ("flush.total", "ft,flushTotal", "flush", "total"),
    ("flush.total_time", "ftt,flushTotalTime", "flush", "total_time_in_millis"),
    ("get.current", "gc,getCurrent", "get", "current"),
    ("get.time", "gti,getTime", "get", "time_in_millis"),
    ("get.total", "gto,getTotal", "get", "total"),
    ("get.exists_time", "geti,getExistsTime", "get", "exists_time_in_millis"),
    ("get.exists_total", "geto,getExistsTotal", "get", "exists_total"),
    ("get.missing_time", "gmti,getMissingTime", "get", "missing_time_in_millis"),
    ("get.missing_total", "gmto,getMissingTotal", "get", "missing_total"),
    ("indexing.delete_current", "idc,indexingDeleteCurrent", "indexing", "delete_current"),
    ("indexing.delete_time", "idti,indexingDeleteTime", "indexing", "delete_time_in_millis"),
    ("indexing.delete_total", "idto,indexingDeleteTotal", "indexing", "delete_total"),
    ("indexing.index_current", "iic,indexingIndexCurrent", "indexing", "index_current"),
    ("indexing.index_time", "iiti,indexingIndexTime", "indexing", "index_time_in_millis"),
    ("indexing.index_total", "iito,indexingIndexTotal", "indexing", "index_total"),
    ("indexing.index_failed", "iif,indexingIndexFailed", "indexing", "index_failed"),
    (
        "indexing.index_failed_due_to_version_conflict",
        "iifvc,indexingIndexFailedDueToVersionConflict",
        "indexing",
        "index_failed_due_to_version_conflict",
    ),
    ("merges.current", "mc,mergesCurrent", "merges", "current"),
    ("merges.current_docs", "mcd,mergesCurrentDocs", "merges", "current_docs"),
    ("merges.current_size", "mcs,mergesCurrentSize", "merges", "current_size_in_bytes"),
    ("merges.total", "mt,mergesTotal", "merges", "total"),
    ("merges.total_docs", "mtd,mergesTotalDocs", "merges", "total_docs"),
    ("merges.total_size", "mts,mergesTotalSize", "merges", "total_size_in_bytes"),
    ("merges.total_time", "mtt,mergesTotalTime", "merges", "total_time_in_millis"),
    ("refresh.total", "rto,refreshTotal", "refresh", "total"),
    ("refresh.time", "rti,refreshTime", "refresh", "total_time_in_millis"),
    ("refresh.external_total", "reto,refreshExternalTotal", "refresh", "external_total"),
    ("refresh.external_time", "reti,refreshExternalTime", "refresh", "external_total_time_in_millis"),
    ("refresh.listeners", "rli,refreshListeners", "refresh", "listeners"),
    ("search.fetch_current", "sfc,searchFetchCurrent", "search", "fetch_current"),
    ("search.fetch_time", "sfti,searchFetchTime", "search", "fetch_time_in_millis"),
    ("search.fetch_total", "sfto,searchFetchTotal", "search", "fetch_total"),
    ("search.open_contexts", "so,searchOpenContexts", "search", "open_contexts"),
    ("search.query_current", "sqc,searchQueryCurrent", "search", "query_current"),
    ("search.query_time", "sqti,searchQueryTime", "search", "query_time_in_millis"),
    ("search.query_total", "sqto,searchQueryTotal", "search", "query_total"),
    ("search.scroll_current", "scc,searchScrollCurrent", "search", "scroll_current"),
    ("search.scroll_time", "scti,searchScrollTime", "search", "scroll_time_in_millis"),
    ("search.scroll_total", "scto,searchScrollTotal", "search", "scroll_total"),
    ("segments.count", "sc,segmentsCount", "segments", "count"),
    ("segments.memory", "sm,segmentsMemory", "segments", "memory_in_bytes"),
    (
        "segments.index_writer_memory",
        "siwm,segmentsIndexWriterMemory",
        "segments",
        "index_writer_memory_in_bytes",
    ),
    (
        "segments.version_map_memory",
        "svmm,segmentsVersionMapMemory",
        "segments",
        "version_map_memory_in_bytes",
    ),
    ("segments.fixed_bitset_memory", "sfbm,fixedBitsetMemory", "segments", "fixed_bit_set_memory_in_bytes"),
    ("warmer.current", "wc,warmerCurrent", "warmer", "current"),
    ("warmer.total", "wto,warmerTotal", "warmer", "total"),
    ("warmer.total_time", "wtt,warmerTotalTime", "warmer", "total_time_in_millis"),
    ("suggest.current", "suc,suggestCurrent", "search", "suggest_current"),
    ("suggest.time", "suti,suggestTime", "search", "suggest_time_in_millis"),
    ("suggest.total", "suto,suggestTotal", "search", "suggest_total"),
    ("bulk.total_operations", "bto,bulkTotalOperations", "bulk", "total_operations"),
    ("bulk.total_time", "btti,bulkTotalTime", "bulk", "total_time_in_millis"),
    ("bulk.total_size_in_bytes", "btsi,bulkTotalSizeInBytes", "bulk", "total_size_in_bytes"),
    ("bulk.avg_time", "bati,bulkAvgTime", "bulk", "avg_time_in_millis"),
    ("bulk.avg_size_in_bytes", "basi,bulkAvgSizeInBytes", "bulk", "avg_size_in_bytes"),
    ("dense_vector.value_count", "dvc,denseVectorCount", "dense_vector", "value_count"),
    ("sparse_vector.value_count", "svc,sparseVectorCount", "sparse_vector", "value_count"),
];

/// The last so many are told of indexes and shards, not of nodes.
const NOT_OF_NODES: usize = 2;

const STATISTIC: &str = "as in the statistics of the same name";

/// The columns with statistics; with `primaries` each a second time, as
/// that of the primary shards.
fn statistics_columns(primaries: bool) -> Vec<Column> {
    let column = |name: String, aliases| Column { name, aliases, about: STATISTIC, usual: false };
    let mut out = Vec::new();
    for &(name, aliases, _, _) in STATISTICS {
        out.push(column(name.to_string(), aliases));
        if primaries {
            out.push(column(format!("pri.{name}"), ""));
        }
    }
    out
}

fn statistics(stats: &Value, primaries: bool) -> impl Iterator<Item = Cell> + '_ {
    STATISTICS.iter().flat_map(move |(_, _, metric, member)| {
        let cell = match stats[metric][member].as_u64() {
            None => Cell::Empty,
            Some(n) if member.ends_with("_in_bytes") => Cell::Size(n),
            Some(n) if member.ends_with("_in_millis") => Cell::Millis(n),
            Some(n) => Cell::Number(n),
        };
        std::iter::repeat_n(cell, if primaries { 2 } else { 1 })
    })
}

/// Answers with the columns if that is what was asked for, and otherwise
/// with a table of the rows that `rows` looks up.
async fn show<F>(params: &Params, headers: &HeaderMap, columns: Vec<Column>, rows: F) -> ApiResult<Response>
where
    F: AsyncFnOnce() -> Result<Vec<Vec<Cell>>>,
{
    if strict_flag(params, "help")?.unwrap_or(false) {
        return Ok(help(&columns));
    }
    let rows = rows().await?;
    Ok(Table { columns, rows }.respond(params, headers)?)
}

const INDICES: Columns = &[
    ("health", "h", "+green, or red if its manifest is damaged"),
    ("status", "s", "+open or close"),
    ("index", "i,idx", "+its name"),
    ("uuid", "id,uuid", "+made up when it was created"),
    ("pri", "p,shards.primary,shardsPrimary", "+its shards, always 1"),
    ("rep", "r,shards.replica,shardsReplica", "+replicas it says it has; copies are up to the bucket"),
    ("docs.count", "dc,docsCount", "+its documents"),
    ("docs.deleted", "dd,docsDeleted", "+deleted documents still in splits"),
    ("creation.date", "cd", "when it was created, in milliseconds"),
    ("creation.date.string", "cds", "when it was created"),
    ("store.size", "ss,storeSize", "+size of its splits"),
    ("pri.store.size", "", "+the same: every split is stored once"),
    ("dataset.size", "", "+the same"),
    ("splits", "", "how many splits it has"),
    ("error", "", "what is wrong with its manifest"),
];

pub(super) async fn indices(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    indices_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn indices_of(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let mut all = columns(INDICES);
    all.extend(statistics_columns(true));
    let rows = async || {
        let wanted = params.get("health").map(|status| health_status(status)).transpose()?;
        // Closed ones as well: to be seen here is all they can do.
        let usual = Expand { closed: true, ..Expand::INDEXES };
        let (found, damaged) = node.survey_shards(&index, &expand(&params, usual)?).await?;
        let (cached, held) = (node.cached_bytes(), node.search.fielddata());
        let everything = Wanted::everything();
        let mut rows = Vec::new();
        for manifest in found.iter().filter(|_| wanted.is_none_or(|status| status == "green")) {
            let config = &manifest.config;
            let mut tally = node.tally(manifest, &held);
            tally[Count::CacheBytes] = cached.get(&config.name).copied().unwrap_or(0);
            // Of a closed index nothing is told that takes opening it.
            let of_open = |cell: Cell| if config.closed { Cell::Empty } else { cell };
            let size = Cell::Size(manifest.size_bytes());
            let mut row: Vec<Cell> = vec![
                "green".into(),
                if config.closed { "close" } else { "open" }.into(),
                config.name.clone().into(),
                manifest.uuid.clone().into(),
                1u64.into(),
                settings::replicas(config).into(),
                of_open(manifest.num_docs().into()),
                of_open(manifest.num_deleted().into()),
                config.created_at_ms.into(),
                settings::date_text(config.created_at_ms)?.into(),
                of_open(size.clone()),
                of_open(size.clone()),
                of_open(size),
                of_open(manifest.splits.len().into()),
                Cell::Empty,
            ];
            row.extend(statistics(&everything.describe(&tally), true).map(of_open));
            rows.push(row);
        }
        for (name, error) in damaged.iter().filter(|_| wanted.is_none_or(|status| status == "red")) {
            let mut row = vec![Cell::Empty; INDICES.len() + 2 * STATISTICS.len()];
            row[0] = "red".into();
            row[1] = "open".into();
            row[2] = name.clone().into();
            row[INDICES.len() - 1] = error.to_string().into();
            rows.push(row);
        }
        rows.sort_by(|a, b| a[2].compare(&b[2]));
        Ok(rows)
    };
    show(&params, &headers, all, rows).await
}

const SHARDS: Columns = &[
    ("index", "i,idx", "+the index"),
    ("shard", "s,sh", "+always 0: there is one"),
    ("prirep", "p,pr,primaryOrReplica", "+always p"),
    ("state", "st", "+always STARTED"),
    ("docs", "d,dc", "+its documents"),
    ("store", "sto", "+size of its splits"),
    ("dataset", "", "+the same"),
    ("ip", "", "+address of the node that answers"),
    ("id", "", "id of that node"),
    ("node", "n", "+name of that node"),
    ("unassigned.reason", "ur", "always empty"),
    ("unassigned.at", "ua", "always empty"),
    ("unassigned.for", "uf", "always empty"),
    ("unassigned.details", "ud", "always empty"),
    ("seq_no.max", "sqm,maxSeqNo", "the last sequence number"),
];

pub(super) async fn shards(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    shards_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn shards_of(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let mut all = columns(SHARDS);
    all.extend(statistics_columns(false));
    let rows = async || {
        let (found, _) = node.survey_shards(&index, &expand(&params, Expand::EVERYTHING)?).await?;
        let (everything, held) = (Wanted::everything(), node.search.fielddata());
        let row = |manifest: &std::sync::Arc<Manifest>| {
            let size = Cell::Size(manifest.size_bytes());
            let mut row: Vec<Cell> = vec![
                manifest.config.name.clone().into(),
                0u64.into(),
                "p".into(),
                "STARTED".into(),
                manifest.num_docs().into(),
                size.clone(),
                size,
                node.identity.ip().into(),
                node.identity.id.clone().into(),
                node.identity.name.clone().into(),
                Cell::Empty,
                Cell::Empty,
                Cell::Empty,
                Cell::Empty,
                manifest.next_seq_no.checked_sub(1).into(),
            ];
            row.extend(statistics(&everything.describe(&node.tally(manifest, &held)), false));
            row
        };
        Ok(found.iter().map(row).collect())
    };
    show(&params, &headers, all, rows).await
}

const SEGMENTS: Columns = &[
    ("index", "i,idx", "+the index"),
    ("shard", "s,sh", "+always 0: there is one"),
    ("prirep", "p,pr,primaryOrReplica", "+always p"),
    ("ip", "", "+address of the node that answers"),
    ("id", "", "id of that node"),
    ("segment", "seg", "+id of a split"),
    ("generation", "g,gen", "+its place in the manifest"),
    ("docs.count", "dc,docsCount", "+its documents"),
    ("docs.deleted", "dd,docsDeleted", "+those that have been deleted"),
    ("size", "si", "+its size"),
    ("size.memory", "sm,sizeMemory", "+always 0: it is read as it is needed"),
    ("committed", "ic,isCommitted", "+always true"),
    ("searchable", "is,isSearchable", "+always true"),
    ("version", "v,ver", "+always empty: it is not recorded"),
    ("compound", "ico,isCompound", "+always true: a split is one file"),
];

pub(super) async fn segments(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    segments_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn segments_of(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        // Patterns may be asked to match closed ones, whose splits are there
        // as well. To name one is to want what it cannot do.
        let usual = Expand {
            open_only: !strict_flag(&params, "allow_closed")?.unwrap_or(false),
            ..Expand::DOCUMENTS
        };
        let (found, _) = node.survey_shards(&index, &expand(&params, usual)?).await?;
        let mut rows = Vec::new();
        for manifest in &found {
            for (generation, split) in manifest.splits.iter().enumerate() {
                rows.push(vec![
                    manifest.config.name.clone().into(),
                    0u64.into(),
                    "p".into(),
                    node.identity.ip().into(),
                    node.identity.id.clone().into(),
                    split.id.clone().into(),
                    generation.into(),
                    split.num_docs.into(),
                    split.deletes.as_ref().map_or(0, |deletes| deletes.count).into(),
                    Cell::Size(split.size_bytes),
                    0u64.into(),
                    "true".into(),
                    "true".into(),
                    Cell::Empty,
                    "true".into(),
                ]);
            }
        }
        Ok(rows)
    };
    show(&params, &headers, columns(SEGMENTS), rows).await
}

fn time_of_day(millis: u64) -> Result<Cell> {
    Ok(settings::date_text(millis)?.get(11..19).into())
}

/// Seconds since 1970 and the time of day.
fn now() -> Result<[Cell; 2]> {
    let millis = now_ms();
    Ok([(millis / 1000).to_string().into(), time_of_day(millis)?])
}

fn port(node: &Node) -> Option<&str> {
    node.identity.http_address.as_deref()?.rsplit_once(':').map(|(_, port)| port)
}

/// Takes away the columns with the time, if that is asked for.
fn without_time(params: &Params, mut columns: Vec<Column>) -> Result<Vec<Column>> {
    if !strict_flag(params, "ts")?.unwrap_or(true) {
        columns.iter_mut().take(2).for_each(|column| column.usual = false);
    }
    Ok(columns)
}

const COUNT: Columns = &[
    ("epoch", "t,time", "+now, in seconds since 1970"),
    ("timestamp", "ts,hms,hhmmss", "+the time of day in UTC"),
    ("count", "dc,docs.count,docsCount", "+how many documents there are"),
];

pub(super) async fn count(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    count_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn count_of(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let scope = ruskdb_search::Scope { expression: &index, expand: expand(&params, Expand::DOCUMENTS)? };
        // Aliases may have filters.
        let count = node.search.count(scope, None).await?;
        Ok(vec![now()?.into_iter().chain([count.into()]).collect()])
    };
    show(&params, &headers, without_time(&params, columns(COUNT))?, rows).await
}

const HEALTH: Columns = &[
    ("epoch", "t,time", "+now, in seconds since 1970"),
    ("timestamp", "ts,hms,hhmmss", "+the time of day in UTC"),
    ("cluster", "cl", "+what the cluster calls itself"),
    ("status", "st", "+green, or red if a manifest is damaged"),
    ("node.total", "nt,nodeTotal", "+always 1: nodes do not know each other"),
    ("node.data", "nd,nodeData", "+the same"),
    ("shards", "t,sh,shards.total,shardsTotal", "+shards that can be searched, one for each index"),
    ("pri", "p,shards.primary,shardsPrimary", "+the same"),
    ("relo", "r,shards.relocating,shardsRelocating", "+always 0"),
    ("init", "i,shards.initializing,shardsInitializing", "+always 0"),
    ("unassign", "u,shards.unassigned,shardsUnassigned", "+shards that cannot be searched"),
    ("unassign.pri", "up,shards.unassigned.primary,shardsUnassignedPrimary", "+the same"),
    ("pending_tasks", "pt,pendingTasks", "+always 0"),
    ("max_task_wait_time", "mtwt,maxTaskWaitTime", "+always empty"),
    ("active_shards_percent", "asp,activeShardsPercent", "+how many of the shards can be searched"),
];

pub(super) async fn health(
    State(node): State<Node>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let (found, damaged) = node.survey_shards("*", &Expand::EVERYTHING).await?;
        let (active, broken) = (found.len(), damaged.len());
        let percent = 100.0 * active as f64 / (active + broken).max(1) as f64;
        let mut row: Vec<Cell> = now()?.into();
        row.extend([
            CLUSTER_NAME.into(),
            if broken == 0 { "green" } else { "red" }.into(),
            1u64.into(),
            1u64.into(),
            active.into(),
            active.into(),
            0u64.into(),
            0u64.into(),
            broken.into(),
            broken.into(),
            0u64.into(),
            "-".into(),
            format!("{:.1}%", if active + broken == 0 { 100.0 } else { percent }).into(),
        ]);
        Ok(vec![row])
    };
    show(&params, &headers, without_time(&params, columns(HEALTH))?, rows).await
}

const ALIASES: Columns = &[
    ("alias", "a", "+the alias"),
    ("index", "i,idx", "+an index it stands for"),
    ("filter", "f,fi", "+* if it lets only some documents through"),
    ("routing.index", "ri,routingIndex", "+routing of what is written through it"),
    ("routing.search", "rs,routingSearch", "+routing of searches through it"),
    ("is_write_index", "w,isWriteIndex", "+whether what is written through it goes to this index"),
];

pub(super) async fn aliases(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    aliases_called(node, Path("*".into()), params, headers).await
}

pub(super) async fn aliases_called(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let hidden = expand(&params, Expand::EVERYTHING)?.hidden;
        let (found, _) = node.survey("*", &Expand::EVERYTHING).await?;
        let all = node.metastore.aliases(node.config.search.manifest_staleness).await?;
        let mut rows = Vec::new();
        for manifest in &found {
            for (name, alias) in aliases_of(&all, manifest) {
                // Later names have the last word, as in every such list.
                let named = names.split(',').rev().find_map(|part| match part.strip_prefix('-') {
                    Some(part) => matches(part, &name).then_some(false),
                    None => (part == "_all" || matches(part, &name))
                        .then_some(!part.contains('*') || hidden || alias.is_hidden != Some(true)),
                });
                if named != Some(true) {
                    continue;
                }
                let or_dash = |text: Option<String>| Cell::from(text.unwrap_or_else(|| "-".into()));
                rows.push(vec![
                    name.into(),
                    manifest.config.name.clone().into(),
                    if alias.filter.is_some() { "*" } else { "-" }.into(),
                    or_dash(alias.index_routing),
                    or_dash(alias.search_routing),
                    or_dash(alias.is_write_index.map(|is_it| is_it.to_string())),
                ]);
            }
        }
        rows.sort_by(|a: &Vec<Cell>, b| a[0].compare(&b[0]).then_with(|| a[1].compare(&b[1])));
        Ok(rows)
    };
    show(&params, &headers, columns(ALIASES), rows).await
}

const TEMPLATES: Columns = &[
    ("name", "n", "+the template"),
    ("index_patterns", "t", "+names of indexes it is for"),
    ("order", "o,p", "+which one wins; its priority or its order"),
    ("version", "v", "+as it says"),
    ("composed_of", "c", "+component templates it is made of; empty for legacy ones"),
];

pub(super) async fn templates(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    templates_called(node, Path("*".into()), params, headers).await
}

pub(super) async fn templates_called(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if name.contains(',') {
        return Err(Error::invalid("template name may not contain ','").into());
    }
    let rows = async || {
        let all = node.templates().await?;
        let in_brackets = |names: &[String]| Cell::from(format!("[{}]", names.join(", ")));
        let as_text = |number: Option<i64>| Cell::from(number.map(|number| number.to_string()));
        let legacy = all.legacy.iter().filter(|(known, _)| matches(&name, known)).map(|(name, template)| {
            vec![
                name.clone().into(),
                in_brackets(&template.index_patterns),
                template.order.to_string().into(),
                as_text(template.version),
                "".into(),
            ]
        });
        let composable =
            all.index.iter().filter(|(known, _)| matches(&name, known)).map(|(name, template)| {
                vec![
                    name.clone().into(),
                    in_brackets(&template.index_patterns),
                    template.priority.unwrap_or(0).to_string().into(),
                    as_text(template.version),
                    in_brackets(&template.composed_of),
                ]
            });
        Ok(legacy.chain(composable).collect())
    };
    show(&params, &headers, columns(TEMPLATES), rows).await
}

const COMPONENT_TEMPLATES: Columns = &[
    ("name", "n", "+the component template"),
    ("version", "v", "+as it says"),
    ("alias_count", "a", "+how many aliases it brings"),
    ("mapping_count", "m", "+how many fields it maps, not counting those inside others"),
    ("settings_count", "s", "+how many settings it has"),
    ("metadata_count", "me", "+how many members its `_meta` has"),
    ("included_in", "i", "+index templates that are made of it"),
];

pub(super) async fn component_templates(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    component_templates_called(node, Path("*".into()), params, headers).await
}

pub(super) async fn component_templates_called(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let all = node.templates().await?;
        let called = |(known, _): &(&String, &_)| matches(&name, known);
        let row = |(name, template): (&String, &crate::templates::ComponentTemplate)| {
            let users: Vec<&str> = all
                .index
                .iter()
                .filter(|(_, index)| index.composed_of.contains(name))
                .map(|(name, _)| name.as_str())
                .collect();
            let members = |value: &Value| value.as_object().map_or(0, serde_json::Map::len);
            let content = serde_json::json!(template.template);
            vec![
                name.clone().into(),
                Cell::from(template.version.map(|version| version.to_string())),
                members(&content["aliases"]).into(),
                members(&content["mappings"]["properties"]).into(),
                members(&content["settings"]).into(),
                template.meta.as_ref().map_or(0, members).into(),
                format!("[{}]", users.join(", ")).into(),
            ]
        };
        Ok(all.component.iter().filter(called).map(row).collect())
    };
    show(&params, &headers, columns(COMPONENT_TEMPLATES), rows).await
}

fn size(bytes: Option<u64>) -> Cell {
    bytes.map_or(Cell::Empty, Cell::Size)
}

const NODES: Columns = &[
    ("id", "id,nodeId", "made up when the node started"),
    ("pid", "p", "id of its process"),
    ("ip", "i", "+its address"),
    ("port", "po", "port clients reach it at"),
    ("http_address", "http", "address and port clients reach it at"),
    ("version", "v", "version of RuskDB"),
    ("disk.total", "dt,diskTotal", "size of the disk it works on"),
    ("disk.used", "du,diskUsed", "space taken there, by whatever it is"),
    ("disk.avail", "d,da,disk,diskAvail", "space it may still take there"),
    ("disk.used_percent", "dup,diskUsedPercent", "how much of that disk is taken"),
    ("heap.percent", "hp,heapPercent", "+always empty: there is no heap of a fixed size"),
    ("ram.percent", "rp,ramPercent", "+how much of the memory of the machine is in use"),
    ("cpu", "", "+always empty: it is not measured"),
    ("load_1m", "l", "+processes that wanted to run in the last minute"),
    ("load_5m", "l", "+in the last five"),
    ("load_15m", "l", "+in the last fifteen"),
    ("uptime", "u", "how long it has been running"),
    ("node.role", "r,role,nodeRole", "+what it does: data, ingest, master"),
    ("master", "m", "+always *: no node needs another to decide"),
    ("name", "n", "+what it calls itself"),
];

pub(super) async fn nodes(
    State(node): State<Node>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let mut all = columns(NODES);
    all.extend(statistics_columns(false));
    all.truncate(all.len() - NOT_OF_NODES);
    let rows = async || {
        let who = &node.identity;
        let machine = machine::look();
        let disk = machine::disk(&node.config.ingest.data_dir);
        let id = match strict_flag(&params, "full_id")?.unwrap_or(false) {
            true => who.id.clone(),
            false => who.id.chars().take(4).collect(),
        };
        let load = |i: usize| Cell::from(machine.load.map(|load| format!("{:.2}", load[i])));
        let mut row: Vec<Cell> = vec![
            id.into(),
            u64::from(std::process::id()).into(),
            who.ip().into(),
            port(&node).into(),
            who.http_address.as_deref().into(),
            env!("CARGO_PKG_VERSION").into(),
            size(disk.map(|disk| disk.total)),
            size(disk.map(|disk| disk.used())),
            size(disk.map(|disk| disk.available)),
            disk.map(|disk| format!("{:.2}", 100.0 * disk.used() as f64 / disk.total.max(1) as f64)).into(),
            Cell::Empty,
            machine.memory.map(|memory| memory.used_percent()).into(),
            Cell::Empty,
            load(0),
            load(1),
            load(2),
            Cell::Millis(who.started.elapsed().as_millis() as u64),
            ROLES.iter().filter_map(|role| role.chars().next()).collect::<String>().into(),
            "*".into(),
            who.name.clone().into(),
        ];
        row.extend(statistics(&Wanted::everything().describe(&node.tally_all().await?), false));
        row.truncate(row.len() - NOT_OF_NODES);
        Ok(vec![row])
    };
    show(&params, &headers, all, rows).await
}

const TASKS: Columns = &[
    ("id", "", "its number at the node"),
    ("action", "ac", "+what is being done"),
    ("task_id", "ti", "+node and number"),
    ("parent_task_id", "pti", "+the task it is part of; none is"),
    ("type", "ty", "+always transport"),
    ("start_time", "start", "+when it began, in milliseconds since 1970"),
    ("timestamp", "ts,hms,hhmmss", "+the same as a time of day in UTC"),
    ("running_time_ns", "time", "how long it has been running, in nanoseconds"),
    ("running_time", "time", "+how long it has been running"),
    ("node_id", "ni", "id of the node"),
    ("ip", "i", "+address of the node"),
    ("port", "po", "its port"),
    ("node", "n", "+what the node calls itself"),
    ("version", "v", "version of RuskDB"),
    ("x_opaque_id", "x", "what the request was marked with"),
    ("description", "desc", "more about it"),
];

pub(super) async fn tasks(
    State(node): State<Node>,
    role: Role,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let row = |record: &Record| {
            let task = &record.task;
            let text = |name: &str| Cell::from(task[name].as_str());
            let started = task["start_time_in_millis"].as_u64().unwrap_or(0);
            let nanos = task["running_time_in_nanos"].as_u64().unwrap_or(0);
            let address = record.who["ip"].as_str().unwrap_or_default();
            let (ip, port) = address.rsplit_once(':').unwrap_or((address, ""));
            Ok(vec![
                task["id"].as_u64().into(),
                text("action"),
                record.id().into(),
                "-".into(),
                text("type"),
                started.into(),
                time_of_day(started)?,
                nanos.into(),
                crate::units::time_text(nanos.into()).into(),
                record.node().into(),
                ip.into(),
                Some(port).filter(|port| !port.is_empty()).into(),
                record.who["name"].as_str().into(),
                env!("CARGO_PKG_VERSION").into(),
                task["headers"]["X-Opaque-Id"].as_str().into(),
                text("description"),
            ])
        };
        super::tasks::listed(&node, role, &params, &headers).await?.iter().map(row).collect()
    };
    let mut columns = columns(TASKS);
    if let Some(description) = columns.last_mut().filter(|_| flag(&params, "detailed")) {
        description.usual = true;
    }
    show(&params, &headers, columns, rows).await
}

const MASTER: Columns = &[
    ("id", "", "+id of this node, which needs no other to decide"),
    ("host", "h", "+name of its machine"),
    ("ip", "", "+its address"),
    ("node", "n", "+what it calls itself"),
];

pub(super) async fn master(
    State(node): State<Node>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let who = &node.identity;
    let row = vec![who.id.clone().into(), who.host.clone().into(), who.ip().into(), who.name.clone().into()];
    show(&params, &headers, columns(MASTER), async || Ok(vec![row])).await
}

const ALLOCATION: Columns = &[
    ("shards", "s", "+shards this node answers for: all there are"),
    ("shards.undesired", "", "+always 0: none belongs elsewhere"),
    ("write_load.forecast", "wlf,writeLoadForecast", "+always 0: none is made"),
    ("disk.indices.forecast", "dif,diskIndicesForecast", "+the same as disk.indices: none is made"),
    ("disk.indices", "di,diskIndices", "+what they take in the bucket"),
    ("disk.used", "du,diskUsed", "+space taken on the disk of the node, by whatever it is"),
    ("disk.avail", "da,diskAvail", "+space the node may still take there"),
    ("disk.total", "dt,diskTotal", "+size of that disk"),
    ("disk.percent", "dp,diskPercent", "+how much of that is used"),
    ("host", "h", "+name of its machine"),
    ("ip", "", "+its address"),
    ("node", "n", "+what it calls itself"),
    ("node.role", "r,role,nodeRole", "+what it does: data, ingest, master"),
];

pub(super) async fn allocation(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    allocation_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn allocation_of(
    State(node): State<Node>,
    Path(nodes): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        if !is_selected(&node, &nodes) {
            return Ok(Vec::new());
        }
        let all: Tally = node.tally_all().await?;
        let who = &node.identity;
        let disk = machine::disk(&node.config.ingest.data_dir);
        Ok(vec![vec![
            all[Count::Shards].into(),
            0u64.into(),
            "0.0".to_string().into(),
            Cell::Size(all[Count::Bytes]),
            Cell::Size(all[Count::Bytes]),
            size(disk.map(|disk| disk.used())),
            size(disk.map(|disk| disk.available)),
            size(disk.map(|disk| disk.total)),
            disk.map(|disk| disk.used() * 100 / disk.total.max(1)).into(),
            who.host.clone().into(),
            who.ip().into(),
            who.name.clone().into(),
            ROLES.iter().filter_map(|role| role.chars().next()).collect::<String>().into(),
        ]])
    };
    show(&params, &headers, columns(ALLOCATION), rows).await
}

const REPOSITORIES: Columns = &[
    ("id", "id,repoId", "+what the repository is called"),
    ("type", "t,type", "+fs for a folder, s3 for a bucket"),
];

pub(super) async fn repositories(
    State(node): State<Node>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let known = node.repositories(Duration::ZERO).await?;
        let row = |(name, definition): (&String, &Definition)| {
            vec![name.clone().into(), definition.kind.clone().into()]
        };
        Ok(known.0.iter().map(row).collect())
    };
    show(&params, &headers, columns(REPOSITORIES), rows).await
}

const SNAPSHOTS: Columns = &[
    ("id", "id,snapshot", "+what the snapshot is called"),
    ("repository", "re,repo", "+where it is"),
    ("status", "s,status", "+how it is doing"),
    ("start_epoch", "ste,startEpoch", "+when it was begun, in seconds since 1970"),
    ("start_time", "sti,startTime", "+the time of day of that in UTC"),
    ("end_epoch", "ete,endEpoch", "+when it was done, in seconds since 1970"),
    ("end_time", "eti,endTime", "+the time of day of that in UTC"),
    ("duration", "dur,duration", "+how long it took"),
    ("indices", "i,indices", "+how many indexes are in it"),
    ("successful_shards", "ss", "+how many of their shards are: each has one"),
    ("failed_shards", "fs", "+how many could not be copied"),
    ("total_shards", "ts", "+how many there were to be"),
    ("reason", "r,reason", "why it failed"),
];

pub(super) async fn snapshots(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    snapshots_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn snapshots_of(
    State(node): State<Node>,
    Path(repositories): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let ignore_unavailable = strict_flag(&params, "ignore_unavailable")?.unwrap_or(false);
        let mut found = find(&node, &repositories, "_all", ignore_unavailable).await?;
        found.sort_by(|a, b| {
            let of = |one: &Found| (one.line.started_at_ms, one.line.name.clone(), one.repository.clone());
            of(a).cmp(&of(b))
        });
        let mut rows = Vec::with_capacity(found.len());
        for one in &found {
            let standing = one.standing().await?;
            let started = one.line.started_at_ms;
            let (done, failed, wanted) = one.shards().await?;
            let ended = standing.ended_at_ms;
            let seconds = |millis: u64| Cell::from((millis / 1000).to_string());
            rows.push(vec![
                one.line.name.clone().into(),
                one.repository.clone().into(),
                standing.name.into(),
                seconds(started),
                time_of_day(started)?,
                ended.map_or(Cell::Empty, seconds),
                ended.map(time_of_day).transpose()?.into(),
                Cell::Millis(ended.unwrap_or_else(now_ms).saturating_sub(started)),
                wanted.into(),
                done.into(),
                failed.into(),
                wanted.into(),
                standing.reason.into(),
            ]);
        }
        Ok(rows)
    };
    show(&params, &headers, columns(SNAPSHOTS), rows).await
}

const RECOVERY: Columns = &[
    ("index", "i,idx", "+the index"),
    ("shard", "s,sh", "+always 0: there is one"),
    ("start_time", "start", "when the index was created"),
    ("start_time_millis", "start_millis", "the same in milliseconds since 1970"),
    ("stop_time", "stop", "when it could be used: at once"),
    ("stop_time_millis", "stop_millis", "the same in milliseconds since 1970"),
    ("time", "t,ti", "+how long that took"),
    ("type", "ty", "+empty_store for a new index, or existing_store"),
    ("stage", "st", "+always done"),
    ("local_retries", "lr", "+always 0"),
    ("priority", "pr", "+always unassigned_new_primary: it was made anew"),
    ("gate", "g", "+always n/a: nothing holds it up"),
    ("blocked_for_millis", "bfm", "+likewise"),
    ("source_host", "shost", "+always n/a: nothing is copied from other nodes"),
    ("source_node", "snode", "+likewise"),
    ("target_host", "thost", "+machine of the node that answers"),
    ("target_node", "tnode", "+what that node calls itself"),
    ("repository", "rep", "+always n/a"),
    ("snapshot", "snap", "+always n/a"),
    ("files", "f", "+files that were copied before it could be used: none"),
    ("files_recovered", "fr", "+likewise"),
    ("files_percent", "fp", "+likewise"),
    ("files_total", "tf", "+likewise"),
    ("bytes", "b", "+likewise in bytes"),
    ("bytes_recovered", "br", "+likewise"),
    ("bytes_percent", "bp", "+likewise"),
    ("bytes_total", "tb", "+likewise"),
    ("translog_ops", "to", "+always 0: there is no log to repeat"),
    ("translog_ops_recovered", "tor", "+always 0"),
    ("translog_ops_percent", "top", "+always 100%"),
];

pub(super) async fn recovery(
    node: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    recovery_of(node, Path("_all".into()), params, headers).await
}

pub(super) async fn recovery_of(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let row = |(name, shard): (String, Value)| {
            let moment = |member: &str| -> Result<[Cell; 2]> {
                let millis = shard[member].as_u64().unwrap_or(0);
                Ok([settings::date_text(millis)?.into(), millis.into()])
            };
            let mut row: Vec<Cell> = vec![name.into(), 0u64.into()];
            row.extend(moment("start_time_in_millis")?);
            row.extend(moment("stop_time_in_millis")?);
            row.push(Cell::Millis(shard["total_time_in_millis"].as_u64().unwrap_or(0)));
            row.push(shard["type"].as_str().map(str::to_ascii_lowercase).into());
            row.push("done".into());
            row.push(shard["local_retries"].as_u64().into());
            row.extend(["unassigned_new_primary", "n/a", "n/a"].map(Cell::from));
            row.extend(
                ["n/a", "n/a", &node.identity.host, &node.identity.name, "n/a", "n/a"].map(Cell::from),
            );
            let (files, size) = (&shard["index"]["files"], &shard["index"]["size"]);
            for member in ["total", "recovered", "percent", "total"] {
                row.push(files[member].as_u64().map(Cell::Number).unwrap_or(files[member].as_str().into()));
            }
            for member in ["total_in_bytes", "recovered_in_bytes", "percent", "total_in_bytes"] {
                row.push(size[member].as_u64().map(Cell::Size).unwrap_or(size[member].as_str().into()));
            }
            let log = &shard["translog"];
            row.extend([log["total"].as_u64().into(), log["recovered"].as_u64().into()]);
            row.push(log["percent"].as_str().into());
            Ok(row)
        };
        shards::recoveries(&node, &index, &params).await?.into_iter().map(row).collect()
    };
    show(&params, &headers, columns(RECOVERY), rows).await
}

/// Tables of things there are none of.
const NOTHING: &[(&str, Columns)] = &[
    (
        "nodeattrs",
        &[
            ("node", "name", "+what the node calls itself"),
            ("id", "id,nodeId", "id of the node"),
            ("pid", "p", "id of its process"),
            ("host", "h", "+name of its machine"),
            ("ip", "i", "+its address"),
            ("port", "po", "its port"),
            ("attr", "attr.name", "+an attribute; nodes have none"),
            ("value", "attr.value", "+its value"),
        ],
    ),
    (
        "pending_tasks",
        &[
            ("insertOrder", "o", "+its place among changes that wait; none has to"),
            ("timeInQueue", "t", "+how long it has been waiting"),
            ("priority", "p", "+how urgent it is"),
            ("source", "s", "+where it came from"),
        ],
    ),
    (
        "plugins",
        &[
            ("id", "", "id of the node"),
            ("name", "n", "+what the node calls itself"),
            ("component", "c", "+a plugin; there are none"),
            ("version", "v", "+its version"),
            ("description", "d", "what it does"),
        ],
    ),
];

async fn nothing(what: &str, params: &Params, headers: &HeaderMap) -> ApiResult<Response> {
    let Some((_, of)) = NOTHING.iter().find(|(name, _)| *name == what) else {
        return Err(Error::internal(format!("no table [{what}]")).into());
    };
    show(params, headers, columns(of), async || Ok(Vec::new())).await
}

const FIELDDATA: Columns = &[
    ("id", "", "+id of the node"),
    ("host", "h", "+name of its machine"),
    ("ip", "", "+its address"),
    ("node", "n", "+what it calls itself"),
    ("field", "f", "+a text field whose words are in memory"),
    ("size", "s", "+how much they take"),
];

/// `GET /_cat/fielddata/{fields}`: of all indexes together.
pub(super) async fn fielddata_of(
    State(node): State<Node>,
    fields: Option<Path<String>>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let rows = async || {
        let wanted = fields.as_ref().map(|Path(fields)| fields).or_else(|| params.get("fields"));
        let is_wanted =
            |name: &str| wanted.is_none_or(|names| names.split(',').any(|pattern| matches(pattern, name)));
        let who = &node.identity;
        let of_field = |(name, bytes): (String, u64)| -> Vec<Cell> {
            let node =
                [who.id.clone().into(), who.host.clone().into(), who.ip().into(), who.name.clone().into()];
            node.into_iter().chain([name.into(), Cell::Size(bytes)]).collect()
        };
        let held = Fielddata::everywhere().fields.into_iter();
        Ok(held.filter(|(name, _)| is_wanted(name)).map(of_field).collect())
    };
    show(&params, &headers, columns(FIELDDATA), rows).await
}

pub(super) async fn node_attributes(Query(params): Query<Params>, headers: HeaderMap) -> ApiResult<Response> {
    nothing("nodeattrs", &params, &headers).await
}

pub(super) async fn pending_tasks(Query(params): Query<Params>, headers: HeaderMap) -> ApiResult<Response> {
    nothing("pending_tasks", &params, &headers).await
}

pub(super) async fn plugins(Query(params): Query<Params>, headers: HeaderMap) -> ApiResult<Response> {
    nothing("plugins", &params, &headers).await
}

/// `GET /_cat`: which tables there are.
pub(super) async fn list() -> Response {
    const TABLES: &str = "\
        /_cat/aliases\n/_cat/aliases/{alias}\n/_cat/allocation\n/_cat/allocation/{nodes}\n\
        /_cat/component_templates\n/_cat/count\n/_cat/count/{index}\n/_cat/fielddata\n/_cat/fielddata/{fields}\n/_cat/health\n\
        /_cat/indices\n/_cat/indices/{index}\n/_cat/master\n/_cat/nodeattrs\n/_cat/nodes\n\
        /_cat/pending_tasks\n/_cat/plugins\n/_cat/recovery\n/_cat/recovery/{index}\n/_cat/repositories\n\
        /_cat/segments\n/_cat/segments/{index}\n/_cat/shards\n/_cat/shards/{index}\n/_cat/snapshots\n\
        /_cat/snapshots/{repository}\n/_cat/tasks\n/_cat/templates\n/_cat/templates/{name}\n";
    ([(header::CONTENT_TYPE, "text/plain; charset=UTF-8")], TABLES).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_are_where_the_columns_look_for_them() {
        let stats = Wanted::everything().describe(&Tally::default());
        for (cell, (name, ..)) in statistics(&stats, false).zip(STATISTICS) {
            assert_ne!(cell, Cell::Empty, "{name}");
        }
        assert_eq!(statistics(&stats, true).count(), statistics_columns(true).len());
    }
}
