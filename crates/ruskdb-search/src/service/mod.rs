//! Runs a search across the splits of an index.

mod capabilities;
mod contexts;
mod disk_usage;
mod elsewhere;
mod everywhere;
mod failures;
mod fielddata;
mod finish;
mod gather;
mod inner;
mod lookups;
mod maintenance;
mod nearest;
mod possible;
mod retrievers;
mod snapshot;
mod suggestions;
mod synonyms;
mod trial;
mod validate;
mod vectors;
mod vocabulary;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use parking_lot::Mutex;
use ruskdb_analysis::SynonymSets;
use ruskdb_common::{
    Error, FailedShard, FieldType, IndexConfig, KeptSource, MetricScripts, Problem, Result, StoredScripts,
};
use ruskdb_metastore::{
    Access, Alias, Aliases, Expand, Manifest, Metastore, Row, SplitMeta, Streams, Target, VersionsMeta,
    split_key,
};
use ruskdb_split::{
    DeletedDocs, DocMapper, MappedField, SplitCache, SplitDirectory, SplitNumbers, Versions, read_error,
};
use ruskdb_storage::Storage;
use serde_json::{Map, Value};
use tantivy::{Executor, Index, ReloadPolicy, Searcher};
use tokio::sync::OnceCell;

use self::everywhere::Everywhere;
use crate::aggs::{self, AggregationRules, MAX_BUCKETS};
use crate::leaf::SplitStats;
use crate::nested::levels::Levels;
use crate::query::constants::asks_index_name;
use crate::query::mishap::Mishap;
use crate::query::{Occasion, QueryBuilder, changes_with_time, has_fleeting_fields};
use crate::ranking::SortValue;
use crate::request::{RuntimeMappings, SearchRequest, SourceFilter, StoredFields, TrackTotal};
use crate::response::{Hit, SearchResponse};
use crate::restrict::IdHashes;
use crate::suggest::Vocabulary;
use crate::together::{Split, Together};
use crate::turn;

pub use capabilities::FieldsAsked;
pub use contexts::{KeepAlive, LONGEST_KEPT};
pub use disk_usage::{DiskUsage, FieldUsage};
pub use fielddata::{Fielddata, FielddataSizes};
pub use snapshot::Snapshot;
pub use trial::Trial;
pub use validate::{Validated, Validation};
pub use vectors::{Given, VectorsAsked, WordFilter};
pub use vocabulary::SuggestResponse;

/// The places between two values of a text field, unless its mapping says
/// otherwise.
const VALUE_GAP: usize = 100;

#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// What this node is called where a search tells who did what.
    pub node: String,
    /// How stale a cached manifest may be before it is revalidated. Writes
    /// made through the same node are visible immediately regardless.
    pub manifest_staleness: Duration,
    /// How long splits stay in the bucket after they have been replaced.
    pub retired_grace: Duration,
    /// Splits searched at once per request.
    pub split_concurrency: usize,
    /// Open split readers kept for reuse.
    pub max_open_splits: u64,
    /// Threads that search the segments of a split in parallel, shared by
    /// all requests.
    pub search_threads: usize,
    /// Split searches and hit fetches that may use a core at once, across
    /// all requests. More than the machine has cores only makes every
    /// request slower; the rest wait their turn, in arrival order.
    pub max_concurrent_searches: usize,
    /// Hits read from the bucket at once, across all requests. Each keeps a
    /// thread waiting, and those that are left serve every other search.
    pub max_remote_fetches: usize,
    /// Bucket reads issued at once while warming a cold query.
    pub warm_up_concurrency: usize,
    /// Download every live split into the block cache ahead of queries, so
    /// no query waits on the bucket. Needs a cache as large as the index.
    pub preload_splits: bool,
    /// Local disk copies of splits, read through memory mapping. Background
    /// maintenance fills it with the newest splits that fit.
    pub split_cache: Option<Arc<SplitCache>>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self {
            node: "ruskdb".into(),
            manifest_staleness: Duration::from_secs(1),
            retired_grace: Duration::from_secs(300),
            split_concurrency: cores * 2,
            max_open_splits: 4096,
            search_threads: cores,
            max_concurrent_searches: cores,
            max_remote_fetches: 256,
            warm_up_concurrency: 64,
            preload_splits: false,
            split_cache: None,
        }
    }
}

pub(crate) struct QueryContext {
    /// Another one each time a mapping or a setting has changed. `None` if a
    /// request brings fields of its own: what is found with them is not to be
    /// kept for others.
    pub number: Option<u64>,
    pub config: Arc<IndexConfig>,
    pub builder: Arc<QueryBuilder>,
    /// The same for nested objects, by their numbers, as if they were the
    /// documents. Only the context of documents has them.
    pub levels: Vec<Arc<QueryContext>>,
    /// Fields that sources are returned without unless they are asked for.
    pub long_fields: Vec<String>,
}

