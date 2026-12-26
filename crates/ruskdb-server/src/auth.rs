//! API keys.
//!
//! A key is `rk_<id>_<secret>`. Only a SHA-256 hash of it is stored, one
//! object per key under `system/keys/` in the bucket, so every node sees the
//! same keys and a leaked bucket listing reveals no usable secret. The full
//! key is shown once, when it is created.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use parking_lot::RwLock;
use ruskdb_common::{Error, Result};
use ruskdb_storage::Storage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Node;
use crate::api::ApiError;

const PREFIX: &str = "system/keys";
/// How long a node may go without noticing keys changed by another node.
const REFRESH: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Search, count, suggest, and read index metadata.
    Read,
    /// Everything `Read` can, plus writing, updating and deleting documents.
    Write,
    /// Everything, including creating and deleting indexes and keys.
    Admin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRecord {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub created_at_ms: u64,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    hash: String,
}

impl KeyRecord {
    /// The record without its hash, for listing.
    fn public(&self) -> KeyRecord {
        KeyRecord { hash: String::new(), ..self.clone() }
    }
}

fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

struct Loaded {
    by_hash: HashMap<String, KeyRecord>,
    at: Option<Instant>,
}

pub struct KeyStore {
    storage: Storage,
    admin_hash: String,
    loaded: RwLock<Loaded>,
}

impl KeyStore {
    pub fn new(storage: Storage, admin_key: &str) -> Self {
        Self {
            storage,
            admin_hash: hash(admin_key),
            loaded: RwLock::new(Loaded { by_hash: HashMap::new(), at: None }),
        }
    }

    async fn reload(&self) -> Result<()> {
        let mut by_hash = HashMap::new();
        for object in self.storage.list(PREFIX, None).await? {
            let Some(body) = self.storage.get(&object.path).await? else { continue };
            let Ok(record) = serde_json::from_slice::<KeyRecord>(&body) else { continue };
            by_hash.insert(record.hash.clone(), record);
        }
        *self.loaded.write() = Loaded { by_hash, at: Some(Instant::now()) };
        Ok(())
    }

    async fn fresh(&self) -> Result<()> {
        let stale = self.loaded.read().at.is_none_or(|at| at.elapsed() > REFRESH);
        if stale { self.reload().await } else { Ok(()) }
    }

    /// The role a presented key grants, if it is valid.
    pub async fn authenticate(&self, presented: &str) -> Result<Option<Role>> {
        let presented = hash(presented);
        // Both sides are hashes of the secrets, so comparing them leaks
        // nothing about how much of a guessed key was right.
        if presented == self.admin_hash {
            return Ok(Some(Role::Admin));
        }
        self.fresh().await?;
        Ok(self.loaded.read().by_hash.get(&presented).map(|record| record.role))
    }

    /// Creates a key and returns its record with the secret, which is not
    /// stored and cannot be shown again.
    pub async fn create(&self, name: &str, role: Role) -> Result<(KeyRecord, String)> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err(Error::invalid("key name must be 1 to 100 characters"));
        }
        let id = ulid::Ulid::new().to_string().to_lowercase();
        let random: [u8; 24] = rand::random();
        let secret: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let key = format!("rk_{id}_{secret}");
        let record = KeyRecord {
            id: id.clone(),
            name: name.to_string(),
            role,
            created_at_ms: ruskdb_metastore::now_ms(),
            hash: hash(&key),
        };
        let body = serde_json::to_vec(&record).map_err(Error::internal)?;
        self.storage.put(&format!("{PREFIX}/{id}.json"), Bytes::from(body)).await?;
        self.reload().await?;
        tracing::info!(key_id = %id, name, ?role, "api key created");
        Ok((record.public(), key))
    }

    pub async fn list(&self) -> Result<Vec<KeyRecord>> {
        self.reload().await?;
        let mut keys: Vec<KeyRecord> = self.loaded.read().by_hash.values().map(KeyRecord::public).collect();
        keys.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(keys)
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        // Ids are ULIDs; refuse anything that could address another object.
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::invalid("invalid key id"));
        }
        self.reload().await?;
        if !self.loaded.read().by_hash.values().any(|record| record.id == id) {
            return Err(Error::NotFound(format!("api key [{id}]")));
        }
        self.storage.delete(&format!("{PREFIX}/{id}.json")).await?;
        self.reload().await?;
        tracing::info!(key_id = %id, "api key deleted");
        Ok(())
    }
}

