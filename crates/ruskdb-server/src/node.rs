//! One process-worth of RuskDB: storage, manifest, ingest and search.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use parking_lot::Mutex;
use ruskdb_common::{Error, IndexConfig, Result};
use ruskdb_ingest::{Action, DocInput, IngestConfig, IngestService, ItemResult, Terms, Upsert};
use ruskdb_metastore::streams::{FAILURES_PREFIX, PREFIX};
use ruskdb_metastore::{Access, Alias, Manifest, Metastore, WhileCopied};
use ruskdb_search::{SearchConfig, SearchService};
use ruskdb_snapshots::Allowed;
use ruskdb_split::SplitCache;
use ruskdb_storage::{Storage, StorageOptions};
use tokio::sync::Semaphore;

use crate::api::settings;
use crate::auth::KeyStore;
use crate::by_query;
use crate::cluster::{Transient, aggregation_rules, keep_alive_rule, metric_rules, partial_rule};
use crate::connections::Connections;
use crate::counters::{AllCounters, Volume};
use crate::identity::Identity;
use crate::pipelines::Workshop;
use crate::snapshots::{Opened, is_copied};
use crate::synonyms;
use crate::tasks::Tasks;
use crate::templates::Content;
use crate::warnings;

/// Indexes that are looked at at once before they are deleted.
const CHECKED_AT_ONCE: usize = 32;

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
    /// What the node calls itself.
    pub name: String,
    /// Where clients reach it, as `host:port`. Only told to those who ask.
    pub http_address: Option<String>,
    /// Says that it is Elasticsearch, for clients that insist on that.
    pub es_compatible_info: bool,
    /// Has data streams go on with new indexes and deletes their old ones, as
    /// their lifecycles say. `keep_to_lifecycles` does that.
    pub lifecycles: bool,
    /// Folders below which repositories for snapshots may be, and buckets,
    /// as `name` or `name/prefix`. Nothing else is written to or read from.
    pub snapshot_folders: Vec<PathBuf>,
    pub snapshot_buckets: Vec<String>,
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
            name: "ruskdb".into(),
            http_address: None,
            es_compatible_info: false,
            lifecycles: true,
            snapshot_folders: Vec::new(),
            snapshot_buckets: Vec::new(),
        }
    }

    /// Everything in memory, scratch files in a fresh temp directory.
    pub fn in_memory(scratch: impl Into<PathBuf>) -> Self {
        let mut config = Self::new("memory://");
        config.ingest.data_dir = scratch.into();
        config
    }
}

/// A server. Cheap to clone, which every request does several times.
#[derive(Clone)]
pub struct Node(pub(crate) Arc<Parts>);

impl Deref for Node {
    type Target = Parts;

    fn deref(&self) -> &Parts {
        &self.0
    }
}

/// What a node is made of.
pub struct Parts {
    pub storage: Storage,
    pub metastore: Metastore,
    pub ingest: IngestService,
    pub search: SearchService,
    /// `None` when the node runs without authentication.
    pub auth: Option<Arc<KeyStore>>,
    pub config: Arc<NodeConfig>,
    pub identity: Arc<Identity>,
    pub(crate) counters: AllCounters,
    pub(crate) volume: Volume,
    /// Those of clients, if they come through [`Connections::of`].
    pub connections: Arc<Connections>,
    /// Settings of the cluster that are forgotten when the node stops.
    pub(crate) transient: Transient,
    /// What takes a while and is going on.
    pub(crate) tasks: Tasks,
    /// Pipelines that are ready to run, and what they have done here.
    pub(crate) workshop: Arc<Workshop>,
    /// Turns at holding a page of documents, for what goes through many.
    pub(crate) pages: Arc<Semaphore>,
    pub(crate) synonyms: synonyms::Care,
    /// Old indexes of data streams that could not be deleted when this node
    /// last tried, or whose streams could not go on.
    pub(crate) stuck: Mutex<BTreeSet<String>>,
    /// Those that are to be deleted when it looks again, by their uuids.
    pub(crate) announced: Mutex<HashSet<String>>,
    /// Repositories for snapshots that it has been to.
    pub(crate) opened: Opened,
    /// Finished search responses by (indexes, their versions, request).
    pub results: Option<ResultCache>,
}

/// Serialized search responses. A split never changes and every write
/// publishes a new manifest version, so a response is right for exactly as
/// long as the versions of the indexes it searched stand; the versions are
/// part of the key, together with which index of that name it was, and stale
/// entries simply stop being asked for.
pub type ResultCache = moka::sync::Cache<CacheKey, bytes::Bytes>;
pub type CacheKey = (String, String, bytes::Bytes);

/// How long the files of a deleted index stay for searches and merges that
/// were running when it was deleted.
pub(crate) const SWEEP_GRACE: Duration = Duration::from_secs(300);

