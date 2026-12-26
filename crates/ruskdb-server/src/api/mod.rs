//! The REST API: an Elasticsearch-compatible subset plus a few `/_ruskdb`
//! endpoints for operations and benchmarking.

mod aliases;
mod allocation;
mod analyze;
mod asked;
mod asked_of;
mod balance;
mod bulk;
mod by_query;
mod cat;
mod cluster;
mod cluster_stats;
mod conditions;
mod contexts;
mod data_streams;
mod desired_nodes;
mod disk_usage;
mod documents;
mod error;
mod field_caps;
mod health;
mod index;
mod ingest;
mod keys;
mod knn_search;
mod lifecycle;
mod log_streams;
mod maintain;
mod manage;
mod msearch;
mod node_stats;
mod nodes;
mod options;
mod queries;
mod rank_eval;
mod resize;
mod resolve;
mod rollover;
mod scripts;
mod search;
mod search_templates;
pub(crate) mod setting_rules;
pub(crate) mod settings;
mod shape;
mod shards;
mod simulate;
mod snapshots;
mod stats;
mod stream_options;
mod synonyms;
mod tasks;
mod templates;
mod tree;
mod update_body;
mod vectors;
mod written;

use axum::extract::{DefaultBodyLimit, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures::FutureExt;
use ruskdb_common::{Error, Result};
use serde_json::{Value, json};

pub(crate) use conditions::{EMPTY_ID, Operation, Versioning, check_id, check_pipeline, validation_failed};
pub(crate) use error::describe;
pub use error::{ApiError, classify};
pub(crate) use settings::replicas;
pub(crate) use tasks::who;

use crate::Node;

pub(crate) type ApiResult<T = Json<Value>> = std::result::Result<T, ApiError>;

/// Largest request body accepted, sized for bulk ingest.
const MAX_BODY_BYTES: usize = 512 << 20;

pub fn router(node: Node) -> Router {
    Router::new()
        .route("/", get(nodes::info))
        .merge(about_the_cluster())
        .merge(tables())
        .route("/_analyze", get(analyze::analyze).post(analyze::analyze))
        .route("/_bulk", post(bulk::bulk).put(bulk::bulk))
        .route("/_mget", get(documents::mget_all).post(documents::mget_all))
        .route("/_search", get(search::search_all).post(search::search_all))
        .route("/_search/scroll", get(contexts::scroll).post(contexts::scroll).delete(contexts::clear_scroll))
        .route(
            "/_search/scroll/{id}",
            get(contexts::scroll_by_path)
                .post(contexts::scroll_by_path)
                .delete(contexts::clear_scroll_by_path),
        )
        .route("/_pit", post(contexts::open_without_index).delete(contexts::close))
        .route("/{index}/_pit", post(contexts::open))
        .route("/_count", get(search::count_all).post(search::count_all))
        .route("/_msearch", get(msearch::msearch_all).post(msearch::msearch_all))
        .route("/{index}/_msearch", get(msearch::msearch).post(msearch::msearch))
        .route("/_ruskdb/stats", get(storage_stats))
        .route("/_ruskdb/cache/clear", post(clear_caches))
        .route("/_ruskdb/cache/warm", post(warm_caches))
        .route("/_ruskdb/keys", get(keys::list_keys).post(keys::create_key))
        .route("/_ruskdb/keys/{id}", axum::routing::delete(keys::delete_key))
        .route("/_ui", get(ui))
        .route("/{index}/_suggest", get(keys::suggest).post(keys::suggest))
        .route("/{index}/_disk_usage", get(disk_usage::brief).post(disk_usage::analyze))
        .route("/{index}", get(index::get_index).put(index::create_index).delete(index::delete_index))
        .route("/{index}/_analyze", get(analyze::analyze_in).post(analyze::analyze_in))
        .route("/{index}/_bulk", post(bulk::bulk_into).put(bulk::bulk_into))
        .route("/{index}/_doc", post(documents::index))
        .route(
            "/{index}/_doc/{id}",
            get(documents::get)
                .post(documents::index_with_id)
                .put(documents::index_with_id)
                .delete(documents::delete),
        )
        .route("/{index}/_create/{id}", post(documents::create).put(documents::create))
        .route("/{index}/_update/{id}", post(documents::update))
        .route("/{index}/_source/{id}", get(documents::get_source))
        .route("/{index}/_mget", get(documents::mget).post(documents::mget))
        .route("/{index}/_search", get(search::search).post(search::search))
        .route("/{index}/_knn_search", get(knn_search::knn_search).post(knn_search::knn_search))
        .route("/_field_caps", get(field_caps::of_all).post(field_caps::of_all))
        .route("/{index}/_field_caps", get(field_caps::of).post(field_caps::of))
        .route("/_validate/query", get(queries::validate_all).post(queries::validate_all))
        .route("/{index}/_validate/query", get(queries::validate).post(queries::validate))
        .route("/{index}/_explain/{id}", get(queries::explain).post(queries::explain))
        .route("/{index}/_count", get(search::count).post(search::count))
        .route("/{index}/_termvectors", get(vectors::of_given).post(vectors::of_given))
        .route("/{index}/_termvectors/{id}", get(vectors::of).post(vectors::of))
        .route("/_mtermvectors", get(vectors::of_several).post(vectors::of_several))
        .route("/{index}/_mtermvectors", get(vectors::of_several_in).post(vectors::of_several_in))
        .route("/_rank_eval", get(rank_eval::evaluate_all).post(rank_eval::evaluate_all))
        .route("/{index}/_rank_eval", get(rank_eval::evaluate).post(rank_eval::evaluate))
        .route("/_render/template", get(search_templates::render).post(search_templates::render))
        .route(
            "/_render/template/{id}",
            get(search_templates::render_named).post(search_templates::render_named),
        )
        .route("/_search/template", get(search_templates::search_all).post(search_templates::search_all))
        .route("/{index}/_search/template", get(search_templates::search).post(search_templates::search))
        .route("/_msearch/template", get(msearch::templates_all).post(msearch::templates_all))
        .route("/{index}/_msearch/template", get(msearch::templates).post(msearch::templates))
        .route("/{index}/_delete_by_query", post(by_query::delete))
        .route("/{index}/_update_by_query", post(by_query::update))
        .route("/_reindex", post(by_query::copy).get(tasks::list_copying))
        .route("/_reindex/{id}", get(tasks::get_copying))
        .route("/_reindex/{id}/_cancel", post(tasks::cancel_copying))
        .route("/_reindex/{id}/_rethrottle", post(tasks::rethrottle))
        .route("/_delete_by_query/{id}/_rethrottle", post(tasks::rethrottle))
        .route("/_update_by_query/{id}/_rethrottle", post(tasks::rethrottle))
        .route("/_stats", get(stats::all))
        .route("/_stats/{metrics}", get(stats::all_metrics))
        .route("/{index}/_stats", get(stats::of_index))
        .route("/{index}/_stats/{metrics}", get(stats::of_index_metrics))
        .route("/_segments", get(shards::segments_all))
        .route("/{index}/_segments", get(shards::segments))
        .route("/_recovery", get(shards::recovery_all))
        .route("/{index}/_recovery", get(shards::recovery))
        .route("/_shard_stores", get(shards::shard_stores_all))
        .route("/{index}/_shard_stores", get(shards::shard_stores))
        .route("/_mapping", get(index::get_mapping_all))
        .route(
            "/{index}/_mapping",
            get(index::get_mapping).put(manage::put_mapping).post(manage::put_mapping),
        )
        .route("/_mapping/field/{fields}", get(resolve::field_mapping_all))
        .route("/{index}/_mapping/field/{fields}", get(resolve::field_mapping))
        .route("/_settings", get(index::get_settings_all).put(manage::put_settings_all))
        .route("/_settings/{names}", get(index::get_some_settings_all))
        .route("/{index}/_settings", get(index::get_settings).put(manage::put_settings))
        .route("/{index}/_settings/{names}", get(index::get_some_settings))
        .route("/{index}/_open", post(manage::open))
        .route("/{index}/_close", post(manage::close))
        .route("/{index}/_block/{block}", put(manage::add_block).delete(manage::remove_block))
        .route("/{index}/_clone/{target}", post(resize::clone).put(resize::clone))
        .route("/{index}/_shrink/{target}", post(resize::shrink).put(resize::shrink))
        .route("/{index}/_split/{target}", post(resize::split).put(resize::split))
        .route("/{index}/_rollover", post(rollover::roll_over))
        .route("/{index}/_rollover/{target}", post(rollover::roll_over_to))
        .route("/_remote/info", get(resolve::remote_clusters))
        .route("/_capabilities", get(asked_of::capabilities))
        .route("/_features", get(asked_of::features))
        .route("/_resolve/cluster", get(resolve::no_cluster))
        .route("/_resolve/cluster/{name}", get(resolve::resolve_cluster))
        .route("/_resolve/index/{name}", get(resolve::resolve_index).post(resolve::resolve_index))
        .route("/_aliases", post(aliases::update_aliases))
        .route("/_alias", get(aliases::get_all))
        .route("/_alias/{name}", get(aliases::get_by_name))
        .route("/{index}/_alias", get(aliases::get_of_index))
        .route(
            "/{index}/_alias/{name}",
            get(aliases::get_of_index_by_name)
                .put(aliases::put_alias)
                .post(aliases::put_alias)
                .delete(aliases::delete_alias),
        )
        .route(
            "/{index}/_aliases/{name}",
            put(aliases::put_alias).post(aliases::put_alias).delete(aliases::delete_alias),
        )
        .route("/_data_stream", get(data_streams::get_all))
        .route(
            "/_data_stream/{name}",
            get(data_streams::get).put(data_streams::create).delete(data_streams::delete),
        )
        .route("/_data_stream/_stats", get(data_streams::stats_all))
        .route("/_data_stream/{name}/_stats", get(data_streams::stats))
        .route(
            "/_data_stream/{name}/_settings",
            get(data_streams::get_settings).put(data_streams::put_settings),
        )
        .route(
            "/_data_stream/{name}/_mappings",
            get(data_streams::get_mappings).put(data_streams::put_mappings),
        )
        .route(
            "/_data_stream/{name}/_options",
            get(stream_options::get).put(stream_options::put).delete(stream_options::delete),
        )
        .route(
            "/_data_stream/{name}/_lifecycle",
            get(lifecycle::get).put(lifecycle::put).delete(lifecycle::delete),
        )
        .route("/{index}/_lifecycle/explain", get(lifecycle::explain))
        .route("/_data_stream/_migrate/{alias}", post(data_streams::migrate))
        .route("/_streams/status", get(log_streams::status))
        .route("/_streams/{name}/_enable", post(log_streams::enable))
        .route("/_streams/{name}/_disable", post(log_streams::disable))
        .route("/_data_stream/_modify", post(data_streams::modify))
        .route("/_index_template", get(templates::get_index_templates))
        .route(
            "/_index_template/{name}",
            get(templates::get_index_template)
                .put(templates::put_index_template)
                .post(templates::put_index_template)
                .delete(templates::delete_index_template),
        )
        .route("/_index_template/_simulate", post(templates::simulate_new_template))
        .route("/_index_template/_simulate/{name}", post(templates::simulate_template))
        .route("/_index_template/_simulate_index/{index}", post(templates::simulate_index))
        .route("/_component_template", get(templates::get_component_templates))
        .route(
            "/_component_template/{name}",
            get(templates::get_component_template)
                .put(templates::put_component_template)
                .post(templates::put_component_template)
                .delete(templates::delete_component_template),
        )
        .route("/_template", get(templates::get_legacy_templates))
        .route(
            "/_template/{name}",
            get(templates::get_legacy_template)
                .put(templates::put_legacy_template)
                .post(templates::put_legacy_template)
                .delete(templates::delete_legacy_template),
        )
        .merge(about_scripts())
        .merge(about_pipelines())
        .merge(about_synonyms())
        .merge(about_snapshots())
        .route("/_refresh", get(maintain::refresh_all).post(maintain::refresh_all))
        .route("/{index}/_refresh", get(maintain::refresh).post(maintain::refresh))
        .route("/_flush", get(maintain::flush_all).post(maintain::flush_all))
        .route("/{index}/_flush", get(maintain::flush).post(maintain::flush))
        .route("/_forcemerge", post(maintain::force_merge_all))
        .route("/{index}/_forcemerge", post(maintain::force_merge))
        .route("/_cache/clear", post(maintain::clear_cache_all))
        .route("/{index}/_cache/clear", post(maintain::clear_cache))
        .layer(axum::middleware::from_fn(shape::shape))
        .layer(axum::middleware::from_fn(crate::warnings::tell))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Bodies sent with `Content-Encoding: gzip` or `zstd`. JSON shrinks
        // about tenfold, which matters when the client's uplink is the
        // limit. The body limit above applies to the decompressed size.
        .layer(tower_http::decompression::RequestDecompressionLayer::new())
        // Responses are compressed for clients that accept it. A page of
        // hits with facets is around 100 KB of JSON and a tenth of that
        // compressed, which is most of what crosses the network.
        .layer(
            tower_http::compression::CompressionLayer::new().quality(tower_http::CompressionLevel::Fastest),
        )
        .layer(axum::middleware::from_fn_with_state(node.clone(), crate::auth::require_key))
        .layer(axum::middleware::from_fn(survive))
        .layer(axum::middleware::map_response_with_state(node.clone(), name_product))
        .layer(axum::middleware::from_fn(crate::logging::access_log))
        .with_state(node)
}

/// Answers a request that ran into a mistake of ours, instead of closing the
/// connection on everything that is under way on it. The log has the rest.
async fn survive(request: Request, next: Next) -> Response {
    let answer = std::panic::AssertUnwindSafe(next.run(request)).catch_unwind();
    answer.await.unwrap_or_else(|_| {
        ApiError(Error::Internal("the request failed in an unexpected way".into())).into_response()
    })
}

fn about_the_cluster() -> Router<Node> {
    Router::new()
        .route("/_cluster/health", get(cluster::health))
        .route("/_cluster/health/{index}", get(cluster::health_of_indexes))
        .route("/_cluster/settings", get(cluster::get_settings).put(cluster::put_settings))
        .route("/_cluster/state", get(cluster::state))
        .route("/_cluster/state/{metrics}", get(cluster::state_metrics))
        .route("/_cluster/state/{metrics}/{index}", get(cluster::state_of_indexes))
        .route("/_cluster/stats", get(cluster_stats::stats))
        .route("/_cluster/pending_tasks", get(cluster::pending_tasks))
        .route("/_cluster/allocation/explain", get(allocation::explain).post(allocation::explain))
        .route("/_cluster/reroute", post(allocation::reroute))
        .route(
            "/_cluster/voting_config_exclusions",
            post(allocation::exclude_from_voting).delete(allocation::forget_exclusions),
        )
        .route("/_internal/desired_balance", get(balance::get).delete(balance::reset))
        .route("/_internal/desired_nodes", axum::routing::delete(desired_nodes::delete))
        .route("/_internal/desired_nodes/_latest", get(desired_nodes::latest))
        .route("/_internal/desired_nodes/{history}/{version}", put(desired_nodes::put))
        .route("/_internal/prevalidate_node_removal", post(desired_nodes::can_be_removed))
        .route("/_health_report", get(health::everything))
        .route("/_health_report/{indicator}", get(health::one))
        .route("/_nodes", get(nodes::all))
        .route("/_nodes/{names}", get(nodes::some))
        .route("/_nodes/{names}/{parts}", get(nodes::some_parts))
        .route("/_nodes/stats", get(node_stats::all))
        .route("/_nodes/stats/{metrics}", get(node_stats::metrics))
        .route("/_nodes/stats/{metrics}/{of_indexes}", get(node_stats::index_metrics))
        .route("/_nodes/{names}/stats", get(node_stats::of))
        .route("/_nodes/{names}/stats/{metrics}", get(node_stats::metrics_of))
        .route("/_nodes/{names}/stats/{metrics}/{of_indexes}", get(node_stats::index_metrics_of))
        .route("/_tasks", get(tasks::list))
        .route("/_tasks/_cancel", post(tasks::cancel_all))
        .route("/_tasks/{id}", get(tasks::get))
        .route("/_tasks/{id}/_cancel", post(tasks::cancel))
}

fn about_scripts() -> Router<Node> {
    Router::new()
        .route("/_script_context", get(scripts::contexts))
        .route("/_script_language", get(scripts::languages))
        .route("/_scripts/painless/_execute", get(scripts::execute).post(scripts::execute))
        .route(
            "/_scripts/{id}",
            get(scripts::get).put(scripts::put).post(scripts::put).delete(scripts::delete),
        )
        .route("/_scripts/{id}/{context}", put(scripts::put_for).post(scripts::put_for))
}

fn about_pipelines() -> Router<Node> {
    Router::new()
        .route("/_ingest/pipeline", get(ingest::get_all))
        .route("/_ingest/pipeline/{id}", get(ingest::get).put(ingest::put).delete(ingest::delete))
        .route("/_ingest/pipeline/_simulate", get(ingest::simulate).post(ingest::simulate))
        .route("/_ingest/pipeline/{id}/_simulate", get(ingest::simulate_known).post(ingest::simulate_known))
        .route("/_ingest/processor/grok", get(ingest::grok))
        .route("/_ingest/_simulate", get(simulate::simulate).post(simulate::simulate))
        .route("/_ingest/{index}/_simulate", get(simulate::simulate_into).post(simulate::simulate_into))
        .route("/_info/{targets}", get(node_stats::totals))
}

fn about_synonyms() -> Router<Node> {
    Router::new()
        .route("/_synonyms", get(synonyms::list))
        .route("/_synonyms/{set}", get(synonyms::get).put(synonyms::put).delete(synonyms::delete))
        .route(
            "/_synonyms/{set}/{rule}",
            get(synonyms::get_rule).put(synonyms::put_rule).delete(synonyms::delete_rule),
        )
        .route("/{index}/_reload_search_analyzers", get(synonyms::reload).post(synonyms::reload))
        .layer(DefaultBodyLimit::max(synonyms::MAX_BODY_BYTES))
}

fn about_snapshots() -> Router<Node> {
    let repository = get(snapshots::get_repositories)
        .put(snapshots::put_repository)
        .post(snapshots::put_repository)
        .delete(snapshots::delete_repositories);
    let snapshot =
        get(snapshots::get).put(snapshots::create).post(snapshots::create).delete(snapshots::delete);
    Router::new()
        .route("/_snapshot", get(snapshots::get_all_repositories))
        .route("/_snapshot/_status", get(snapshots::status_of_all_running))
        .route("/_snapshot/{repository}", repository)
        .route("/_snapshot/{repository}/_verify", post(snapshots::verify))
        .route("/_snapshot/{repository}/_cleanup", post(snapshots::clean_up))
        .route("/_snapshot/{repository}/_status", get(snapshots::status_of_running))
        .route("/_snapshot/{repository}/{snapshot}", snapshot)
        .route("/_snapshot/{repository}/{snapshot}/_status", get(snapshots::status))
        .route("/_snapshot/{repository}/_analyze", post(snapshots::not_supported))
        .route("/_snapshot/{repository}/_verify_integrity", post(snapshots::not_supported))
        .route("/_snapshot/{repository}/{snapshot}/_mount", post(snapshots::not_supported))
        .route("/_snapshot/{repository}/{snapshot}/_clone/{target}", put(snapshots::not_supported))
}

fn tables() -> Router<Node> {
    Router::new()
        .route("/_cat", get(cat::list))
        .route("/_cat/aliases", get(cat::aliases))
        .route("/_cat/aliases/{names}", get(cat::aliases_called))
        .route("/_cat/allocation", get(cat::allocation))
        .route("/_cat/allocation/{nodes}", get(cat::allocation_of))
        .route("/_cat/component_templates", get(cat::component_templates))
        .route("/_cat/component_templates/{name}", get(cat::component_templates_called))
        .route("/_cat/count", get(cat::count))
        .route("/_cat/count/{index}", get(cat::count_of))
        .route("/_cat/fielddata", get(cat::fielddata_of))
        .route("/_cat/fielddata/{fields}", get(cat::fielddata_of))
        .route("/_cat/health", get(cat::health))
        .route("/_cat/indices", get(cat::indices))
        .route("/_cat/indices/{index}", get(cat::indices_of))
        .route("/_cat/master", get(cat::master))
        .route("/_cat/nodeattrs", get(cat::node_attributes))
        .route("/_cat/nodes", get(cat::nodes))
        .route("/_cat/pending_tasks", get(cat::pending_tasks))
        .route("/_cat/plugins", get(cat::plugins))
        .route("/_cat/recovery", get(cat::recovery))
        .route("/_cat/repositories", get(cat::repositories))
        .route("/_cat/snapshots", get(cat::snapshots))
        .route("/_cat/snapshots/{repository}", get(cat::snapshots_of))
        .route("/_cat/recovery/{index}", get(cat::recovery_of))
        .route("/_cat/segments", get(cat::segments))
        .route("/_cat/segments/{index}", get(cat::segments_of))
        .route("/_cat/shards", get(cat::shards))
        .route("/_cat/shards/{index}", get(cat::shards_of))
        .route("/_cat/tasks", get(cat::tasks))
        .route("/_cat/templates", get(cat::templates))
        .route("/_cat/templates/{name}", get(cat::templates_called))
}

/// Parses a request body that may legitimately be empty.
pub(crate) fn json_body(body: &[u8]) -> Result<Value> {
    read_body(body, |body| serde_json::from_slice(body))
}

/// The same for a body that is a search or has one in it, in some parts of
/// which the order counts.
pub(crate) fn search_body(body: &[u8]) -> Result<Value> {
    read_body(body, ruskdb_search::request::read)
}

fn read_body(body: &[u8], read: impl FnOnce(&[u8]) -> serde_json::Result<Value>) -> Result<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    read(body).map_err(|e| Error::invalid(format!("malformed JSON body: {e}")))
}