/// The least role a request needs, or `None` if it is open to anyone.
pub fn required_role(method: &Method, path: &str) -> Option<Role> {
    // The landing probe, health check and the built-in page carry no data.
    // Exact paths only: anything below them, such as `/_ui/_bulk`, is routed
    // as an index name and must be checked like one.
    if matches!(path, "/" | "/_cluster/health" | "/_ui") {
        return None;
    }
    if path.starts_with("/_ruskdb/keys") || path.starts_with("/_ruskdb/cache/") {
        return Some(Role::Admin);
    }
    let reading_or = |other| match *method {
        Method::GET | Method::HEAD => Role::Read,
        _ => other,
    };
    // What follows these is a name, which may look like anything.
    let mut parts = path.split('/').skip(1);
    match (parts.next(), parts.next()) {
        (Some("_index_template"), Some("_simulate" | "_simulate_index")) => return Some(Role::Read),
        (Some("_resolve"), _) => return Some(Role::Read),
        (Some("_capabilities" | "_features"), None) => return Some(reading_or(Role::Admin)),
        // Asked with a body, but only asked.
        (Some("_cluster"), Some("allocation")) => return Some(Role::Read),
        (Some("_internal"), Some("prevalidate_node_removal")) => return Some(Role::Read),
        (Some("_internal"), _) => return Some(reading_or(Role::Admin)),
        // Reading is for them only, too: a key for searching goes into shops
        // and apps, which have no business with names of buckets, or with
        // indexes that are gone.
        (Some("_snapshot"), _) | (Some("_cat"), Some("repositories" | "snapshots")) => {
            return Some(Role::Admin);
        }
        // Trying a script out leaves nothing behind.
        (Some("_scripts"), Some("painless")) if path == "/_scripts/painless/_execute" => {
            return Some(Role::Read);
        }
        // Trying a pipeline out leaves nothing behind either, nor does trying
        // what a write would come to. A pipeline could be called `_simulate`,
        // but not be stored under that name.
        (Some("_ingest"), Some(_)) if path.ends_with("/_simulate") && *method == Method::POST => {
            return Some(Role::Read);
        }
        (Some("_ingest"), _) => return Some(reading_or(Role::Admin)),
        // Continuing and ending searches, which are in the path or the body.
        (Some("_search"), Some("scroll")) | (Some("_pit"), None) => return Some(Role::Read),
        (Some("_validate"), Some("query")) | (Some("_render"), Some("template")) => return Some(Role::Read),
        (Some("_search" | "_msearch"), Some("template")) => return Some(Role::Read),
        // Copies are written, and whoever may write may read. The rest is
        // about operations that a key for writing can begin.
        (Some("_reindex" | "_delete_by_query" | "_update_by_query"), _) if *method == Method::POST => {
            return Some(Role::Write);
        }
        // Reading the lists and results of tasks tells names of indexes and
        // ids of documents. That is fine for a key that may read everything;
        // it would not be if keys were limited to some indexes.
        (Some("_tasks"), Some(id)) if *method == Method::POST && id != "_cancel" => {
            return Some(Role::Write);
        }
        (
            Some(
                "_index_template"
                | "_component_template"
                | "_template"
                | "_alias"
                | "_aliases"
                | "_data_stream"
                | "_streams"
                | "_scripts"
                | "_synonyms",
            ),
            _,
        ) => return Some(reading_or(Role::Admin)),
        _ => {}
    }
    // `/{index}/_doc/{id}`: likewise.
    match path.split('/').nth(2) {
        Some("_doc" | "_source") => return Some(reading_or(Role::Write)),
        Some("_create" | "_update") => return Some(Role::Write),
        Some("_explain" | "_validate" | "_termvectors" | "_search" | "_msearch") => return Some(Role::Read),
        Some("_alias" | "_aliases" | "_block" | "_mapping" | "_settings") => {
            return Some(reading_or(Role::Admin));
        }
        // Asked for with a GET as well, it changes what searches find.
        Some("_clone" | "_shrink" | "_split" | "_rollover" | "_reload_search_analyzers") => {
            return Some(Role::Admin);
        }
        _ => {}
    }
    let last = path.rsplit('/').next().unwrap_or("");
    if last == "_forcemerge" {
        return Some(Role::Admin);
    }
    // Refreshing changes nothing, but it is for those who write.
    if matches!(last, "_bulk" | "_refresh" | "_flush" | "_delete_by_query" | "_update_by_query") {
        return Some(Role::Write);
    }
    // Searching is a read even though clients send it as POST.
    const SEARCHES: &[&str] = &[
        "_search",
        "_knn_search",
        "_msearch",
        "_mget",
        "_count",
        "_suggest",
        "_pit",
        "_analyze",
        "_field_caps",
        "_mtermvectors",
        "_rank_eval",
        "_disk_usage",
    ];
    if SEARCHES.contains(&last) || matches!(*method, Method::GET | Method::HEAD) {
        return Some(Role::Read);
    }
    // What is left creates or deletes indexes.
    Some(Role::Admin)
}