impl QueryContext {
    /// `sets` are the sets of synonyms that the index uses, if it uses any.
    fn new(config: &IndexConfig, sets: Option<SynonymSets>) -> Result<Self> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let number = LAST.fetch_add(1, Relaxed);
        let builder = Arc::new(match sets {
            Some(sets) => QueryBuilder::with_synonyms(config, sets)?,
            None => QueryBuilder::for_index(config)?,
        });
        let long = config.mapping.leaves().into_iter().filter(|leaf| crate::fetch::is_long(leaf.field.kind));
        let long: Vec<String> = match builder.mapper().system_fields() {
            Some(_) => long.map(|leaf| leaf.path).collect(),
            None => Vec::new(),
        };
        let levels = builder.mapper().levels().iter().filter_map(|level| {
            let config = IndexConfig { mapping: config.mapping.of_objects(&level.path), ..config.clone() };
            let inside = Self::with(number, config, builder.inside(&level.path)?.clone(), Vec::new());
            // Also those of objects further in, which are shown with these.
            let long = long.iter().filter(|name| level.has(name)).cloned().collect();
            Some(Arc::new(Self { long_fields: long, ..inside }))
        });
        let levels = levels.collect();
        Ok(Self { long_fields: long, ..Self::with(number, config.clone(), builder, levels) })
    }

    fn with(number: u64, config: IndexConfig, builder: Arc<QueryBuilder>, levels: Vec<Arc<Self>>) -> Self {
        let (config, long_fields) = (Arc::new(config), Vec::new());
        Self { number: Some(number), config, builder, levels, long_fields }
    }

    fn with_runtime(&self, definitions: &Map<String, Value>) -> Result<Self> {
        let builder = Arc::new(self.builder.with_runtime(definitions)?);
        let inside = builder.mapper().levels().iter().filter_map(|level| builder.inside(&level.path));
        let levels = self.levels.iter().zip(inside);
        let levels = levels.map(|(level, builder)| Arc::new(level.over(builder.clone(), Vec::new())));
        let levels = levels.collect();
        Ok(self.over(builder, levels))
    }

    fn over(&self, builder: Arc<QueryBuilder>, levels: Vec<Arc<Self>>) -> Self {
        let (config, long_fields) = (self.config.clone(), self.long_fields.clone());
        Self { number: None, config, builder, levels, long_fields }
    }

    /// A setting of the index that is a number, which may be given as text.
    pub fn number_setting(&self, name: &str, default: u64) -> u64 {
        match self.config.settings.get(name) {
            Some(Value::String(text)) => text.parse().unwrap_or(default),
            Some(value) => value.as_u64().unwrap_or(default),
            None => default,
        }
    }

    /// The places between two values of a field.
    pub fn value_gap(&self, field: &MappedField) -> usize {
        if field.field_type != FieldType::Text {
            return 0;
        }
        if !self.config.can_grow() {
            return 1;
        }
        let mapping = self.config.mapping.get(&field.stored_as);
        let given = mapping.and_then(|mapping| mapping.options.get("position_increment_gap"));
        given.and_then(Value::as_u64).map_or(VALUE_GAP, |gap| gap as usize)
    }

    /// The fields whose values are copied to this one.
    pub fn copied_to(&self, name: &str) -> impl Iterator<Item = &str> {
        self.builder.fields().copied_to(name)
    }
}

/// What to return of documents that are looked up by their ids.
#[derive(Debug, Clone, Default)]
pub struct Returned {
    /// The source, all or some of it.
    pub source: Option<Option<SourceFilter>>,
    /// The names of stored fields.
    pub stored: Vec<String>,
    /// See [`SearchRequest::force_synthetic_source`].
    pub force_synthetic_source: bool,
}

/// An open split: its reader, the directory under it (to switch it to a
/// local copy later), and statistics gathered from it so far.
#[derive(Clone)]
struct OpenSplit {
    searcher: Searcher,
    /// How many there were in the mapping when it was opened, those of
    /// nested objects included.
    num_fields: usize,
    directory: SplitDirectory,
    stats: Arc<SplitStats>,
    numbers: Arc<Numbers>,
}

/// The versions and sequence numbers in a split, which most searches do not
/// ask for.
struct Numbers {
    first_seq_no: u64,
    versions: Option<VersionsMeta>,
    opened: OnceCell<Arc<SplitNumbers>>,
}

/// The state of an index and the views of its splits.
type LiveSplits = (String, Arc<std::collections::HashSet<String>>);

/// What queries on an index need, and the manifest it was last used for.
type KnownContext = (Weak<Manifest>, Arc<QueryContext>);

/// Identifies the state of an index of a given name: which index of that
/// name it is, and its version.
fn state_of(manifest: &Manifest) -> String {
    format!("{}@{}", manifest.uuid, manifest.version)
}