/// Where the web console is served, which would hide an index.
pub(crate) fn check_not_console(name: &str) -> Result<()> {
    match name {
        "console" => Err(Error::invalid("index name [console] is taken by the web console")),
        _ => Ok(()),
    }
}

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
        config.search.retired_grace = config.ingest.retired_grace;
        // Now rather than when somebody needs a backup.
        Allowed::new(&config.snapshot_folders, &config.snapshot_buckets)?;
        let storage = Storage::from_uri(&config.storage_uri, config.storage.clone())?;
        let metastore = Metastore::new(storage.clone());
        let ingest = IngestService::new(storage.clone(), metastore.clone(), config.ingest.clone());
        let identity = Arc::new(Identity::new(&config.name, config.http_address.clone()));
        config.search.node = identity.id.clone();
        let search = SearchService::new(storage.clone(), metastore.clone(), config.search.clone());
        let transient = Transient::default();
        let staleness = config.search.manifest_staleness;
        search.restrict_metrics(metric_rules(&metastore, &transient, staleness));
        search.rule_aggregations(aggregation_rules(&metastore, &transient, staleness));
        search.allow_parts(partial_rule(&metastore, &transient, staleness));
        search.limit_keep_alive(keep_alive_rule(&metastore, &transient, staleness));
        let auth = config.admin_key.as_deref().map(|key| Arc::new(KeyStore::new(storage.clone(), key)));
        let results = (config.result_cache_bytes > 0).then(|| {
            moka::sync::Cache::builder()
                .max_capacity(config.result_cache_bytes)
                .weigher(|key: &CacheKey, value: &bytes::Bytes| {
                    (key.0.len() + key.1.len() + key.2.len() + value.len() + 64).min(u32::MAX as usize) as u32
                })
                .build()
        });
        Ok(Self(Arc::new(Parts {
            storage,
            metastore,
            ingest,
            search,
            auth,
            config: Arc::new(config),
            identity,
            counters: AllCounters::default(),
            volume: Volume::default(),
            connections: Arc::default(),
            transient,
            tasks: Tasks::default(),
            workshop: Arc::default(),
            pages: Arc::new(Semaphore::new(by_query::PAGES)),
            synonyms: synonyms::Care::default(),
            stuck: Mutex::default(),
            announced: Mutex::default(),
            opened: Opened::default(),
            results,
        })))
    }

    pub async fn create_index(&self, config: IndexConfig) -> Result<Arc<Manifest>> {
        self.create_index_with(config, BTreeMap::new()).await
    }

    /// Creates an index that has these aliases from the start.
    pub async fn create_index_with(
        &self,
        mut config: IndexConfig,
        aliases: BTreeMap<String, Alias>,
    ) -> Result<Arc<Manifest>> {
        check_not_console(&config.name)?;
        ruskdb_split::complete(&mut config);
        // A bad definition is refused now rather than when the first
        // document arrives.
        settings::check_analysis(&config)?;
        ruskdb_split::DocMapper::check(&config)?;
        ruskdb_split::DocMapper::check_analyzers(&config)?;
        self.check_aliases(&config, &aliases).await?;
        self.pin_synonyms(&mut config).await?;
        let manifest = self.metastore.create_index(config).await?;
        let manifest = self.catch_up(manifest).await?;
        self.settle_aliases(&manifest, &aliases).await?;
        let config = &manifest.config;
        tracing::info!(index = %config.name, "index created");
        if ![PREFIX, FAILURES_PREFIX].iter().any(|prefix| config.name.starts_with(prefix)) {
            warnings::about_dots(settings::provided_name(config));
        }
        if config.name.starts_with('.') && !config.is_hidden() {
            warnings::warn(format!(
                "index name [{}] starts with a dot '.', in the next major version, index names starting with a \
                 dot are reserved for hidden indices and system indices",
                config.name
            ));
        }
        Ok(manifest)
    }

    /// Whether this node has heard of the index, and not of its deletion.
    pub(crate) fn is_known(&self, index: &str) -> bool {
        self.metastore.cached(index).is_some_and(|manifest| !manifest.deleted)
    }

    /// Whether nothing keeps an index from being used, as far as this node
    /// has heard.
    pub(crate) fn is_usable(&self, index: &str) -> bool {
        self.metastore.cached(index).is_none_or(|manifest| manifest.config.unusable.is_none())
    }

    /// Writes documents. An index that does not exist is created, if there is
    /// something to put into it and `may_create` says so.
    pub async fn write(
        &self,
        index: &str,
        docs: Arc<Vec<DocInput>>,
        may_create: bool,
    ) -> Result<Vec<ItemResult>> {
        self.write_on(index, docs, may_create, Terms::default()).await
    }

    pub async fn write_on(
        &self,
        index: &str,
        docs: Arc<Vec<DocInput>>,
        may_create: bool,
        terms: Terms<'_>,
    ) -> Result<Vec<ItemResult>> {
        let brings_document = |doc: &DocInput| match &doc.action {
            Action::Index | Action::Create => true,
            Action::Update(update) => update.upsert != Upsert::No,
            Action::Delete => false,
        };
        self.check_not_given_up(index).await?;
        if !self.is_known(index) && may_create && docs.iter().any(brings_document) {
            self.ensure_index(index).await?;
        }
        self.write_counted(index, docs, terms).await
    }

    async fn ensure_index(&self, index: &str) -> Result<()> {
        match self.manifest(index).await {
            Err(Error::NotFound(_)) => {}
            result => return result.map(|_| ()),
        }
        // Not in place of one that a data stream has lost.
        if self.metastore.streams(Duration::ZERO).await?.of(index).is_some() {
            return Err(Error::NotFound(format!("index [{index}]")));
        }
        match self.create_from(index, &Content::default(), true).await {
            // Someone else has just done it.
            Err(Error::AlreadyExists(_)) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    /// Deletes an index and its data. Once started this is seen through even
    /// if the caller goes away, which with many files may well happen.
    pub async fn delete_index(&self, index: &str) -> Result<()> {
        self.delete_index_and(index, WhileCopied::Refuse).await
    }

    /// The same for whoever cannot go back: neither a block nor a snapshot is
    /// in the way. What could be was to be [asked](Self::check_deletable)
    /// before.
    pub(crate) async fn delete_index_regardless(&self, index: &str) -> Result<()> {
        self.delete_index_and(index, WhileCopied::GoOn).await
    }

    async fn delete_index_and(&self, index: &str, while_copied: WhileCopied) -> Result<()> {
        let (node, index) = (self.clone(), index.to_string());
        let deletion = tokio::spawn(async move { node.delete_index_now(&index, while_copied).await });
        deletion.await.map_err(ruskdb_common::Error::internal)?
    }

    async fn delete_index_now(&self, index: &str, mut while_copied: WhileCopied) -> Result<()> {
        // Nothing below should see a name that cannot be an index. One whose
        // manifest is damaged can still be deleted.
        match self.metastore.refresh(index).await {
            Ok(manifest) if while_copied == WhileCopied::Refuse => manifest.check(Access::Delete)?,
            Ok(_) | Err(Error::Internal(_)) => {}
            Err(e) => return Err(e),
        }
        if self.take_out_of_stream(index, while_copied).await? {
            while_copied = WhileCopied::GoOn;
        }
        self.delete_exactly(index, None, while_copied).await?;
        self.forget_given_up(index).await;
        Ok(())
    }

    /// Refuses if one of these indexes may not be deleted now: somebody has
    /// blocked it, or a snapshot is being made of it. For whoever changes
    /// something else before.
    pub(crate) async fn check_deletable(&self, indexes: &[String]) -> Result<()> {
        let reading: Vec<_> = indexes.iter().map(|index| self.metastore.refresh(index)).collect();
        let mut reading = futures::stream::iter(reading).buffered(CHECKED_AT_ONCE);
        while let Some(read) = reading.next().await {
            match read {
                Ok(manifest) => manifest.check(Access::Delete)?,
                Err(Error::Internal(_) | Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.check_not_copied(indexes).await
    }

    /// Deletes an index that is in no stream, if it still is the one that is
    /// meant.
    pub(crate) async fn delete_exactly(
        &self,
        index: &str,
        uuid: Option<&str>,
        while_copied: WhileCopied,
    ) -> Result<()> {
        // Let writes that have arrived finish, so none of them fails.
        self.ingest.close_index(index).await;
        match self.metastore.delete_exactly(index, uuid, while_copied).await {
            Err(error) if is_copied(&error) && self.let_go(&[index.to_string()]).await? => {
                self.metastore.delete_exactly(index, uuid, while_copied).await?;
            }
            deleted => deleted?,
        }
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
        if let Err(error) = self.sweep_tasks().await {
            tracing::warn!(%error, "could not look through the records of tasks");
        }
        self.counters.retain(|name| self.is_known(name));
        let sets = self.metastore.synonym_sets(Duration::ZERO).await?;
        for name in self.metastore.list_names().await? {
            let removed = match self.metastore.manifest(&name, Duration::MAX).await {
                Ok(manifest) => {
                    if let Err(error) = self.follow_synonyms(&manifest, &sets).await {
                        tracing::warn!(index = name, %error, "index goes on with the synonyms it has");
                    }
                    self.metastore.remove_ended_pins(&name).await.map(|()| 0)
                }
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
        // After the pins that have ended, which name some as well.
        self.sweep_synonyms().await
    }

    /// The current manifest, read fresh from the bucket.
    pub async fn manifest(&self, index: &str) -> Result<Arc<Manifest>> {
        self.metastore.manifest(index, self.config.search.manifest_staleness).await
    }

    /// Ends what takes a while, so that nobody has to wait for it, and lets
    /// nothing of the kind begin.
    pub fn stop_tasks(&self) {
        self.tasks.stop();
    }

    /// Flushes pending writes. Call before the process exits.
    pub async fn shutdown(&self) {
        self.stop_tasks();
        self.tasks.stopped().await;
        self.ingest.shutdown().await;
    }
}
