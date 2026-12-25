//! Runs a search across the splits of an index.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures::{StreamExt, TryStreamExt};
use parking_lot::Mutex;
use ruskdb_common::{Error, IndexConfig, Problem, Result};
use ruskdb_metastore::{Manifest, Metastore, SplitMeta, VersionsMeta, split_key};
use ruskdb_split::{
    DeletedDocs, DocMapper, DocNumbers, IGNORED_FIELD, Names, ROUTING_FIELD, SplitCache, SplitDirectory,
    SplitNumbers, Versions, read_error,
};
use ruskdb_storage::Storage;
use serde_json::Value;
use serde_json::value::RawValue;
use tantivy::schema::{Schema, Value as _};
use tantivy::{DocAddress, Executor, Index, ReloadPolicy, Searcher, TantivyDocument};
use tokio::sync::OnceCell;

use crate::aggs;
use crate::highlight::Highlighter;
use crate::leaf::{self, CountPlan, LeafRequest, LeafResponse, Ranking, SortValue, SplitStats};
use crate::query::QueryBuilder;
use crate::request::{About, Hit, SearchRequest, SearchResponse, SearchStats, SourceFilter, TrackTotal};
use crate::suggest::{self, Completion, Correction, Vocabulary};

#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// How stale a cached manifest may be before it is revalidated. Writes
    /// made through the same node are visible immediately regardless.
    pub manifest_staleness: Duration,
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
            manifest_staleness: Duration::from_secs(1),
            split_concurrency: cores * 2,
            max_open_splits: 4096,
            search_threads: cores,
            max_concurrent_searches: cores,
            warm_up_concurrency: 64,
            preload_splits: false,
            split_cache: None,
        }
    }
}

struct QueryContext {
    config: IndexConfig,
    builder: QueryBuilder,
}