struct Inner {
    storage: Storage,
    metastore: Metastore,
    config: SearchConfig,
    /// By [`SplitMeta::view`]. Splits and lists of what is deleted from them
    /// are immutable, so an open reader never goes stale.
    readers: moka::future::Cache<String, OpenSplit>,
    /// Views of live splits per index as of the manifest version last seen, to
    /// close readers of splits that have been merged away.
    live: Mutex<HashMap<String, LiveSplits>>,
    contexts: Mutex<HashMap<String, KnownContext>>,
    /// Aggregations over all of a split, by (view, aggregations).
    whole_aggs: moka::sync::Cache<(String, String), Arc<Vec<aggs::Partial>>>,
    /// Turns at the cores, see `SearchConfig::max_concurrent_searches`.
    cores: Arc<turn::Cores>,
    /// Turns at waiting for the bucket, see `SearchConfig::max_remote_fetches`.
    remote_fetches: Arc<tokio::sync::Semaphore>,
    /// Turns at building queries that take a while to build.
    slow_builds: tokio::sync::Semaphore,
    /// One pool for every split, so parallelism is bounded by cores and not
    /// by how many splits happen to be open.
    pool: Arc<rayon::ThreadPool>,
    /// Threads that only wait on the bucket, for warm-up reads. Kept apart
    /// from `pool` so waiting never takes a core from searching.
    io_pool: Arc<rayon::ThreadPool>,
    /// Terms already warmed, per split, so warm queries skip warm-up.
    warmed: moka::sync::Cache<(String, tantivy::Term, bool), ()>,
    /// Splits already downloaded into the block cache.
    preloaded: Mutex<std::collections::HashSet<String>>,
    /// Vocabularies by (index, field, state of the index).
    vocabularies: moka::future::Cache<(String, String, String), Arc<Vocabulary>>,
    id_hashes: IdHashes,
    /// How far scrolls have come, and what has been closed, by the key of
    /// the context.
    contexts_seen: moka::sync::Cache<String, contexts::Remembered>,
    metric_rules: OnceLock<Rule<MetricScripts>>,
    synonyms: Arc<synonyms::Analyzed>,
    aggregation_rules: OnceLock<Rule<AggregationRules>>,
    partial_rule: OnceLock<Rule<bool>>,
    keep_alive_rule: OnceLock<Rule<KeepAlive>>,
}

/// Finds out what a setting of the cluster is at the moment.
pub type Rule<T> = Box<dyn Fn() -> BoxFuture<'static, Result<T>> + Send + Sync>;

/// Which indexes a search is about: an expression, and how it is taken.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'a> {
    pub expression: &'a str,
    pub expand: Expand,
}

impl<'a> From<&'a str> for Scope<'a> {
    fn from(expression: &'a str) -> Self {
        Self { expression, expand: Expand::DOCUMENTS }
    }
}

impl<'a> From<&'a String> for Scope<'a> {
    fn from(expression: &'a String) -> Self {
        expression.as_str().into()
    }
}

/// An index a search is about, as it is now.
#[derive(Clone)]
struct Part {
    manifest: Arc<Manifest>,
    /// Only documents that match are to be seen.
    filter: Option<Arc<Value>>,
    /// Why it cannot be searched, if it is part of something that goes on
    /// and is not there any more. It keeps its number among the others.
    gone: Option<Problem>,
}

impl Part {
    fn failed(&self, problem: Problem) -> FailedShard {
        FailedShard::new(problem, &self.manifest.config.name, &self.manifest.uuid)
    }

    fn failure(&self) -> Option<FailedShard> {
        self.gone.clone().map(|gone| self.failed(gone))
    }
}

/// When a search takes place, and where it goes on.
#[derive(Clone, Copy)]
struct Moment<'a> {
    started: Instant,
    /// What `now` stands for, in nanoseconds since the epoch.
    now: i128,
    /// What the last hit of the page before was ranked by.
    after: Option<&'a [SortValue]>,
    /// The splits of all indexes, where scores go by them together.
    everywhere: Option<&'a Everywhere<'a>>,
    /// All indexes, where aggregations need to know what fields others have.
    others: &'a [Arc<QueryContext>],
    /// The lookups it is made for, if it is for any.
    behind: Option<elsewhere::Behind<'a>>,
    rules: AggregationRules,
}

impl Moment<'_> {
    fn begin() -> Self {
        Self {
            started: Instant::now(),
            now: crate::query::now(),
            after: None,
            everywhere: None,
            others: &[],
            behind: None,
            rules: AggregationRules::default(),
        }
    }
}

#[derive(Clone)]
pub struct SearchService {
    inner: Arc<Inner>,
}

fn join_err(e: tokio::task::JoinError) -> Error {
    Error::Internal(format!("search task failed: {e}"))
}