fn presented_key(request: &Request) -> Option<&str> {
    let value = request.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, key) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("apikey")).then(|| key.trim())
}

/// What the key that came with a request allows; everything where nobody has
/// to show one.
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Role {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<Role>().copied().unwrap_or(Role::Admin))
    }
}

/// Whether whoever sent a request may create indexes. Writing to one that
/// does not exist creates it, but only then: a key for writing is no key for
/// everything there might be.
#[derive(Clone, Copy)]
pub struct MayCreate(pub bool);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for MayCreate {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        // Not set where nobody has to show a key.
        Ok(parts.extensions.get::<MayCreate>().copied().unwrap_or(MayCreate(true)))
    }
}

/// Whether whoever sent a request has shown a key, where one is needed. For
/// what is open to anyone but tells some more than others.
#[derive(Clone, Copy)]
pub struct Known(pub bool);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Known {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<Known>().copied().unwrap_or(Known(true)))
    }
}

pub async fn require_key(State(node): State<Node>, mut request: Request, next: Next) -> Response {
    let Some(keys) = &node.auth else { return next.run(request).await };
    let Some(needed) = required_role(request.method(), request.uri().path()) else {
        let known = match presented_key(&request) {
            // Probes must get their answer even when keys cannot be read.
            Some(key) => matches!(keys.authenticate(key).await, Ok(Some(_))),
            None => false,
        };
        request.extensions_mut().insert(Known(known));
        return next.run(request).await;
    };
    let granted = match presented_key(&request) {
        Some(key) => match keys.authenticate(key).await {
            Ok(role) => role,
            Err(error) => {
                // Whoever asks has not shown who they are, so gets no details.
                tracing::error!(%error, "cannot read the API keys");
                return ApiError(Error::Unavailable("cannot check API keys right now".into()))
                    .into_response();
            }
        },
        None => None,
    };
    match granted {
        Some(role) if role >= needed => {
            request.extensions_mut().insert(MayCreate(role >= Role::Admin));
            request.extensions_mut().insert(role);
            next.run(request).await
        }
        Some(_) => {
            ApiError(Error::Forbidden(format!("this key cannot do that; it needs the {needed:?} role")))
                .into_response()
        }
        None => ApiError(Error::Unauthorized(
            "missing or invalid API key; send it as 'Authorization: Bearer <key>'".into(),
        ))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_by_route() {
        let role = |method: Method, path: &str| required_role(&method, path);
        for open in ["/", "/_cluster/health", "/_ui"] {
            assert_eq!(role(Method::GET, open), None, "{open}");
        }
        for (method, path) in [
            (Method::GET, "/logs/_search"),
            (Method::POST, "/logs/_search"),
            (Method::POST, "/logs/_count"),
            (Method::POST, "/logs/_suggest"),
            (Method::POST, "/logs/_knn_search"),
            (Method::POST, "/logs/_msearch"),
            (Method::POST, "/_msearch"),
            (Method::POST, "/_search"),
            (Method::POST, "/a,b/_search"),
            (Method::POST, "/_search/scroll"),
            (Method::GET, "/_search/scroll/abc"),
            (Method::DELETE, "/_search/scroll/_forcemerge"),
            (Method::DELETE, "/_search/scroll"),
            (Method::POST, "/logs/_pit"),
            (Method::DELETE, "/_pit"),
            (Method::POST, "/_validate/query"),
            (Method::POST, "/logs/_validate/query"),
            (Method::POST, "/logs/_explain/_bulk"),
            (Method::POST, "/_field_caps"),
            (Method::POST, "/logs/_field_caps"),
            (Method::POST, "/logs/_termvectors"),
            (Method::POST, "/logs/_termvectors/1"),
            (Method::POST, "/_mtermvectors"),
            (Method::POST, "/logs/_mtermvectors"),
            (Method::POST, "/_rank_eval"),
            (Method::POST, "/logs/_rank_eval"),
            (Method::POST, "/_render/template"),
            (Method::POST, "/_render/template/_bulk"),
            (Method::POST, "/_search/template"),
            (Method::POST, "/logs/_search/template"),
            (Method::POST, "/_msearch/template"),
            (Method::POST, "/logs/_msearch/template"),
            (Method::GET, "/logs"),
            (Method::HEAD, "/logs"),
            (Method::GET, "/logs/_stats"),
            (Method::POST, "/logs/_disk_usage"),
            (Method::GET, "/_cat/indices"),
            (Method::GET, "/_cat/aliases/a"),
            (Method::GET, "/_cat/fielddata/t"),
            (Method::GET, "/_stats/docs"),
            (Method::GET, "/logs/_stats/docs"),
            (Method::GET, "/logs/_segments"),
            (Method::GET, "/_cluster/health/logs"),
            (Method::GET, "/_cluster/settings"),
            (Method::POST, "/_cluster/allocation/explain"),
            (Method::GET, "/_internal/desired_nodes/_latest"),
            (Method::GET, "/_internal/desired_balance"),
            (Method::POST, "/_internal/prevalidate_node_removal"),
            (Method::GET, "/_health_report"),
            (Method::GET, "/_data_stream/logs/_settings"),
            (Method::GET, "/_remote/info"),
            (Method::GET, "/_capabilities"),
            (Method::GET, "/_features"),
            (Method::GET, "/_health_report/disk"),
            (Method::GET, "/_cluster/state/metadata"),
            (Method::GET, "/_nodes/stats"),
            (Method::GET, "/_tasks"),
            (Method::GET, "/_tasks/a:1"),
            (Method::GET, "/_reindex"),
            (Method::GET, "/_reindex/a:1"),
            (Method::GET, "/_ruskdb/stats"),
            (Method::POST, "/_ui/_msearch"),
            (Method::GET, "/_ui/anything"),
            (Method::GET, "/logs/_doc/7"),
            (Method::HEAD, "/logs/_doc/7"),
            (Method::GET, "/logs/_doc/_bulk"),
            (Method::GET, "/logs/_source/_forcemerge"),
            (Method::HEAD, "/logs/_source/7"),
            (Method::GET, "/_mget"),
            (Method::POST, "/_mget"),
            (Method::POST, "/logs/_mget"),
            (Method::GET, "/_analyze"),
            (Method::POST, "/_analyze"),
            (Method::GET, "/logs/_analyze"),
            (Method::POST, "/logs/_analyze"),
            (Method::GET, "/_alias"),
            (Method::GET, "/logs/_alias/a"),
            (Method::HEAD, "/_alias/a"),
            (Method::GET, "/_index_template/a"),
            (Method::GET, "/_data_stream/logs"),
            (Method::GET, "/_data_stream/logs/_stats"),
            (Method::GET, "/_data_stream/logs/_options"),
            (Method::GET, "/_data_stream/logs/_lifecycle"),
            (Method::GET, "/logs/_lifecycle/explain"),
            (Method::GET, "/_streams/status"),
            (Method::GET, "/logs/_mapping/field/a"),
            (Method::POST, "/_resolve/index/logs"),
            (Method::GET, "/_scripts/a"),
            (Method::POST, "/_scripts/painless/_execute"),
            (Method::GET, "/_ingest/pipeline"),
            (Method::GET, "/_ingest/pipeline/a"),
            (Method::POST, "/_ingest/pipeline/_simulate"),
            (Method::POST, "/_ingest/pipeline/a/_simulate"),
            (Method::POST, "/_ingest/_simulate"),
            (Method::POST, "/_ingest/logs/_simulate"),
            (Method::GET, "/_ingest/processor/grok"),
            (Method::GET, "/_info/ingest"),
            (Method::GET, "/_synonyms"),
            (Method::GET, "/_synonyms/a"),
            (Method::GET, "/_synonyms/_bulk/_forcemerge"),
            (Method::POST, "/_index_template/_simulate/a"),
            (Method::POST, "/_index_template/_simulate_index/a"),
        ] {
            assert_eq!(role(method.clone(), path), Some(Role::Read), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/_bulk"),
            (Method::POST, "/_ui/_bulk"),
            (Method::PUT, "/_ui/_doc/1"),
            (Method::POST, "/logs/_bulk"),
            (Method::POST, "/logs/_doc"),
            (Method::PUT, "/logs/_doc/7"),
            (Method::PUT, "/logs/_doc/_forcemerge"),
            (Method::PUT, "/logs/_create/_search"),
            (Method::DELETE, "/logs/_doc/7"),
            (Method::DELETE, "/logs/_doc/_search"),
            (Method::POST, "/logs/_doc/_mget"),
            (Method::POST, "/logs/_update/7"),
            (Method::POST, "/logs/_update/_search"),
            (Method::POST, "/logs/_update/_mget"),
            (Method::POST, "/logs/_doc/_analyze"),
            (Method::GET, "/logs/_update/7"),
            (Method::POST, "/logs/_delete_by_query"),
            (Method::POST, "/a,b/_update_by_query"),
            (Method::POST, "/_reindex"),
            (Method::POST, "/_reindex/a:1/_rethrottle"),
            (Method::POST, "/_reindex/_search/_cancel"),
            (Method::POST, "/_delete_by_query/_search/_rethrottle"),
            (Method::POST, "/_update_by_query/_search"),
            (Method::POST, "/_tasks/a:1/_cancel"),
            (Method::POST, "/_tasks/_search"),
        ] {
            assert_eq!(role(method.clone(), path), Some(Role::Write), "{method} {path}");
        }
        for (method, path) in [
            (Method::PUT, "/logs"),
            (Method::PUT, "/_cluster/settings"),
            (Method::POST, "/_cluster/reroute"),
            (Method::PUT, "/_data_stream/logs/_settings"),
            (Method::PUT, "/_data_stream/logs/_options"),
            (Method::DELETE, "/_data_stream/logs/_options"),
            (Method::PUT, "/_data_stream/logs/_lifecycle"),
            (Method::DELETE, "/_data_stream/logs/_lifecycle"),
            (Method::POST, "/_streams/logs.otel/_enable"),
            (Method::POST, "/_streams/logs.otel/_disable"),
            (Method::PUT, "/_data_stream/logs/_mappings"),
            (Method::POST, "/_cluster/voting_config_exclusions"),
            (Method::DELETE, "/_cluster/voting_config_exclusions"),
            (Method::PUT, "/_internal/desired_nodes/h/1"),
            (Method::PUT, "/_internal/desired_nodes/h/_search"),
            (Method::DELETE, "/_internal/desired_nodes"),
            (Method::DELETE, "/_internal/desired_balance"),
            (Method::POST, "/_tasks/_cancel"),
            (Method::DELETE, "/logs"),
            (Method::POST, "/logs/_forcemerge"),
            (Method::POST, "/_ruskdb/cache/clear"),
            (Method::HEAD, "/_ruskdb/keys"),
            (Method::GET, "/_ruskdb/keys/_doc"),
            (Method::GET, "/_ruskdb/keys"),
            (Method::POST, "/_ruskdb/keys"),
            (Method::DELETE, "/_ruskdb/keys/abc"),
            (Method::POST, "/logs/_unknown"),
            (Method::POST, "/_aliases"),
            (Method::PUT, "/_settings"),
            (Method::PUT, "/logs/_settings"),
            (Method::PUT, "/logs/_block/_bulk"),
            (Method::POST, "/logs/_close"),
            (Method::POST, "/_cache/clear"),
            (Method::PUT, "/_index_template/a"),
            (Method::PUT, "/_scripts/_search"),
            (Method::POST, "/_scripts/a/_execute"),
            (Method::DELETE, "/_scripts/painless"),
            (Method::PUT, "/_ingest/pipeline/a"),
            (Method::PUT, "/_ingest/pipeline/_simulate"),
            (Method::PUT, "/_ingest/logs/_simulate"),
            (Method::PUT, "/_ingest/pipeline/_doc"),
            (Method::DELETE, "/_ingest/pipeline/_search"),
            (Method::PUT, "/_data_stream/logs"),
            (Method::PUT, "/_data_stream/_search"),
            (Method::DELETE, "/_data_stream/_bulk"),
            (Method::POST, "/_data_stream/_modify"),
            (Method::POST, "/_data_stream/_migrate/_count"),
            (Method::PUT, "/_component_template/_bulk"),
            (Method::DELETE, "/_template/_search"),
            (Method::PUT, "/logs/_alias/a"),
            (Method::PUT, "/logs/_alias/_search"),
            (Method::DELETE, "/logs/_aliases/_bulk"),
            (Method::PUT, "/logs/_clone/_bulk"),
            (Method::POST, "/logs/_shrink/_search"),
            (Method::PUT, "/logs/_split/a"),
            (Method::POST, "/logs/_rollover"),
            (Method::POST, "/logs/_rollover/_count"),
            (Method::PUT, "/_synonyms/a"),
            (Method::PUT, "/_synonyms/_search"),
            (Method::PUT, "/_synonyms/a/_bulk"),
            (Method::DELETE, "/_synonyms/_doc/1"),
            (Method::GET, "/logs/_reload_search_analyzers"),
            (Method::POST, "/logs/_reload_search_analyzers"),
            (Method::GET, "/_snapshot"),
            (Method::GET, "/_snapshot/a"),
            (Method::HEAD, "/_snapshot/a/_all"),
            (Method::GET, "/_snapshot/_doc/_search"),
            (Method::POST, "/_snapshot/a/_search"),
            (Method::POST, "/_snapshot/a/_bulk"),
            (Method::GET, "/_snapshot/a/b/_status"),
            (Method::PUT, "/_snapshot/a/b"),
            (Method::DELETE, "/_snapshot/a/b"),
            (Method::POST, "/_snapshot/a/b/_restore"),
            (Method::POST, "/_snapshot/a/_cleanup"),
            (Method::GET, "/_cat/repositories"),
            (Method::GET, "/_cat/snapshots"),
            (Method::GET, "/_cat/snapshots/a"),
        ] {
            assert_eq!(role(method.clone(), path), Some(Role::Admin), "{method} {path}");
        }
        assert!(Role::Admin > Role::Write && Role::Write > Role::Read);
    }

    #[test]
    fn hashes_are_hex_sha256() {
        assert_eq!(hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