/// An open split: its reader, the directory under it (to switch it to a
/// local copy later), and statistics gathered from it so far.
#[derive(Clone)]
struct OpenSplit {
    searcher: Searcher,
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
    contexts: Mutex<HashMap<String, Arc<QueryContext>>>,
    /// When the index names were last listed, and what they were.
    index_names: Mutex<Option<(Instant, Arc<Vec<String>>)>>,
    /// How often this node was told that the names changed.
    name_changes: AtomicU64,
    /// Aggregations over all of a split, by (view, aggregations).
    whole_aggs: moka::sync::Cache<(String, String), Arc<Vec<aggs::Partial>>>,
    /// Turns at the cores, see `SearchConfig::max_concurrent_searches`.
    cores: tokio::sync::Semaphore,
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
        let cores = tokio::sync::Semaphore::new(config.max_concurrent_searches.max(1));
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
                index_names: Mutex::new(None),
                name_changes: AtomicU64::new(0),
                whole_aggs: moka::sync::Cache::builder().max_capacity(10_000).build(),
                cores,
                slow_builds,
                pool: Arc::new(pool),
                io_pool: Arc::new(io_pool),
                warmed: moka::sync::Cache::builder().max_capacity(200_000).build(),
                preloaded: Mutex::default(),
                vocabularies: moka::future::Cache::builder().max_capacity(64).build(),
            }),
        }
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

    /// Lists the index names afresh for the next search that needs them.
    /// Call when an index is created.
    pub fn names_changed(&self) {
        let mut kept = self.inner.index_names.lock();
        self.inner.name_changes.fetch_add(1, Relaxed);
        *kept = None;
    }

    /// Forgets cached state for an index. Call when the index is deleted.
    pub fn forget_index(&self, index: &str) {
        self.names_changed();
        self.inner.contexts.lock().remove(index);
        self.inner.live.lock().remove(index);
        if let Some(cache) = &self.inner.config.split_cache {
            cache.remove_index(index);
        }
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
        for view in previous.iter().filter(|view| now.as_ref().is_none_or(|now| !now.contains(*view))) {
            self.inner.readers.invalidate(view).await;
            // The data of a split that has only lost documents stays loaded.
            let id = view.split('@').next().unwrap_or(view);
            if !manifest.splits.iter().any(|s| s.id == id) {
                self.inner.preloaded.lock().remove(id);
            }
        }
    }

    fn context(&self, manifest: &Manifest) -> Result<Arc<QueryContext>> {
        let name = &manifest.config.name;
        if let Some(ctx) = self.inner.contexts.lock().get(name)
            && ctx.config == manifest.config
        {
            return Ok(ctx.clone());
        }
        let builder = QueryBuilder::new(DocMapper::new(&manifest.config)?);
        let ctx = Arc::new(QueryContext { config: manifest.config.clone(), builder });
        self.inner.contexts.lock().insert(name.clone(), ctx.clone());
        Ok(ctx)
    }

    /// The open reader of a split, with every field of `schema`: one that was
    /// opened when the mapping had fewer is opened again.
    async fn reader(
        &self,
        index: &str,
        split: &SplitMeta,
        schema: &Schema,
        opened: &AtomicUsize,
    ) -> Result<OpenSplit> {
        for _ in 0..MAX_REOPENINGS {
            let known = self.reader_with(index, split, schema, opened).await?;
            if known.searcher.schema().num_fields() >= schema.num_fields() {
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
        schema: &Schema,
        opened: &AtomicUsize,
    ) -> Result<OpenSplit> {
        let inner = &self.inner;
        let schema = schema.clone();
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
                    let directory = directory.with_schema(&schema)?;
                    let mut index = Index::open(directory.clone()).map_err(err)?;
                    // Tantivy hops onto the pool even for one segment,
                    // which costs more than a selective query takes.
                    if index.searchable_segment_ids().map_err(err)?.len() > 1 {
                        index.set_executor(Executor::ThreadPool(pool));
                    }
                    let reader =
                        index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(err)?;
                    let searcher = reader.searcher();
                    let stats = SplitStats::new(searcher.clone())?;
                    Ok::<_, Error>((searcher, Arc::new(stats), directory))
                })
                .await
                .map_err(join_err)??;
                let numbers = Arc::new(Numbers {
                    first_seq_no: split.first_seq_no,
                    versions: split.versions.clone(),
                    opened: OnceCell::new(),
                });
                Ok::<_, Error>(OpenSplit { searcher, directory, stats, numbers })
            })
            .await
            .map_err(|e: Arc<Error>| (*e).clone())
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
            tokio::task::spawn_blocking(move || {
                let segments = split.searcher.segment_readers();
                SplitNumbers::open(&split.directory, segments, first_seq_no, versions).map(Arc::new)
            })
            .await
            .map_err(join_err)?
        };
        opened.get_or_try_init(open).await.cloned()
    }

    pub async fn count(&self, index: &str, query: Option<serde_json::Value>) -> Result<u64> {
        let request = SearchRequest { query, size: 0, track_total: TrackTotal::Exact, ..Default::default() };
        Ok(self.search(index, &request).await?.total)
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
        // This is what makes searching it see the latest. It also knows no
        // index of a name that searching would take for a pattern.
        self.inner.metastore.manifest(index, max_staleness).await?;
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut request = SearchRequest {
            size: ids.len(),
            query: Some(serde_json::json!({ "ids": { "values": ids } })),
            include_source: source.is_some(),
            source_filter: source.flatten(),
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

    /// The indexes an expression names: `a`, `a,b`, `prod-*`, `_all`, with
    /// `-name` or `-pattern` taking indexes back out. A plain name is
    /// returned as it is, whether or not the index exists.
    pub async fn resolve(&self, expression: &str) -> Result<Vec<String>> {
        if !expression.contains([',', '*']) && expression != "_all" {
            return Ok(vec![expression.to_string()]);
        }
        let all = self.index_names().await?;
        let mut chosen: Vec<String> = Vec::new();
        for part in expression.split(',').map(str::trim).filter(|part| !part.is_empty()) {
            let (exclude, pattern) = match part.strip_prefix('-') {
                Some(pattern) => (true, pattern),
                None => (false, part),
            };
            let matching: Vec<String> = match pattern {
                "_all" | "*" => all.to_vec(),
                pattern if pattern.contains('*') => {
                    all.iter().filter(|name| glob(pattern, name)).cloned().collect()
                }
                name => {
                    // It may be newer than the listing.
                    if !all.iter().any(|known| known == name) {
                        match self.inner.metastore.manifest(name, self.inner.config.manifest_staleness).await
                        {
                            Ok(_) | Err(Error::Internal(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    vec![name.to_string()]
                }
            };
            if exclude {
                chosen.retain(|name| !matching.contains(name));
            } else {
                for name in matching {
                    if !chosen.contains(&name) {
                        chosen.push(name);
                    }
                }
            }
        }
        Ok(chosen)
    }

    /// The indexes an expression names with the version of each, as one
    /// string. Two searches that see the same string see the same data.
    pub async fn versions(&self, expression: &str) -> Result<String> {
        let mut out = String::new();
        for name in self.resolve(expression).await? {
            let staleness = self.inner.config.manifest_staleness;
            match self.inner.metastore.manifest(&name, staleness).await {
                Ok(manifest) => out.push_str(&format!("{name}@{};", state_of(&manifest))),
                Err(Error::NotFound(_)) if !names_exactly(expression, &name) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Every index name, listed from the bucket at most every few seconds.
    async fn index_names(&self) -> Result<Arc<Vec<String>>> {
        if let Some((listed, names)) = &*self.inner.index_names.lock()
            && listed.elapsed() < INDEX_NAMES_TTL
        {
            return Ok(names.clone());
        }
        let changes = self.inner.name_changes.load(Relaxed);
        let names = Arc::new(self.inner.metastore.list_indexes().await?);
        let mut kept = self.inner.index_names.lock();
        // Not if a name came or went meanwhile: it may have been listed before.
        if self.inner.name_changes.load(Relaxed) == changes {
            *kept = Some((Instant::now(), names.clone()));
        }
        Ok(names)
    }

    /// Searches one index or several (see [`resolve`](Self::resolve)).
    /// Across indexes the hits are ranked together, totals add up and
    /// aggregations are merged, exactly as across the splits of one index.
    pub async fn search(&self, index: &str, request: &SearchRequest) -> Result<SearchResponse> {
        self.settled(index, || self.search_once(index, request)).await
    }

    /// Runs a search again if it failed and the data has changed: its splits
    /// may have been removed under it, by deleting the index or by a merge on
    /// another node this one had not heard of.
    async fn settled<T, F>(&self, expression: &str, run: impl Fn() -> F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let names = self.resolve(expression).await?;
        let known = |names: &[String]| -> Vec<Option<Arc<Manifest>>> {
            names.iter().map(|name| self.inner.metastore.cached(name)).collect()
        };
        let before = known(&names);
        let error = match run().await {
            Err(error @ (Error::Storage(_) | Error::Index(_) | Error::Internal(_))) => error,
            result => return result,
        };
        // What a pattern stands for may have changed as well.
        self.names_changed();
        let names_now = match self.resolve(expression).await {
            Ok(names) => names,
            Err(e @ Error::NotFound(_)) => return Err(e),
            Err(_) => return Err(error),
        };
        for name in &names_now {
            match self.inner.metastore.refresh(name).await {
                Ok(_) => {}
                Err(Error::NotFound(_)) if !names_exactly(expression, name) => self.names_changed(),
                Err(e @ Error::NotFound(_)) => return Err(e),
                Err(_) => return Err(error),
            }
        }
        let same = before.iter().zip(known(&names)).all(|(before, now)| match (before, &now) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            _ => false,
        });
        if same && names == names_now { Err(error) } else { run().await }
    }

    async fn search_once(&self, index: &str, request: &SearchRequest) -> Result<SearchResponse> {
        let started = Instant::now();
        let names = self.resolve(index).await?;
        let single = names.len() == 1;
        let aggs = request.aggs.as_ref().map(aggs::Request::parse).transpose()?.map(Arc::new);
        let aggs = aggs.as_ref();
        let outcomes = futures::future::try_join_all(names.iter().map(|name| async move {
            match self.gather(name, request, aggs, single, started).await {
                // A pattern matches what there is. An index deleted since the
                // names were listed is not missing, only gone.
                Err(Error::NotFound(_))
                    if !names_exactly(index, name)
                        && self.inner.metastore.cached(name).is_none_or(|m| m.deleted) =>
                {
                    Ok(None)
                }
                result => result.map(Some),
            }
        }))
        .await?;
        let mut gathered = Vec::with_capacity(outcomes.len());
        for outcome in outcomes.into_iter().flatten() {
            match outcome {
                Outcome::Done(response) => return Ok(response),
                Outcome::Gathered(found) => gathered.push(*found),
            }
        }
        self.finish(gathered, request, aggs, started).await
    }

    /// Searches the splits of one index and returns its candidates for the
    /// page, unfetched. With `shortcuts`, answers that need no merging with
    /// other indexes are returned finished.
    async fn gather(
        &self,
        index: &str,
        request: &SearchRequest,
        aggs: Option<&Arc<aggs::Request>>,
        shortcuts: bool,
        started: Instant,
    ) -> Result<Outcome> {
        let inner = &self.inner;
        let manifest = inner.metastore.manifest(index, inner.config.manifest_staleness).await?;
        let ctx = self.context(&manifest)?;
        self.observe(&manifest).await;
        let mut stats = SearchStats { splits_total: manifest.splits.len(), ..Default::default() };

        // Validate everything before touching a split, so a bad request
        // fails the same way on an empty index as on a full one.
        let query = match &request.query {
            Some(dsl) if crate::limits::takes_a_while(dsl) => {
                // Among themselves they queue; other searches go ahead.
                let _turn = inner.slow_builds.acquire().await.map_err(Error::internal)?;
                let (ctx, dsl) = (ctx.clone(), dsl.clone());
                tokio::task::spawn_blocking(move || ctx.builder.build(&dsl)).await.map_err(join_err)??
            }
            Some(dsl) => ctx.builder.build(dsl)?,
            None => Box::new(tantivy::query::AllQuery),
        };
        let ranking = match &request.sort {
            None => Ranking::Score,
            Some(sort) => {
                let field_type = sortable(ctx.builder.mapper(), index, &sort.field)?;
                Ranking::Field { name: sort.field.clone(), field_type, descending: sort.descending }
            }
        };
        let aggs = match aggs {
            Some(aggs) => {
                let (config, builder) = (&ctx.config, &ctx.builder);
                let binding = aggs::Binding { index, config, builder, now: now_nanos() };
                Some(Arc::new(aggs.bind(&binding, shortcuts)?))
            }
            None => None,
        };

        let match_all = request.is_match_all();
        // Counting everything needs no I/O: the manifest knows.
        if match_all && request.size == 0 && aggs.is_none() {
            stats.splits_pruned = stats.splits_total;
            return Ok(Outcome::Gathered(Box::new(Gathered {
                index: index.to_string(),
                ctx,
                ranking,
                aggs,
                candidates: Vec::new(),
                searchers: HashMap::new(),
                parts: Vec::new(),
                total: manifest.num_docs(),
                capped: false,
                stats,
            })));
        }
        // Per-term counts over everything come from the term dictionaries.
        if shortcuts
            && match_all
            && request.size == 0
            && let Some(aggs_json) = &request.aggs
            && let Some(plan) = TermsFromDictionary::detect(aggs_json, ctx.builder.mapper())
        {
            return Ok(Outcome::Done(
                self.terms_from_dictionary(index, &manifest, plan, stats, started).await?,
            ));
        }

        let bounds = match (&request.query, &ctx.config.timestamp_field) {
            // Bounds in a format of the field's own may mean something else.
            (Some(dsl), Some(field))
                if ctx.config.mapping.get(field).is_some_and(|field| field.text("format").is_none()) =>
            {
                crate::query::time_bounds(dsl, field)
            }
            _ => (None, None),
        };
        let needs_all = aggs.as_ref().is_some_and(|aggs| aggs.request.needs_all_splits);
        // Owned, so the fan-out futures below borrow nothing from this frame.
        let mut splits: Vec<SplitMeta> = manifest
            .splits
            .iter()
            .filter(|split| needs_all || overlaps(split.time_range, bounds))
            .cloned()
            .collect();

        let top_k = request.from + request.size;
        let count = match &request.query {
            // Every document matches, so the manifest has the total.
            _ if match_all && aggs.is_none() => CountPlan::Skip,
            Some(dsl) => ctx.builder.count_plan(dsl),
            None => CountPlan::Query { separate: leaf::Separate::Never },
        };
        let known_total =
            matches!(count, CountPlan::Skip).then(|| splits.iter().map(|s| s.num_docs).sum::<u64>());
        let leaf_request = Arc::new(LeafRequest {
            query,
            top_k,
            ranking: ranking.clone(),
            aggs: aggs.clone(),
            only_split: splits.len() == 1,
            count,
            counted: Default::default(),
            count_limit: match request.track_total {
                TrackTotal::Exact => None,
                TrackTotal::UpTo(limit) => Some(limit),
            },
        });
        let opened = Arc::new(AtomicUsize::new(0));
        // Aggregations over every document of a split depend on nothing
        // but the split and what is deleted from it: computed once, kept.
        let whole_aggs: Option<String> = match (&request.aggs, &aggs) {
            (Some(json), Some(aggs)) if match_all && top_k == 0 && !aggs.request.is_fleeting => {
                Some(format!("{json}{}{}", aggs.reading(), shortcuts && splits.len() == 1))
            }
            _ => None,
        };
        let run = |i: usize, split: SplitMeta| {
            let whole_aggs = whole_aggs.clone();
            let leaf_request = leaf_request.clone();
            let opened = opened.clone();
            let service = self.clone();
            let index = index.to_string();
            let ctx = ctx.clone();
            async move {
                let schema = ctx.builder.mapper().schema();
                let open = service.reader(&index, &split, schema, &opened).await?;
                let blocking = open.clone();
                let inner = service.inner.clone();
                let split_id = split.id.clone();
                let single_valued = match &leaf_request.count {
                    CountPlan::TermSum { field, .. } => split.is_single_valued(field),
                    _ => false,
                };
                let kept = whole_aggs.map(|aggs| (split.view(), aggs));
                if let Some(key) = &kept
                    && let Some(aggs) = service.inner.whole_aggs.get(key)
                {
                    let response = LeafResponse {
                        total: split.num_docs,
                        total_capped: false,
                        hits: Vec::new(),
                        aggs: Some((*aggs).clone()),
                    };
                    return Ok((i, open, response));
                }
                let _turn = service.inner.cores.acquire().await.map_err(Error::internal)?;
                let response = tokio::task::spawn_blocking(move || {
                    // A local split has nothing to fetch ahead of the query.
                    if !blocking.directory.is_local() {
                        let searcher = &blocking.searcher;
                        leaf::warm_up(searcher, &*leaf_request.query, &inner.io_pool, &|term, positions| {
                            let key = (split_id.clone(), term.clone(), positions);
                            if inner.warmed.contains_key(&key) {
                                return false;
                            }
                            inner.warmed.insert(key, ());
                            true
                        });
                    }
                    leaf::search(&blocking.stats, &leaf_request, &inner.pool, single_valued)
                })
                .await
                .map_err(join_err)??;
                if let (Some(key), Some(aggs)) = (kept, &response.aggs) {
                    service.inner.whole_aggs.insert(key, Arc::new(aggs.clone()));
                }
                Ok::<_, Error>((i, open, response))
            }
        };

        // "Newest N" (or oldest) over everything: the total is known and the
        // manifest says which splits hold the extreme timestamps, so read
        // splits best-first and stop once no remaining split can improve the
        // page. Usually that is one split, however large the index is.
        let time_sorted = match (&ranking, &ctx.config.timestamp_field) {
            (Ranking::Field { name, descending, .. }, Some(ts)) if name == ts && known_total.is_some() => {
                Some(*descending)
            }
            _ => None,
        };
        let leaves: Vec<(usize, OpenSplit, LeafResponse)> = match time_sorted {
            Some(descending) => {
                // Best bound first; splits without a recorded range cannot
                // be skipped, so they go first.
                splits.sort_by_key(|s| match s.time_range {
                    None => (0, 0),
                    Some((min, max)) => (1, if descending { -(max as i128) } else { min as i128 }),
                });
                let mut leaves: Vec<(usize, OpenSplit, LeafResponse)> = Vec::new();
                let mut kth: Option<i64> = None;
                let mut next = 0;
                let mut wave = 1;
                while next < splits.len() {
                    let beatable = |split: &SplitMeta| match (kth, split.time_range) {
                        (Some(kth), Some((min, max))) => {
                            if descending {
                                max >= kth
                            } else {
                                min <= kth
                            }
                        }
                        _ => true,
                    };
                    if !beatable(&splits[next]) {
                        break;
                    }
                    let end = (next + wave).min(splits.len());
                    let batch: Vec<_> = (next..end).filter(|&i| beatable(&splits[i])).collect();
                    let found: Vec<_> =
                        futures::future::try_join_all(batch.into_iter().map(|i| run(i, splits[i].clone())))
                            .await?;
                    leaves.extend(found);
                    next = end;
                    wave *= 2;
                    // The k-th best timestamp held so far, once k are held.
                    let mut values: Vec<i64> = leaves
                        .iter()
                        .flat_map(|(_, _, leaf)| leaf.hits.iter())
                        .filter_map(|(value, _)| match value {
                            SortValue::Date(Some(micros)) => Some(*micros),
                            _ => None,
                        })
                        .collect();
                    if values.len() >= top_k && top_k > 0 {
                        values.sort_unstable();
                        kth = Some(if descending { values[values.len() - top_k] } else { values[top_k - 1] });
                    }
                }
                leaves
            }
            None => {
                futures::stream::iter(splits.iter().cloned().enumerate())
                    .map(|(i, split)| run(i, split))
                    .buffer_unordered(inner.config.split_concurrency.max(1))
                    .try_collect()
                    .await?
            }
        };
        stats.splits_searched = leaves.len();
        stats.splits_pruned = stats.splits_total - leaves.len();
        stats.splits_opened = opened.load(Relaxed);

        // Merge: totals add, aggregations merge, hits are re-ranked globally.
        let mut total = 0u64;
        let mut parts: Vec<Vec<aggs::Partial>> = Vec::new();
        let mut candidates: Vec<(SortValue, usize, DocAddress)> = Vec::new();
        let mut searchers: HashMap<usize, OpenSplit> = HashMap::new();
        let mut capped = false;
        if let Some(known) = known_total {
            total = known;
        }
        for (i, searcher, leaf) in leaves {
            total += leaf.total;
            capped |= leaf.total_capped;
            if let (Some(aggs), Some(mut found)) = (&aggs, leaf.aggs) {
                aggs.request.stamp(&mut found, |found| found.split = i as u32);
                parts.push(found);
            }
            candidates.extend(leaf.hits.into_iter().map(|(value, doc)| (value, i, doc)));
            searchers.insert(i, searcher);
        }
        let parts = match &aggs {
            Some(aggs) => aggs.request.merge(parts)?,
            None => Vec::new(),
        };
        Ok(Outcome::Gathered(Box::new(Gathered {
            index: index.to_string(),
            ctx,
            ranking,
            aggs,
            candidates,
            searchers,
            parts,
            total,
            capped,
            stats,
        })))
    }

    /// Ranks the candidates of every index together, fetches the page and
    /// finishes the aggregations.
    async fn finish(
        &self,
        mut gathered: Vec<Gathered>,
        request: &SearchRequest,
        aggs: Option<&Arc<aggs::Request>>,
        started: Instant,
    ) -> Result<SearchResponse> {
        let Some(first) = gathered.first() else {
            // The expression named no index: nothing matches.
            return Ok(SearchResponse {
                took: started.elapsed(),
                total: 0,
                total_is_lower_bound: false,
                max_score: None,
                hits: Vec::new(),
                aggregations: aggs.map(|_| serde_json::json!({})),
                stats: SearchStats::default(),
            });
        };
        let ranking = first.ranking.clone();
        if let Some(other) = gathered.iter().find(|g| g.ranking != ranking) {
            return Err(Error::InvalidRequest(format!(
                "sort field has different types in [{}] and [{}]",
                first.index, other.index
            )));
        }
        let descending = ranking.descending();
        let mut stats = SearchStats::default();
        let (mut total, mut capped) = (0u64, false);
        let mut parts: Vec<Vec<aggs::Partial>> = Vec::new();
        // (value, which index, which of its splits, document).
        let mut candidates: Vec<(SortValue, usize, usize, DocAddress)> = Vec::new();
        for (at, found) in gathered.iter_mut().enumerate() {
            total += found.total;
            capped |= found.capped;
            stats.splits_total += found.stats.splits_total;
            stats.splits_pruned += found.stats.splits_pruned;
            stats.splits_searched += found.stats.splits_searched;
            stats.splits_opened += found.stats.splits_opened;
            if let Some(aggs) = aggs {
                let mut own = std::mem::take(&mut found.parts);
                aggs.stamp(&mut own, |found| found.index = at as u32);
                parts.push(own);
            }
            candidates.extend(found.candidates.drain(..).map(|(value, split, doc)| (value, at, split, doc)));
        }
        // Ties break on index, split and document order, so paging is stable.
        candidates
            .sort_by(|a, b| a.0.rank(&b.0, descending).then_with(|| (a.1, a.2, a.3).cmp(&(b.1, b.2, b.3))));
        let max_score = match (&ranking, candidates.first()) {
            (Ranking::Score, Some((SortValue::Score(score), ..))) => Some(*score),
            _ => None,
        };
        let page: Vec<(SortValue, usize, usize, DocAddress)> =
            candidates.into_iter().skip(request.from).take(request.size).collect();

        // Fetch each index's share of the page with its own mapping, then
        // put the hits back in rank order.
        let returning = Returning::of(request);
        let mut hits: Vec<Option<Hit>> = page.iter().map(|_| None).collect();
        for (at, found) in gathered.iter().enumerate() {
            let places: Vec<usize> = (0..page.len()).filter(|&i| page[i].1 == at).collect();
            if places.is_empty() {
                continue;
            }
            let share: Vec<(SortValue, usize, DocAddress)> =
                places.iter().map(|&i| (page[i].0.clone(), page[i].2, page[i].3)).collect();
            let highlighter = request
                .highlight
                .as_ref()
                .map(|spec| Arc::new(Highlighter::new(&found.ctx.builder, spec, request.query.as_ref())));
            let fetched = self
                .fetch(&found.ctx, &found.searchers, share, returning.clone(), &ranking, highlighter)
                .await?;
            for (place, mut hit) in places.into_iter().zip(fetched) {
                hit.index = found.index.clone();
                hits[place] = Some(hit);
            }
        }
        let hits: Vec<Hit> = hits.into_iter().flatten().collect();

        let aggregations = match aggs {
            Some(aggs) => {
                let bound: Vec<&aggs::Bound> = gathered.iter().filter_map(|g| g.aggs.as_deref()).collect();
                let mut answers = aggs.finish(aggs.merge(parts)?, &bound)?;
                self.fetch_for(aggs, &mut answers, &gathered, request).await?;
                Some(answers.render(request.typed_keys))
            }
            None => None,
        };

        // Counting stopped once the splits together had counted the limit.
        // Report the limit itself, as Elasticsearch does: "at least 10,000".
        if let (true, TrackTotal::UpTo(limit)) = (capped, request.track_total) {
            total = limit.max(hits.len() as u64);
        }
        Ok(SearchResponse {
            took: started.elapsed(),
            total,
            total_is_lower_bound: capped,
            max_score,
            hits,
            aggregations,
            stats,
        })
    }

    /// Loads the documents that are part of aggregations.
    async fn fetch_for(
        &self,
        aggs: &aggs::Request,
        answers: &mut aggs::Answers,
        gathered: &[Gathered],
        request: &SearchRequest,
    ) -> Result<()> {
        // By aggregation and index, as those share how documents are shown.
        let mut shares: BTreeMap<(usize, u32), Vec<aggs::Found>> = BTreeMap::new();
        let mut count = 0;
        answers.each_hits(&mut |hits| {
            for (found, _) in &hits.list {
                count += 1;
                shares.entry((hits.number, found.index)).or_default().push(found.clone());
            }
        });
        if count > MAX_AGGREGATED_HITS {
            return Err(Error::InvalidRequest(format!(
                "the aggregations would return [{count}] documents, which is more than [{MAX_AGGREGATED_HITS}]"
            )));
        }
        let mut loaded: HashMap<(usize, u32, u32, u32, u32), Value> = HashMap::new();
        for ((number, index), share) in shares {
            let (Some(from), Some(shown)) = (gathered.get(index as usize), aggs.fetch(number)) else {
                continue;
            };
            let highlighter = shown
                .highlight
                .as_ref()
                .map(|spec| Arc::new(Highlighter::new(&from.ctx.builder, spec, request.query.as_ref())));
            let returning = Returning {
                source: shown.source.clone().map(Arc::new),
                include_source: shown.include_source,
                about: false,
            };
            let page = share.iter().map(|found| {
                let score = SortValue::Score(found.score.unwrap_or_default());
                (score, found.split as usize, DocAddress::new(found.segment, found.doc))
            });
            let hits = self
                .fetch(&from.ctx, &from.searchers, page.collect(), returning, &Ranking::Score, highlighter)
                .await?;
            for (found, hit) in share.into_iter().zip(hits) {
                let place = (number, index, found.split, found.segment, found.doc);
                loaded.insert(place, aggs::hit_json(&found, &from.index, hit));
            }
        }
        answers.each_hits(&mut |hits| {
            for (found, json) in &mut hits.list {
                let place = (hits.number, found.index, found.split, found.segment, found.doc);
                // The same document may be in several buckets.
                *json = loaded.get(&place).cloned();
            }
        });
        Ok(())
    }

    /// Loads `_id` and `_source` for the final page only.
    async fn fetch(
        &self,
        ctx: &Arc<QueryContext>,
        searchers: &HashMap<usize, OpenSplit>,
        page: Vec<(SortValue, usize, DocAddress)>,
        Returning { source, include_source, about }: Returning,
        ranking: &Ranking,
        highlighter: Option<Arc<Highlighter>>,
    ) -> Result<Vec<Hit>> {
        type Loaded = (String, Option<Box<RawValue>>, Option<Value>);
        fn load(
            ctx: &QueryContext,
            searcher: &Searcher,
            address: DocAddress,
            include_source: bool,
            filter: Option<&SourceFilter>,
            highlighter: Option<&Highlighter>,
        ) -> Result<Loaded> {
            let mapper = ctx.builder.mapper();
            let doc: TantivyDocument = searcher.doc(address).map_err(read_error)?;
            let text = |field| doc.get_first(field).and_then(|v| v.as_str()).map(str::to_owned);
            let id = text(mapper.id_field()).unwrap_or_default();
            let raw = text(mapper.source_field());
            let wants_fields = include_source && filter.is_some();
            let Some(raw) = raw else { return Ok((id, None, None)) };
            if highlighter.is_none() && !wants_fields {
                let source = include_source
                    .then(|| RawValue::from_string(raw))
                    .transpose()
                    .map_err(Error::internal)?;
                return Ok((id, source, None));
            }
            // Split the document into its top-level fields without parsing
            // their values: a product is mostly long text that is searched
            // but not shown, and parsing it all cost more than finding it.
            let fields: BTreeMap<String, &RawValue> = serde_json::from_str(&raw).unwrap_or_default();
            let highlight = highlighter.and_then(|highlighter| {
                let mut wanted = serde_json::Map::new();
                for key in highlighter.source_keys(&ctx.builder) {
                    if let Some(value) = fields.get(&key).and_then(|raw| serde_json::from_str(raw.get()).ok())
                    {
                        wanted.insert(key, value);
                    }
                }
                highlighter.highlight(&ctx.builder, &Value::Object(wanted))
            });
            let source = match (include_source, filter) {
                (true, Some(filter)) if filter.is_flat() => Some(filter.pick(&fields)?),
                (true, Some(filter)) => Some(filter.apply_to_text(&raw)?),
                (true, None) => {
                    drop(fields);
                    Some(RawValue::from_string(raw).map_err(Error::internal)?)
                }
                _ => None,
            };
            Ok((id, source, highlight))
        }

        let about: Vec<Option<About>> = if about {
            let documents: Vec<(usize, DocAddress)> =
                page.iter().map(|(_, split, address)| (*split, *address)).collect();
            let mut splits = HashMap::new();
            for (split, _) in &documents {
                if !splits.contains_key(split) {
                    let open = &searchers[split];
                    let numbers = self.numbers(&ctx.config.name, open).await?;
                    splits.insert(*split, (open.searcher.clone(), numbers));
                }
            }
            let about = tokio::task::spawn_blocking(move || about_all(&splits, &documents));
            about.await.map_err(join_err)??.into_iter().map(Some).collect()
        } else {
            page.iter().map(|_| None).collect()
        };
        let targets: Vec<(Searcher, DocAddress, bool)> = page
            .iter()
            .map(|(_, split, address)| {
                let open = &searchers[split];
                (open.searcher.clone(), *address, open.directory.is_local())
            })
            .collect();
        let loaded: Vec<Loaded> = if targets.iter().all(|(_, _, local)| *local) {
            // Everything is in local memory: one hop, no waiting on anything.
            let _turn = self.inner.cores.acquire().await.map_err(Error::internal)?;
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || {
                targets
                    .iter()
                    .map(|(searcher, address, _)| {
                        load(
                            &ctx,
                            searcher,
                            *address,
                            include_source,
                            source.as_deref(),
                            highlighter.as_deref(),
                        )
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await
            .map_err(join_err)??
        } else {
            // One task per document: each load is an independent read from
            // the split, so on a cold cache they wait on the bucket
            // concurrently instead of one after another.
            let fetches = targets.into_iter().map(|(searcher, address, _)| {
                let ctx = ctx.clone();
                let highlighter = highlighter.clone();
                let source = source.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        load(
                            &ctx,
                            &searcher,
                            address,
                            include_source,
                            source.as_deref(),
                            highlighter.as_deref(),
                        )
                    })
                    .await
                    .map_err(join_err)?
                }
            });
            futures::future::try_join_all(fetches).await?
        };
        Ok(loaded
            .into_iter()
            .zip(page)
            .zip(about)
            .map(|(((id, source, highlight), (value, ..)), about)| match ranking {
                Ranking::Score => {
                    let score = match value {
                        SortValue::Score(s) => Some(s),
                        _ => None,
                    };
                    Hit { index: String::new(), id, score, source, sort: None, highlight, about }
                }
                Ranking::Field { .. } => Hit {
                    index: String::new(),
                    id,
                    score: None,
                    source,
                    sort: Some(value.to_json()),
                    highlight,
                    about,
                },
            })
            .collect())
    }
}

/// What is known about documents besides their JSON, given with the place of
/// their split in `splits`.
fn about_all(
    splits: &HashMap<usize, (Searcher, Arc<SplitNumbers>)>,
    documents: &[(usize, DocAddress)],
) -> Result<Vec<About>> {
    let mut segments = HashMap::new();
    let mut about = Vec::with_capacity(documents.len());
    for (split, address) in documents {
        let (numbers, routing, ignored) = match segments.entry((*split, address.segment_ord)) {
            Entry::Occupied(open) => open.into_mut(),
            Entry::Vacant(new) => {
                let (searcher, numbers) = &splits[split];
                let segment = searcher.segment_reader(address.segment_ord);
                let names = |field| Names::open(segment, field);
                new.insert((numbers.of(segment)?, names(ROUTING_FIELD)?, names(IGNORED_FIELD)?))
            }
        };
        let DocNumbers { version, seq_no } = numbers.get(address.doc_id);
        let routing = routing.of(address.doc_id)?.pop();
        about.push(About { version, seq_no, routing, ignored: ignored.of(address.doc_id)? });
    }
    Ok(about)
}

/// What a search returns of each document.
#[derive(Clone)]
struct Returning {
    /// Which fields of `_source`.
    source: Option<Arc<SourceFilter>>,
    include_source: bool,
    about: bool,
}

impl Returning {
    fn of(request: &SearchRequest) -> Self {
        Self {
            source: request.source_filter.clone().map(Arc::new),
            include_source: request.include_source,
            about: request.about,
        }
    }
}

/// How long a listing of index names is trusted. An index created on
/// another node shows up in `prod-*` and `_all` within this time.
const INDEX_NAMES_TTL: Duration = Duration::from_secs(5);

/// Times the reader of a split is opened again because the mapping has grown.
const MAX_REOPENINGS: usize = 8;

/// Documents the aggregations of one search may return.
const MAX_AGGREGATED_HITS: usize = 100_000;

/// What `now` stands for in a request.
fn now_nanos() -> i128 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| since.as_nanos() as i128)
}

/// What one index contributes to a search before hits are fetched.
struct Gathered {
    index: String,
    ctx: Arc<QueryContext>,
    ranking: Ranking,
    aggs: Option<Arc<aggs::Bound>>,
    /// (value, which split, document) of its best candidates.
    candidates: Vec<(SortValue, usize, DocAddress)>,
    searchers: HashMap<usize, OpenSplit>,
    /// What its splits contribute to the aggregations.
    parts: Vec<aggs::Partial>,
    total: u64,
    capped: bool,
    stats: SearchStats,
}

enum Outcome {
    /// Answered without searching; only for a single index.
    Done(SearchResponse),
    Gathered(Box<Gathered>),
}

/// Whether an expression asks for this index by its full name.
fn names_exactly(expression: &str, name: &str) -> bool {
    // A plain name is taken as it is, blanks included.
    expression == name || expression.split(',').any(|part| part.trim() == name)
}

/// True when `name` matches `pattern`, where `*` stands for any characters.
fn glob(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = name.strip_prefix(parts.next().unwrap_or("")) else { return false };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// Size of the ranges a split is downloaded in when preloading.
const PRELOAD_CHUNK: u64 = 8 << 20;
/// Terms read per field for a vocabulary. Beyond this, completions and
/// corrections see only part of the field's terms.
const MAX_VOCABULARY_TERMS: usize = 2_000_000;

#[derive(Debug, serde::Serialize)]
pub struct SuggestResponse {
    pub took_ms: f64,
    pub completions: Vec<Completion>,
    pub correction: Option<Correction>,
}

impl SearchService {
    /// Brings the local copies of `index` in line with its manifest: drops
    /// those of splits that left it, then downloads the newest splits that
    /// fit in the cache's budget. Returns how many were downloaded.
    async fn sync_local(&self, index: &str, manifest: &Manifest, cache: &Arc<SplitCache>) -> Result<usize> {
        let inner = &self.inner;
        let held: HashMap<String, u64> = cache.held(index).into_iter().collect();
        let held_bytes: u64 = held.values().sum();
        // What other indexes hold is not ours to evict.
        let budget = cache.max_bytes().saturating_sub(cache.stats().bytes.saturating_sub(held_bytes));

        // Newest data first: under a budget, recent splits are the ones
        // queries reach for.
        let mut by_recency: Vec<&SplitMeta> = manifest.splits.iter().collect();
        by_recency.sort_by_key(|s| {
            std::cmp::Reverse((s.time_range.map_or(i64::MAX, |(_, max)| max), s.created_at_ms))
        });
        let mut wanted: Vec<&SplitMeta> = Vec::new();
        let mut planned = 0u64;
        for split in by_recency {
            if planned + split.size_bytes <= budget {
                planned += split.size_bytes;
                wanted.push(split);
            }
        }
        for id in held.keys().filter(|id| !wanted.iter().any(|s| &s.id == *id)) {
            cache.remove(index, id);
            // Its reader holds the mapping; reopen it against the bucket.
            if let Some(split) = manifest.splits.iter().find(|s| &s.id == id) {
                inner.readers.invalidate(&split.view()).await;
            }
        }

        let mut downloaded = 0;
        for split in wanted.into_iter().filter(|s| !held.contains_key(&s.id)) {
            let staged = cache.staging_path(index, &split.id)?;
            let key = split_key(index, &split.id);
            match inner.storage.download(&key, &staged).await? {
                Some(size) if size == split.size_bytes => {}
                // Deleted or replaced under us: the next round sorts it out.
                _ => {
                    let _ = std::fs::remove_file(&staged);
                    continue;
                }
            }
            let local = cache.commit(index, &split.id)?;
            if let Some(open) = inner.readers.get(&split.view()).await {
                open.directory.attach_local(local);
            }
            downloaded += 1;
        }
        Ok(downloaded)
    }

    /// Bytes each field takes in the index, by kind of data, summed over
    /// splits: the dictionary of terms, the lists of documents per term,
    /// word positions, columns (for sorting and aggregations) and length
    /// norms. `store` is the compressed documents.
    pub async fn disk_usage(&self, index: &str) -> Result<Value> {
        let manifest = self.inner.metastore.refresh(index).await?;
        let ctx = self.context(&manifest)?;
        let schema = ctx.builder.mapper().schema();
        let opened = AtomicUsize::new(0);
        let mut fields: std::collections::BTreeMap<String, [u64; 5]> = Default::default();
        let (mut store, mut total) = (0u64, 0u64);
        for split in &manifest.splits {
            let open = self.reader(index, split, schema, &opened).await?;
            let searcher = open.searcher.clone();
            let usage = tokio::task::spawn_blocking(move || searcher.space_usage())
                .await
                .map_err(join_err)?
                .map_err(|e| Error::Index(e.to_string()))?;
            total += usage.total().get_bytes();
            for segment in usage.segments() {
                store += segment.store().total().get_bytes();
                let kinds = [
                    segment.termdict(),
                    segment.postings(),
                    segment.positions(),
                    segment.fast_fields(),
                    segment.fieldnorms(),
                ];
                for (kind, per_field) in kinds.into_iter().enumerate() {
                    for field in per_field.fields() {
                        let name = field.field_name().to_string();
                        fields.entry(name).or_default()[kind] += field.total().get_bytes();
                    }
                }
            }
        }
        let mut rows: Vec<(String, [u64; 5])> = fields.into_iter().collect();
        rows.sort_by_key(|(_, sizes)| std::cmp::Reverse(sizes.iter().sum::<u64>()));
        let mut sums = [0u64; 5];
        let fields: Vec<Value> = rows
            .iter()
            .map(|(name, sizes)| {
                sums.iter_mut().zip(sizes).for_each(|(sum, size)| *sum += size);
                serde_json::json!({ "field": name, "total": sizes.iter().sum::<u64>(), "terms": sizes[0],
                    "postings": sizes[1], "positions": sizes[2], "columns": sizes[3], "norms": sizes[4] })
            })
            .collect();
        Ok(serde_json::json!({
            "splits": manifest.splits.len(), "docs": manifest.num_docs(), "total": total, "store": store,
            "terms": sums[0], "postings": sums[1], "positions": sums[2], "columns": sums[3], "norms": sums[4],
            "fields": fields,
        }))
    }

    /// Opens every live split of `index` and makes its data local: on disk
    /// if a split cache is configured, in the block cache if preloading is
    /// on. Returns how many splits were newly loaded. Run in the background
    /// so queries find everything at hand.
    pub async fn prewarm(&self, index: &str) -> Result<usize> {
        let inner = &self.inner;
        let manifest = inner.metastore.refresh(index).await?;
        self.observe(&manifest).await;
        let ctx = self.context(&manifest)?;
        let schema = ctx.builder.mapper().schema();
        let opened = AtomicUsize::new(0);
        let mut loaded = 0;
        if let Some(cache) = &inner.config.split_cache
            && !cache.is_suspended()
        {
            loaded += self.sync_local(index, &manifest, cache).await?;
        }
        for split in &manifest.splits {
            let open = self.reader(index, split, schema, &opened).await?;
            if open.directory.is_local()
                || !inner.config.preload_splits
                || inner.preloaded.lock().contains(&split.id)
            {
                continue;
            }
            let key: Arc<str> = split_key(index, &split.id).into();
            let chunks = (0..split.size_bytes).step_by(PRELOAD_CHUNK as usize).map(|start| {
                let end = (start + PRELOAD_CHUNK).min(split.size_bytes);
                let (storage, key) = (inner.storage.clone(), key.clone());
                let size = split.size_bytes;
                async move { storage.read_cached(&key, size, start..end).await.map(|_| ()) }
            });
            futures::stream::iter(chunks).buffer_unordered(4).try_collect::<Vec<()>>().await?;
            inner.preloaded.lock().insert(split.id.clone());
            loaded += 1;
        }
        if loaded > 0 {
            tracing::info!(index, splits = loaded, "splits loaded ahead of queries");
        }
        Ok(loaded)
    }

    /// Frees what this node holds of an index deleted through another node.
    async fn drop_if_deleted(&self, index: &str) {
        if matches!(self.inner.metastore.refresh(index).await, Err(Error::NotFound(_))) {
            self.forget_index(index);
        }
    }

    /// Keeps manifests fresh and splits open (and preloaded) for every
    /// index, so searches can use cached state without checking the bucket.
    pub fn spawn_maintenance(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let service = self.clone();
        tokio::spawn(async move {
            let mut indexes: Vec<String> = Vec::new();
            let mut round = 0u64;
            loop {
                // Listing is the expensive request; indexes appear rarely.
                if round.is_multiple_of(15) {
                    match service.inner.metastore.list_indexes().await {
                        Ok(found) => {
                            // Deleted while this node was not running.
                            let cache = service.inner.config.split_cache.as_ref();
                            for index in cache.map(|cache| cache.indexes()).unwrap_or_default() {
                                if !found.contains(&index) {
                                    service.drop_if_deleted(&index).await;
                                }
                            }
                            indexes = found;
                        }
                        Err(error) => tracing::warn!(%error, "listing indexes failed"),
                    }
                }
                round += 1;
                // Indexes created through another node since the listing, if
                // this one has been asked for them.
                let mut current = indexes.clone();
                current.extend(
                    service.inner.metastore.known_live().into_iter().filter(|name| !indexes.contains(name)),
                );
                for index in &current {
                    match service.prewarm(index).await {
                        Ok(_) => {}
                        Err(Error::NotFound(_)) => service.drop_if_deleted(index).await,
                        Err(error) => tracing::warn!(index, %error, "prewarm failed"),
                    }
                }
                tokio::time::sleep(interval).await;
            }
        })
    }

    /// Every term of `field` with its document count, sorted by term.
    async fn vocabulary(
        &self,
        index: &str,
        manifest: &Arc<Manifest>,
        field: &str,
    ) -> Result<Arc<Vocabulary>> {
        let ctx = self.context(manifest)?;
        let (tantivy_field, field_type) = ctx
            .builder
            .mapper()
            .field(field)
            .ok_or_else(|| Error::InvalidRequest(format!("no mapping found for field [{field}]")))?;
        if !matches!(field_type, ruskdb_common::FieldType::Text | ruskdb_common::FieldType::Keyword) {
            return Err(Error::InvalidRequest(format!("field [{field}] is not a text or keyword field")));
        }
        let key = (index.to_string(), field.to_string(), state_of(manifest));
        let build = async {
            let opened = AtomicUsize::new(0);
            let mut counts: HashMap<String, u64> = HashMap::new();
            for split in &manifest.splits {
                let schema = ctx.builder.mapper().schema();
                let searcher = self.reader(index, split, schema, &opened).await?.searcher;
                let pool = self.inner.io_pool.clone();
                let terms =
                    tokio::task::spawn_blocking(move || leaf::term_counts(&searcher, tantivy_field, &pool))
                        .await
                        .map_err(join_err)??;
                for (term, count) in terms {
                    if counts.len() >= MAX_VOCABULARY_TERMS && !counts.contains_key(&term) {
                        continue;
                    }
                    *counts.entry(term).or_default() += count;
                }
            }
            let mut vocabulary: Vocabulary = counts.into_iter().collect();
            vocabulary.sort_unstable();
            Ok::<_, Error>(Arc::new(vocabulary))
        };
        self.inner.vocabularies.try_get_with(key, build).await.map_err(|e: Arc<Error>| (*e).clone())
    }

    /// Completions for the last word of `text` and a spelling correction for
    /// the words before it (and for the last word if nothing completes it).
    pub async fn suggest(
        &self,
        index: &str,
        field: &str,
        text: &str,
        size: usize,
    ) -> Result<SuggestResponse> {
        self.settled(index, || self.suggest_once(index, field, text, size)).await
    }

    async fn suggest_once(
        &self,
        index: &str,
        field: &str,
        text: &str,
        size: usize,
    ) -> Result<SuggestResponse> {
        let started = Instant::now();
        let manifest = self.inner.metastore.manifest(index, self.inner.config.manifest_staleness).await?;
        let vocabulary = self.vocabulary(index, &manifest, field).await?;
        let ctx = self.context(&manifest)?;
        let is_text = matches!(ctx.builder.mapper().field(field), Some((_, ruskdb_common::FieldType::Text)));
        let size = size.clamp(1, 100);

        let (completions, correction) = if !is_text {
            // Keyword values are whole strings: complete the input as typed.
            (suggest::complete(&vocabulary, text, size), None)
        } else {
            // Analyze as the field does, so input matches indexed terms.
            let words: Vec<String> =
                ctx.builder.tokens(field, text).into_iter().map(|(_, word)| word).collect();
            let typing_last = !text.ends_with(char::is_whitespace);
            let (head, last) = match (words.split_last(), typing_last) {
                (Some((last, head)), true) => (head, Some(last)),
                _ => (&words[..], None),
            };
            let fixed_head = suggest::correct(&vocabulary, head);
            let head_text = match &fixed_head {
                Some(fixed) => fixed.text.clone(),
                None => head.join(" "),
            };
            let completions: Vec<Completion> = match last {
                Some(last) => suggest::complete(&vocabulary, last, size)
                    .into_iter()
                    .map(|c| Completion {
                        text: if head_text.is_empty() { c.text } else { format!("{head_text} {}", c.text) },
                        doc_count: c.doc_count,
                    })
                    .collect(),
                None => Vec::new(),
            };
            // A last word nothing completes is probably misspelt, not unfinished.
            let correction = match (last, completions.is_empty()) {
                (Some(_), true) => suggest::correct(&vocabulary, &words),
                (Some(last), false) => fixed_head.map(|mut fixed| {
                    fixed.text = format!("{} {last}", fixed.text);
                    fixed
                }),
                (None, _) => fixed_head,
            };
            (completions, correction)
        };
        Ok(SuggestResponse { took_ms: started.elapsed().as_secs_f64() * 1000.0, completions, correction })
    }
}

/// The type of a field to sort on, which has to have a column.
fn sortable(mapper: &DocMapper, index: &str, name: &str) -> Result<ruskdb_common::FieldType> {
    let Some((_, field_type)) = mapper.field(name) else {
        let reason = format!("No mapping found for [{name}] in order to sort on");
        return Err(Problem::bad("query_shard_exception", reason).into());
    };
    if mapper.mapped(name).is_none_or(|field| field.fast) {
        return Ok(field_type);
    }
    Err(no_column(mapper, index, name))
}

/// The error for a field whose values cannot be read document by document.
pub(crate) fn no_column(mapper: &DocMapper, index: &str, name: &str) -> Error {
    let kind = mapper.mapped(name).map_or("keyword", |field| field.kind.name());
    let reason = match mapper.field(name) {
        Some((_, ruskdb_common::FieldType::Text)) => format!(
            "Fielddata is disabled on [{name}] in [{index}]. Text fields cannot be sorted or aggregated on; use a \
             keyword field instead."
        ),
        _ => format!(
            "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{kind}]. Use doc \
             values instead."
        ),
    };
    Problem::bad("illegal_argument_exception", reason).into()
}

/// A request that is exactly one `terms` aggregation on a keyword field,
/// over every document. Its answer is in the term dictionaries.
struct TermsFromDictionary {
    name: String,
    field: tantivy::schema::Field,
    size: usize,
}

impl TermsFromDictionary {
    fn detect(aggs: &serde_json::Value, mapper: &DocMapper) -> Option<Self> {
        let aggs = aggs.as_object().filter(|o| o.len() == 1)?;
        let (name, agg) = aggs.iter().next()?;
        // No sub-aggregations and no options that change bucket selection.
        let agg = agg.as_object().filter(|o| o.len() == 1)?;
        let terms = agg.get("terms")?.as_object()?;
        if terms.keys().any(|k| k != "field" && k != "size") {
            return None;
        }
        let name_of_field = terms.get("field")?.as_str()?;
        let (field, field_type) = mapper.field(name_of_field)?;
        if field_type != ruskdb_common::FieldType::Keyword || !mapper.mapped(name_of_field)?.indexed {
            return None;
        }
        let size = match terms.get("size") {
            None => 10,
            Some(size) => size.as_u64().filter(|&n| n > 0)? as usize,
        };
        Some(Self { name: name.clone(), field, size })
    }
}

impl SearchService {
    async fn terms_from_dictionary(
        &self,
        index: &str,
        manifest: &Manifest,
        plan: TermsFromDictionary,
        mut stats: SearchStats,
        started: Instant,
    ) -> Result<SearchResponse> {
        let opened = Arc::new(AtomicUsize::new(0));
        let ctx = self.context(manifest)?;
        let field = plan.field;
        let per_split: Vec<Vec<(String, u64)>> = futures::stream::iter(manifest.splits.iter().cloned())
            .map(|split| {
                let service = self.clone();
                let opened = opened.clone();
                let index = index.to_string();
                let ctx = ctx.clone();
                async move {
                    let schema = ctx.builder.mapper().schema();
                    let searcher = service.reader(&index, &split, schema, &opened).await?.searcher;
                    let pool = service.inner.io_pool.clone();
                    tokio::task::spawn_blocking(move || leaf::term_counts(&searcher, field, &pool))
                        .await
                        .map_err(join_err)?
                }
            })
            .buffer_unordered(self.inner.config.split_concurrency.max(1))
            .try_collect()
            .await?;
        let mut counts: HashMap<String, u64> = HashMap::new();
        for (term, count) in per_split.into_iter().flatten() {
            *counts.entry(term).or_default() += count;
        }
        let mut buckets: Vec<(String, u64)> = counts.into_iter().collect();
        buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let other: u64 = buckets.iter().skip(plan.size).map(|(_, count)| count).sum();
        let shown: Vec<serde_json::Value> = buckets
            .into_iter()
            .take(plan.size)
            .map(|(key, count)| serde_json::json!({ "key": key, "doc_count": count }))
            .collect();
        stats.splits_searched = manifest.splits.len();
        stats.splits_opened = opened.load(Relaxed);
        Ok(SearchResponse {
            took: started.elapsed(),
            total: manifest.num_docs(),
            total_is_lower_bound: false,
            max_score: None,
            hits: Vec::new(),
            aggregations: Some(serde_json::json!({
                plan.name: {
                    "buckets": shown,
                    "sum_other_doc_count": other,
                    "doc_count_error_upper_bound": 0,
                }
            })),
            stats,
        })
    }
}

/// Whether a split with `range` could hold documents within `bounds`. A split
/// with no recorded range is never pruned.
fn overlaps(range: Option<(i64, i64)>, bounds: (Option<i64>, Option<i64>)) -> bool {
    let Some((min, max)) = range else { return true };
    bounds.0.is_none_or(|lo| max >= lo) && bounds.1.is_none_or(|hi| min <= hi)
}

#[cfg(test)]
mod tests {
    use super::overlaps;

    #[test]
    fn overlap_rules() {
        assert!(overlaps(None, (Some(5), Some(6))));
        assert!(overlaps(Some((0, 10)), (None, None)));
        assert!(overlaps(Some((0, 10)), (Some(10), None)));
        assert!(!overlaps(Some((0, 10)), (Some(11), None)));
        assert!(overlaps(Some((0, 10)), (None, Some(0))));
        assert!(!overlaps(Some((5, 10)), (None, Some(4))));
        assert!(overlaps(Some((5, 10)), (Some(7), Some(8))));
    }
}