impl SearchService {
    pub fn new(storage: Storage, metastore: Metastore, config: SearchConfig) -> Self {
        let readers = moka::future::Cache::builder().max_capacity(config.max_open_splits).build();
        let cores = Arc::new(turn::Cores::new(config.max_concurrent_searches.max(1)));
        let remote_fetches = Arc::new(tokio::sync::Semaphore::new(config.max_remote_fetches.max(1)));
        let slow_builds = tokio::sync::Semaphore::new((config.max_concurrent_searches / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(config.search_threads.max(1))
            .thread_name(|i| format!("ruskdb-search-{i}"))
            .build()
            .expect("search thread pool");
        let io_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(config.warm_up_concurrency.max(1))
            .thread_name(|i| format!("ruskdb-io-{i}"))
            .build()
            .expect("io thread pool");
        Self {
            inner: Arc::new(Inner {
                storage,
                metastore,
                config,
                readers,
                live: Mutex::default(),
                contexts: Mutex::default(),
                whole_aggs: moka::sync::Cache::builder().max_capacity(10_000).build(),
                cores,
                remote_fetches,
                slow_builds,
                pool: Arc::new(pool),
                io_pool: Arc::new(io_pool),
                warmed: moka::sync::Cache::builder().max_capacity(200_000).build(),
                preloaded: Mutex::default(),
                vocabularies: moka::future::Cache::builder().max_capacity(64).build(),
                id_hashes: IdHashes::default(),
                contexts_seen: contexts::Remembered::cache(),
                metric_rules: OnceLock::new(),
                synonyms: Arc::default(),
                aggregation_rules: OnceLock::new(),
                partial_rule: OnceLock::new(),
                keep_alive_rule: OnceLock::new(),
            }),
        }
    }

    /// Restricts the scripts of scripted metrics, for good. Without rules any
    /// may run.
    pub fn restrict_metrics(&self, rules: Rule<MetricScripts>) {
        let _ = self.inner.metric_rules.set(rules);
    }

    /// Tells where to find the rules for aggregations, for good.
    pub fn rule_aggregations(&self, rules: Rule<AggregationRules>) {
        let _ = self.inner.aggregation_rules.set(rules);
    }

    /// Says, for good, how to find out whether a search that does not say so
    /// itself may answer although an index has failed. Without a rule it may.
    pub fn allow_parts(&self, rule: Rule<bool>) {
        let _ = self.inner.partial_rule.set(rule);
    }

    /// Says, for good, how to find out how long scrolls and points in time
    /// are kept. It is never more than [`LONGEST_KEPT`].
    pub fn limit_keep_alive(&self, rule: Rule<KeepAlive>) {
        let _ = self.inner.keep_alive_rule.set(rule);
    }

    /// Drops every open split reader and every local split copy, so the
    /// next search starts from the bucket. With `keep_local_files`, local
    /// copies are only set aside until [`resume_local`](Self::resume_local),
    /// which lets a benchmark alternate cold and warm runs without
    /// downloading the index each time.
    pub async fn clear_readers(&self, keep_local_files: bool) {
        if let Some(cache) = &self.inner.config.split_cache {
            match keep_local_files {
                true => cache.set_suspended(true),
                false => cache.clear(),
            }
        }
        self.inner.readers.invalidate_all();
        self.inner.readers.run_pending_tasks().await;
        self.inner.warmed.invalidate_all();
        self.inner.warmed.run_pending_tasks();
        self.inner.preloaded.lock().clear();
        self.inner.live.lock().clear();
    }

    /// Puts local split copies back in use and reopens readers on them.
    pub async fn resume_local(&self) {
        let Some(cache) = &self.inner.config.split_cache else { return };
        if cache.is_suspended() {
            cache.set_suspended(false);
            self.inner.readers.invalidate_all();
            self.inner.readers.run_pending_tasks().await;
        }
    }

    /// Runs [`prewarm`](Self::prewarm) for every index.
    pub async fn prewarm_all(&self) -> Result<usize> {
        let mut loaded = 0;
        for index in self.inner.metastore.list_indexes().await? {
            match self.prewarm(&index).await {
                Ok(opened) => loaded += opened,
                // Deleted meanwhile.
                Err(Error::NotFound(_)) => {}
                // One index in trouble does not concern the others.
                Err(Error::Internal(error)) => tracing::warn!(index, error, "prewarm failed"),
                Err(e) => return Err(e),
            }
        }
        Ok(loaded)
    }

    /// Forgets cached state for an index. Call when the index is deleted.
    pub fn forget_index(&self, index: &str) {
        self.inner.metastore.names_changed();
        self.inner.contexts.lock().remove(index);
        let views = self.inner.live.lock().remove(index);
        if let Some((_, views)) = views {
            self.forget_fielddata(&views);
        }
        if let Some(cache) = &self.inner.config.split_cache {
            cache.remove_index(index);
        }
    }

    /// Refuses a query that could not be run on an index like this, with these
    /// scripts in the cluster.
    pub fn check_query(
        &self,
        config: &IndexConfig,
        query: &Value,
        scripts: &Arc<StoredScripts>,
    ) -> Result<()> {
        let occasion = Occasion { scripts: scripts.clone(), ..Occasion::now() };
        QueryBuilder::new(DocMapper::new(config)?).build_on(query, &occasion).map(|_| ())
    }

    /// Closes readers of splits that left the index since the manifest
    /// version last seen. Searches already running keep theirs.
    async fn observe(&self, manifest: &Manifest) {
        let name = &manifest.config.name;
        let state = state_of(manifest);
        let previous = {
            let mut live = self.inner.live.lock();
            match live.get(name) {
                Some((seen, _)) if *seen == state => return,
                _ => {}
            }
            let views = Arc::new(manifest.splits.iter().map(SplitMeta::view).collect());
            live.insert(name.clone(), (state, views)).map(|(_, views)| views)
        };
        let Some(previous) = previous else { return };
        let now = self.inner.live.lock().get(name).map(|(_, views)| views.clone());
        let is_there = |view: &str| {
            let id = view.split('@').next().unwrap_or(view);
            manifest.splits.iter().any(|split| split.id == id)
        };
        let gone: HashSet<String> = previous.iter().filter(|view| !is_there(view)).cloned().collect();
        if !gone.is_empty() {
            self.forget_fielddata(&gone);
        }
        for view in previous.iter().filter(|view| now.as_ref().is_none_or(|now| !now.contains(*view))) {
            self.inner.readers.invalidate(view).await;
            // The data of a split that has only lost documents stays loaded.
            let id = view.split('@').next().unwrap_or(view);
            if !manifest.splits.iter().any(|s| s.id == id) {
                self.inner.preloaded.lock().remove(id);
            }
        }
    }

    /// What was made for an index as it is in `manifest`, if it still is.
    fn known_context(&self, manifest: &Arc<Manifest>) -> Option<Arc<QueryContext>> {
        let mut contexts = self.inner.contexts.lock();
        let (seen, ctx) = contexts.get_mut(&manifest.config.name)?;
        // Mappings may be large, and are rarely another one.
        if !std::ptr::eq(seen.as_ptr(), Arc::as_ptr(manifest)) {
            if *ctx.config != manifest.config {
                return None;
            }
            *seen = Arc::downgrade(manifest);
        }
        Some(ctx.clone())
    }

    async fn context(&self, manifest: &Arc<Manifest>) -> Result<Arc<QueryContext>> {
        if let Some(ctx) = self.known_context(manifest) {
            return Ok(ctx);
        }
        if !manifest.config.synonym_sets.is_empty() {
            return Box::pin(self.context_with_synonyms(manifest)).await;
        }
        let ctx = Arc::new(QueryContext::new(&manifest.config, None)?);
        let known = (Arc::downgrade(manifest), ctx.clone());
        self.inner.contexts.lock().insert(manifest.config.name.clone(), known);
        Ok(ctx)
    }

    /// The same with the runtime fields that a request brings along.
    async fn context_with(
        &self,
        manifest: &Arc<Manifest>,
        runtime: Option<&RuntimeMappings>,
    ) -> Result<Arc<QueryContext>> {
        let ctx = self.context(manifest).await?;
        let Some(definitions) = runtime.cloned() else { return Ok(ctx) };
        // Scripts take a while to compile.
        let _turn = self.inner.slow_builds.acquire().await.map_err(Error::internal)?;
        let made = tokio::task::spawn_blocking(move || ctx.with_runtime(&definitions));
        made.await.map_err(join_err)?.map(Arc::new)
    }

    /// The open reader of a split, with every field of `mapper`: one that was
    /// opened when the mapping had fewer is opened again.
    async fn reader(
        &self,
        index: &str,
        split: &SplitMeta,
        mapper: &Arc<DocMapper>,
        opened: &AtomicUsize,
    ) -> Result<OpenSplit> {
        for _ in 0..MAX_REOPENINGS {
            let known = self.reader_with(index, split, mapper, opened).await?;
            if known.num_fields >= mapper.num_fields() {
                return Ok(known);
            }
            self.inner.readers.invalidate(&split.view()).await;
        }
        Err(Error::Unavailable(format!("the mapping of [{index}] is changing too fast to search it")))
    }

    async fn reader_with(
        &self,
        index: &str,
        split: &SplitMeta,
        mapper: &Arc<DocMapper>,
        opened: &AtomicUsize,
    ) -> Result<OpenSplit> {
        let inner = &self.inner;
        let (mapper, num_fields) = (mapper.clone(), mapper.num_fields());
        inner
            .readers
            .try_get_with(split.view(), async {
                let key = split_key(index, &split.id);
                let local = inner.config.split_cache.as_ref().and_then(|cache| cache.get(index, &split.id));
                let directory = match local {
                    Some(local) if local.len() as u64 == split.size_bytes => {
                        SplitDirectory::open_local(inner.storage.clone(), &key, split.footer_offset, local)?
                    }
                    _ => {
                        opened.fetch_add(1, Relaxed);
                        SplitDirectory::open(
                            inner.storage.clone(),
                            &key,
                            split.size_bytes,
                            split.footer_offset,
                        )
                        .await?
                    }
                };
                let deletes = match &split.deletes {
                    Some(meta) => Some(inner.metastore.read_deletes(index, meta, DeletedDocs::read).await?),
                    None => None,
                };
                let pool = inner.pool.clone();
                let (searcher, stats, directory) = tokio::task::spawn_blocking(move || {
                    let err = |e: tantivy::TantivyError| read_error(e);
                    let directory = match deletes {
                        Some(deleted) => directory.with_deletes(&deleted)?,
                        None => directory,
                    };
                    let directory = directory.with_schema(mapper.schema())?;
                    let mut index = Index::open(directory.clone()).map_err(err)?;
                    // Tantivy hops onto the pool even for one segment,
                    // which costs more than a selective query takes.
                    if index.searchable_segment_ids().map_err(err)?.len() > 1 {
                        index.set_executor(Executor::ThreadPool(pool.clone()));
                    }
                    let reader =
                        index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(err)?;
                    let searcher = reader.searcher();
                    let mut split = Split::new(searcher.clone())?;
                    if let Some(levels) = Levels::open(&directory, &searcher, &mapper, Some(pool))? {
                        split = split.with(levels);
                    }
                    Ok::<_, Error>((searcher, Arc::new(SplitStats::of(split)), directory))
                })
                .await
                .map_err(join_err)??;
                let numbers = Arc::new(Numbers {
                    first_seq_no: split.first_seq_no,
                    versions: split.versions.clone(),
                    opened: OnceCell::new(),
                });
                Ok::<_, Error>(OpenSplit { searcher, num_fields, directory, stats, numbers })
            })
            .await
            .map_err(|e: Arc<Error>| (*e).clone())
    }

    /// How busy this node is with searches.
    pub fn load(&self) -> turn::Load {
        self.inner.cores.load()
    }

    /// Makes splits known to each other, see [`Together::open`].
    async fn open_together(
        &self,
        together: &Arc<Together>,
        splits: Vec<Arc<Split>>,
        others: Vec<Arc<Split>>,
        pool: &Arc<rayon::ThreadPool>,
        mishap: &Mishap,
    ) -> Result<()> {
        let (pool, mishap) = (pool.clone(), mishap.clone());
        if !together.looks_inside() {
            return together.open(splits, others, pool, mishap);
        }
        let together = together.clone();
        self.compute(move || together.open(splits, others, pool, mishap)).await?
    }

    /// A turn at keeping a thread waiting for the bucket. It goes with the
    /// work, which carries on when whoever asked for it has gone.
    async fn remote_turn(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        self.inner.remote_fetches.clone().acquire_owned().await.map_err(Error::internal)
    }

    /// Does `work` that keeps a core busy, once it is its turn. It carries on
    /// when whoever asked for it has gone, and so does the turn.
    async fn compute<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
        let cores = self.inner.cores.clone();
        let turn = cores.turn().await.map_err(Error::internal)?;
        tokio::task::spawn_blocking(move || turn::during(&cores, turn, work)).await.map_err(join_err)
    }

    /// The scripts of the cluster, if a request may call them by name.
    async fn scripts_if(&self, may_call: bool) -> Result<Arc<StoredScripts>> {
        match may_call {
            true => self.inner.metastore.registry().read(self.inner.config.manifest_staleness).await,
            false => Ok(Arc::default()),
        }
    }

    /// What else an index is called, if one of these queries asks for that:
    /// its aliases, and the stream it is in with those of the stream. What a
    /// stream could not take is not meant by its name.
    async fn other_names<'a>(
        &self,
        manifest: &Manifest,
        mut queries: impl Iterator<Item = &'a Value>,
    ) -> Result<Arc<[(String, bool)]>> {
        match queries.any(asks_index_name) {
            true => self.names_beside(manifest).await,
            false => Ok(Arc::default()),
        }
    }

