//! One process-worth of RuskDB: storage, manifest, ingest and search.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping, Result};
use ruskdb_ingest::{Action, DocInput, IngestConfig, IngestService, ItemResult, Upsert};
use ruskdb_metastore::{Access, Alias, Manifest, Metastore};
use ruskdb_search::{SearchConfig, SearchService};
use ruskdb_split::SplitCache;
use ruskdb_storage::{Storage, StorageOptions};

use crate::auth::KeyStore;

#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// Where the data lives: `s3://`, `r2://`, `file://`, a path, or `memory://`.
    pub storage_uri: String,
    pub storage: StorageOptions,
    pub ingest: IngestConfig,
    pub search: SearchConfig,
    /// Searches slower than this are logged at warn level.
    pub slow_query: Duration,
    /// Requires API keys. This secret is the root admin key; further keys
    /// are created through the API and stored in the bucket.
    pub admin_key: Option<String>,
    /// Local disk for split copies, read through memory mapping. Zero
    /// disables it. Kept under the scratch directory unless
    /// `split_cache_dir` says otherwise.
    pub split_cache_bytes: u64,
    pub split_cache_dir: Option<PathBuf>,
    /// Memory for whole search responses, reused while the indexes they
    /// came from have not changed. Zero disables it.
    pub result_cache_bytes: u64,
}

impl NodeConfig {
    pub fn new(storage_uri: impl Into<String>) -> Self {
        Self {
            storage_uri: storage_uri.into(),
            storage: StorageOptions::default(),
            ingest: IngestConfig::default(),
            search: SearchConfig::default(),
            slow_query: Duration::from_secs(1),
            admin_key: None,
            split_cache_bytes: 0,
            split_cache_dir: None,
            result_cache_bytes: 0,
        }
    }

    /// Everything in memory, scratch files in a fresh temp directory.
    pub fn in_memory(scratch: impl Into<PathBuf>) -> Self {
        let mut config = Self::new("memory://");
        config.ingest.data_dir = scratch.into();
        config
    }
}

#[derive(Clone)]
pub struct Node {
    pub storage: Storage,
    pub metastore: Metastore,
    pub ingest: IngestService,
    pub search: SearchService,
    /// `None` when the node runs without authentication.
    pub auth: Option<Arc<KeyStore>>,
    pub config: Arc<NodeConfig>,
    /// Finished search responses by (indexes, their versions, request).
    pub results: Option<ResultCache>,
}

/// Serialized search responses. A split never changes and every write
/// publishes a new manifest version, so a response is right for exactly as
/// long as the versions of the indexes it searched stand; the versions are
/// part of the key, together with which index of that name it was, and stale
/// entries simply stop being asked for.
pub type ResultCache = moka::sync::Cache<(String, String, bytes::Bytes), bytes::Bytes>;

/// How long the files of a deleted index stay for searches and merges that
/// were running when it was deleted.
const SWEEP_GRACE: Duration = Duration::from_secs(300);

impl Node {
    pub fn open(mut config: NodeConfig) -> Result<Self> {
        if config.split_cache_bytes > 0 {
            let dir = match &config.split_cache_dir {
                Some(dir) => dir.clone(),
                None => config.ingest.data_dir.join("split-cache"),
            };
            let cache = SplitCache::open(dir, config.split_cache_bytes)?;
            config.ingest.split_cache = Some(cache.clone());
            config.search.split_cache = Some(cache);
        }
        let storage = Storage::from_uri(&config.storage_uri, config.storage.clone())?;
        let metastore = Metastore::new(storage.clone());
        let ingest = IngestService::new(storage.clone(), metastore.clone(), config.ingest.clone());
        let search = SearchService::new(storage.clone(), metastore.clone(), config.search.clone());
        let auth = config.admin_key.as_deref().map(|key| Arc::new(KeyStore::new(storage.clone(), key)));
        let results = (config.result_cache_bytes > 0).then(|| {
            moka::sync::Cache::builder()
                .max_capacity(config.result_cache_bytes)
                .weigher(|key: &(String, String, bytes::Bytes), value: &bytes::Bytes| {
                    (key.0.len() + key.1.len() + key.2.len() + value.len() + 64).min(u32::MAX as usize) as u32
                })
                .build()
        });
        Ok(Self { storage, metastore, ingest, search, auth, config: Arc::new(config), results })
    }

    pub async fn create_index(&self, config: IndexConfig) -> Result<Arc<Manifest>> {
        self.create_index_with(config, BTreeMap::new()).await
    }

    /// Creates an index that has these aliases from the start.
    pub async fn create_index_with(
        &self,
        config: IndexConfig,
        aliases: BTreeMap<String, Alias>,
    ) -> Result<Arc<Manifest>> {
        if config.name == "console" {
            // Where the web console is served, which would hide the index.
            return Err(Error::invalid("index name [console] is taken by the web console"));
        }
        // Builds every analyzer, so a bad definition is refused now rather
        // than when the first document arrives.
        ruskdb_split::DocMapper::new(&config)?;
        self.check_aliases(&config, &aliases)?;
        let manifest = self.metastore.create_index(config).await?;
        self.settle_aliases(&manifest, &aliases).await?;
        tracing::info!(index = %manifest.config.name, "index created");
        Ok(manifest)
    }