/// The same for a request with a search template in it.
pub(crate) fn template_body(body: &[u8]) -> Result<Value> {
    read_body(body, ruskdb_search::request::read_template)
}

/// Clients of Elasticsearch look for its name in every response.
async fn name_product(
    axum::extract::State(node): axum::extract::State<Node>,
    mut response: axum::response::Response,
) -> axum::response::Response {
    if node.config.es_compatible_info {
        let name = axum::http::HeaderValue::from_static("Elasticsearch");
        response.headers_mut().insert("x-elastic-product", name);
    }
    response
}

/// Object-store request counters since the node started, and what the
/// local split cache holds.
async fn storage_stats(axum::extract::State(node): axum::extract::State<Node>) -> Json<Value> {
    let local = node.config.search.split_cache.as_ref().map(|cache| cache.stats());
    Json(json!({ "storage": node.storage.stats(), "split_cache": local }))
}

/// Drops cached blocks, open split readers and local split copies, so the
/// next query is cold. With `{"keep_local_files": true}` the local copies
/// are only set aside until `/_ruskdb/cache/warm`.
async fn clear_caches(
    axum::extract::State(node): axum::extract::State<Node>,
    body: axum::body::Bytes,
) -> ApiResult {
    let keep = json_body(&body)?.get("keep_local_files").and_then(Value::as_bool).unwrap_or(false);
    node.storage.clear_cache();
    node.search.clear_readers(keep).await;
    if let Some(results) = &node.results {
        results.invalidate_all();
    }
    Ok(Json(json!({ "acknowledged": true })))
}

/// Opens every split of every index and loads its data ahead of queries.
async fn warm_caches(axum::extract::State(node): axum::extract::State<Node>) -> ApiResult {
    node.search.resume_local().await;
    let loaded = node.search.prewarm_all().await?;
    Ok(Json(json!({ "acknowledged": true, "splits_loaded": loaded })))
}

/// The admin console: one self-contained page that talks to this API.
async fn ui() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("../ui.html"))
}