    /// What else an index is called, and whether that name is hidden.
    async fn names_beside(&self, manifest: &Manifest) -> Result<Arc<[(String, bool)]>> {
        let registry = self.inner.metastore.registry();
        let staleness = self.inner.config.manifest_staleness;
        let (aliases, streams): (Arc<Aliases>, Arc<Streams>) = registry.read_both(staleness).await?;
        let index = &manifest.config.name;
        let known = |(name, alias): (&str, &Alias)| (name.to_string(), alias.is_hidden == Some(true));
        let of_data = streams
            .of(index)
            .filter(|(_, stream)| stream.row(Row::Data).iter().any(|backing| backing.index == *index));
        let of_stream = of_data.into_iter().flat_map(|(name, stream)| {
            let own = std::iter::once((name.to_string(), stream.hidden));
            own.chain(aliases.of(name, &stream.id).map(known))
        });
        Ok(aliases.of(index, &manifest.uuid).map(known).chain(of_stream).collect())
    }

    /// Which scripts the scripted metrics of a request may have, if it has
    /// any of these.
    async fn metric_scripts_if(&self, has_metrics: bool) -> Result<Arc<MetricScripts>> {
        Ok(Arc::new(match self.inner.metric_rules.get() {
            _ if !has_metrics => return Ok(Arc::default()),
            Some(rules) => rules().await?,
            None => MetricScripts::All,
        }))
    }