    /// The index that documents written under a name go to: the name may be
    /// an alias, and with `require_alias` has to be.
    pub async fn index_to_write(&self, name: &str, require_alias: bool) -> Result<String> {
        let staleness = self.config.search.manifest_staleness;
        let index = self.metastore.index_to_write(name, require_alias, staleness).await?;
        if self.metastore.cached(&index).is_some_and(|manifest| !manifest.deleted) {
            return Ok(index.into_owned());
        }
        // About to be created, unless it has become an alias elsewhere.
        Ok(self.metastore.index_to_write(name, require_alias, Duration::ZERO).await?.into_owned())
    }

    /// Writes documents. An index that does not exist is created, if there is
    /// something to put into it and `may_create` says so.
    pub async fn write(&self, index: &str, docs: Vec<DocInput>, may_create: bool) -> Result<Vec<ItemResult>> {
        let brings_document = |doc: &DocInput| match &doc.action {
            Action::Index | Action::Create => true,
            Action::Update(update) => update.upsert != Upsert::No,
            Action::Delete => false,
        };
        let known = self.metastore.cached(index).is_some_and(|manifest| !manifest.deleted);
        if !known && may_create && docs.iter().any(brings_document) {
            self.ensure_index(index).await?;
        }
        self.ingest.write(index, docs).await
    }

    async fn ensure_index(&self, index: &str) -> Result<()> {
        match self.manifest(index).await {
            Err(Error::NotFound(_)) => {}
            result => return result.map(|_| ()),
        }
        let config = IndexConfig { name: index.into(), format: CURRENT_FORMAT, ..Default::default() };
        match self.create_index(config).await {
            // Someone else has just done it.
            Err(Error::AlreadyExists(_)) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    /// Adds to the mapping of an index what `new` says.
    pub async fn grow_mapping(&self, index: &str, new: &Mapping) -> Result<()> {
        let mut changed = false;
        let committed = self.metastore.commit(index, |manifest| {
            changed = manifest.config.grow(new)?;
            if !changed {
                return Err(Error::Conflict(String::new()));
            }
            // Refused before it is there to stay.
            ruskdb_split::DocMapper::new(&manifest.config).map(|_| ())
        });
        match committed.await {
            Err(Error::Conflict(_)) if !changed => Ok(()),
            result => result.map(|_| ()),
        }
    }

    /// Deletes an index and its data. Once started this is seen through even
    /// if the caller goes away, which with many files may well happen.
    pub async fn delete_index(&self, index: &str) -> Result<()> {
        let (node, index) = (self.clone(), index.to_string());
        let deletion = tokio::spawn(async move { node.delete_index_now(&index).await });
        deletion.await.map_err(ruskdb_common::Error::internal)?
    }

    async fn delete_index_now(&self, index: &str) -> Result<()> {
        // Nothing below should see a name that cannot be an index. One whose
        // manifest is damaged can still be deleted.
        match self.metastore.refresh(index).await {
            Ok(manifest) => manifest.check(Access::Delete)?,
            Err(Error::Internal(_)) => {}
            Err(e) => return Err(e),
        }
        // Let writes that have arrived finish, so none of them fails.
        self.ingest.close_index(index).await;
        self.metastore.delete_index(index).await?;
        self.search.forget_index(index);
        if let Err(error) = self.forget_aliases(index).await {
            tracing::warn!(index, %error, "could not remove the aliases of a deleted index");
        }
        tracing::info!(index, "index deleted");
        Ok(())
    }

    /// Removes from the bucket what deleted indexes have left behind, and what
    /// the registry no longer needs.
    pub async fn sweep(&self) -> Result<()> {
        if let Err(error) = self.metastore.registry().purge(SWEEP_GRACE).await {
            tracing::warn!(%error, "could not remove old versions of the registry");
        }
        for name in self.metastore.list_names().await? {
            let removed = match self.metastore.manifest(&name, Duration::MAX).await {
                Ok(_) => Ok(0),
                Err(Error::NotFound(_)) => self.metastore.purge(&name, SWEEP_GRACE).await,
                Err(e) => Err(e),
            };
            match removed {
                Ok(0) => {}
                Ok(removed) => tracing::info!(index = name, removed, "leftovers of a deleted index removed"),
                // The next pass tries again; the other indexes need not wait.
                Err(error) => tracing::warn!(index = name, %error, "could not look for leftovers"),
            }
        }
        Ok(())
    }

    /// The current manifest, read fresh from the bucket.
    pub async fn manifest(&self, index: &str) -> Result<Arc<Manifest>> {
        self.metastore.manifest(index, self.config.search.manifest_staleness).await
    }

    /// Flushes pending writes. Call before the process exits.
    pub async fn shutdown(&self) {
        self.ingest.shutdown().await;
    }
}