    async fn aggregation_rules(&self, aggs: Option<&Arc<aggs::Request>>) -> Result<AggregationRules> {
        match self.inner.aggregation_rules.get() {
            Some(rules) if aggs.is_some_and(|aggs| aggs.has_buckets) => {
                let rules = rules().await?;
                Ok(AggregationRules { most_buckets: rules.most_buckets.min(MAX_BUCKETS), ..rules })
            }
            _ => Ok(AggregationRules::default()),
        }
    }

    /// Whether nothing of the answer may be missing. To be asked once
    /// something is.
    async fn wants_all(&self, request: &SearchRequest) -> Result<bool> {
        match (request.all_or_nothing, self.inner.partial_rule.get()) {
            (Some(all), _) => Ok(all),
            (None, Some(rule)) => Ok(!rule().await?),
            (None, None) => Ok(false),
        }
    }

    /// The versions and sequence numbers in an open split of an index.
    async fn numbers(&self, index: &str, split: &OpenSplit) -> Result<Arc<SplitNumbers>> {
        let Numbers { first_seq_no, versions, opened } = &*split.numbers;
        let open = async || {
            let versions = match versions {
                None => Versions::default(),
                Some(VersionsMeta::Few(runs)) => Versions::from_runs(runs),
                Some(VersionsMeta::Listed(id)) => {
                    self.inner.metastore.read_list(index, id, Versions::from_bytes).await?
                }
            };
            let (first_seq_no, split) = (*first_seq_no, split.clone());
            let turn = match split.directory.is_local() {
                true => None,
                false => Some(self.remote_turn().await?),
            };
            tokio::task::spawn_blocking(move || {
                let _turn = turn;
                let segments = split.searcher.segment_readers();
                SplitNumbers::open(&split.directory, segments, first_seq_no, versions).map(Arc::new)
            })
            .await
            .map_err(join_err)?
        };
        opened.get_or_try_init(open).await.cloned()
    }

    /// Lets scripts read the versions and sequence numbers in a split, if any
    /// is going to.
    async fn number_scripts(&self, ctx: &QueryContext, mishap: &Mishap, split: &OpenSplit) -> Result<()> {
        if mishap.asks_numbers() {
            let fields = ctx.builder.fields();
            let numbers = self.numbers(&fields.index, split).await?;
            fields.numbers.learn(split.searcher.segment_readers(), &numbers);
        }
        Ok(())
    }

    pub async fn count(&self, scope: impl Into<Scope<'_>>, query: Option<serde_json::Value>) -> Result<u64> {
        let request = SearchRequest { query, size: 0, track_total: TrackTotal::Exact, ..Default::default() };
        Ok(self.search(scope, &request).await?.total)
    }

    /// Those of the documents with these ids that exist, by id. `source` says
    /// which fields of them to return, all or some; `None` returns no field.
    /// What another node has written is known `max_staleness` after it was
    /// acknowledged, and at once if that is zero.
    pub async fn documents(
        &self,
        index: &str,
        ids: Vec<String>,
        source: Option<Option<SourceFilter>>,
        max_staleness: Duration,
    ) -> Result<HashMap<String, Hit>> {
        let returned = Returned { source, ..Returned::default() };
        self.documents_with(index, ids, returned, max_staleness).await
    }

    /// Like [`documents`](Self::documents), with more to say about what to
    /// return.
    pub async fn documents_with(
        &self,
        index: &str,
        ids: Vec<String>,
        Returned { source, stored, force_synthetic_source }: Returned,
        max_staleness: Duration,
    ) -> Result<HashMap<String, Hit>> {
        // This is what makes searching it see the latest. It also knows no
        // index of a name that searching would take for a pattern.
        let manifest = self.inner.metastore.manifest(index, max_staleness).await?;
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        // A search is refused if it wants a part of what is not there. Here
        // the document is just returned without it.
        let source = source.filter(|_| KeptSource::of(&manifest.config) != KeptSource::Nothing);
        let mut request = SearchRequest {
            size: ids.len(),
            query: Some(serde_json::json!({ "ids": { "values": ids } })),
            include_source: source.is_some(),
            source_asked: source.is_some(),
            source_filter: source.flatten(),
            stored_fields: (!stored.is_empty())
                .then_some(StoredFields::Named { source: false, names: stored }),
            force_synthetic_source,
            about: true,
            ..Default::default()
        };
        loop {
            let response = self.search(index, &request).await?;
            // Several of one id, in an index from before ids were unique.
            // Then the last counts, so all of them are needed.
            match usize::try_from(response.total).map_err(Error::internal)? {
                total if total > request.size => request.size = total,
                _ => return Ok(response.hits.into_iter().map(|hit| (hit.id.clone(), hit)).collect()),
            }
        }
    }

    /// The indexes a search is about, see [`Metastore::resolve`].
    pub async fn resolve(&self, scope: impl Into<Scope<'_>>) -> Result<Vec<Target>> {
        let (scope, staleness) = (scope.into(), self.inner.config.manifest_staleness);
        self.inner.metastore.resolve(scope.expression, &scope.expand, staleness).await
    }

    /// The indexes a search is about with the version of each, and what
    /// aliases leave of them, as one string. Two searches that see the same
    /// string see the same data. `None` if that depends on the time.
    pub async fn versions(&self, scope: impl Into<Scope<'_>>) -> Result<Option<String>> {
        let (scope, staleness) = (scope.into(), self.inner.config.manifest_staleness);
        let mut out = String::new();
        for target in self.resolve(scope).await? {
            let found = self.inner.metastore.manifest_of(&target, &scope.expand, staleness).await?;
            let Some(manifest) = found else { continue };
            // What lookups show changes with other indexes.
            if has_fleeting_fields(&manifest.config.mapping) {
                return Ok(None);
            }
            out.push_str(&format!("{}@{};", target.index, state_of(&manifest)));
            if let Some(filter) = &target.filter {
                if changes_with_time(filter) {
                    return Ok(None);
                }
                out.push_str(&format!("{filter};"));
            }
        }
        Ok(Some(out))
    }

    /// Searches one index or several (see [`resolve`](Self::resolve)).
    /// Across indexes the hits are ranked together, totals add up and
    /// aggregations are merged, exactly as across the splits of one index.
    pub async fn search(
        &self,
        scope: impl Into<Scope<'_>>,
        request: &SearchRequest,
    ) -> Result<SearchResponse> {
        request.validate()?;
        let scope = scope.into();
        let request = &*request.unwrapped();
        let boosted = self.boosted(scope.expand, request).await?;
        let request = boosted.as_ref().unwrap_or(request);
        if let Some(pit) = &request.point_in_time {
            return self.search_at(pit, request).await;
        }
        let looked_up = self.looked_up(request, scope.expand).await?;
        let request = looked_up.as_ref().unwrap_or(request);
        let aggs = request.aggs.as_ref().map(aggs::Request::parse).transpose()?.map(Arc::new);
        let aggs = aggs.as_ref();
        self.settled(scope, || async {
            let moment = Moment::begin();
            // Both may have to ask the bucket.
            let (parts, rules) = tokio::try_join!(self.parts(scope), self.aggregation_rules(aggs))?;
            self.search_with(&parts, request, aggs, Moment { rules, ..moment }).await
        })
        .await
    }

    /// The request with the boosts given to aliases and patterns given to
    /// the indexes they stand for, if there are any. The first one for an
    /// index counts.
    async fn boosted(&self, expand: Expand, request: &SearchRequest) -> Result<Option<SearchRequest>> {
        if request.indices_boost.is_empty() {
            return Ok(None);
        }
        let mut boosts: Vec<(String, f32)> = Vec::new();
        for (name, boost) in &request.indices_boost {
            // `ignore_unavailable` does not excuse this.
            if in_another_cluster(name) {
                return Err(Error::invalid(format!(
                    "Cross-cluster calls are not supported in this context but remote indices were \
                     requested: [{name}]"
                )));
            }
            for target in self.resolve(Scope { expression: name, expand }).await? {
                // Also tells of a name that nothing has.
                let staleness = self.inner.config.manifest_staleness;
                self.inner.metastore.manifest_of(&target, &expand, staleness).await?;
                if !boosts.iter().any(|(known, _)| *known == target.index) {
                    boosts.push((target.index.clone(), *boost));
                }
            }
        }
        Ok(Some(SearchRequest { indices_boost: boosts, ..request.clone() }))
    }

    /// The indexes a search is about, as they are now.
    async fn parts(&self, scope: Scope<'_>) -> Result<Vec<Part>> {
        let targets = self.resolve(scope).await?;
        let (metastore, staleness) = (&self.inner.metastore, self.inner.config.manifest_staleness);
        let parts = futures::future::try_join_all(targets.iter().map(|target| async move {
            let found = metastore.manifest_of(target, &scope.expand, staleness).await?;
            let Some(manifest) = found else { return Ok::<_, Error>(None) };
            let gone = match &manifest.config.unusable {
                Some(_) => Some(manifest.unusable()),
                None => manifest.check(Access::Read).map(|()| None)?,
            };
            self.observe(&manifest).await;
            Ok(Some(Part { manifest, filter: target.filter.clone(), gone }))
        }))
        .await?;
        Ok(parts.into_iter().flatten().collect())
    }

    /// Runs a search again if it failed and the data has changed: its splits
    /// may have been removed under it, by deleting the index or by a merge on
    /// another node this one had not heard of.
    async fn settled<T, F>(&self, scope: Scope<'_>, run: impl Fn() -> F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let metastore = &self.inner.metastore;
        let targets = self.resolve(scope).await?;
        let known = |targets: &[Target]| -> Vec<Option<Arc<Manifest>>> {
            targets.iter().map(|target| metastore.cached(&target.index)).collect()
        };
        let before = known(&targets);
        let error = match run().await {
            Err(error @ (Error::Storage(_) | Error::Index(_) | Error::Internal(_))) => error,
            result => return result,
        };
        // What a pattern stands for may have changed as well.
        metastore.names_changed();
        let targets_now = match self.resolve(scope).await {
            Ok(targets) => targets,
            Err(e @ Error::NotFound(_)) => return Err(e),
            Err(_) => return Err(error),
        };
        for target in &targets_now {
            match metastore.refresh(&target.index).await {
                Ok(_) => {}
                Err(Error::NotFound(_)) if !target.named => metastore.names_changed(),
                Err(e @ Error::NotFound(_)) => return Err(e),
                Err(_) => return Err(error),
            }
        }
        let same = before.iter().zip(known(&targets)).all(|(before, now)| match (before, &now) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            _ => false,
        });
        if same && targets == targets_now { Err(error) } else { run().await }
    }
}

/// Times the reader of a split is opened again because the mapping has grown.
const MAX_REOPENINGS: usize = 8;

/// Whether `name` is `cluster:index`. In `index::part` and in names with
/// dates, colons mean something else.
fn in_another_cluster(name: &str) -> bool {
    let split = name.split_once(':').filter(|_| !name.contains('<'));
    split.is_some_and(|(cluster, rest)| !cluster.is_empty() && !rest.starts_with(':'))
}
