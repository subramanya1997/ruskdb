//! Runs a search across the splits of an index.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures::{StreamExt, TryStreamExt};
use parking_lot::Mutex;
use ruskdb_common::{Error, IndexConfig, Result};
use ruskdb_metastore::{Manifest, Metastore, SplitMeta, split_key};
use ruskdb_split::{DocMapper, SplitDirectory};
use ruskdb_storage::Storage;
use serde_json::value::RawValue;
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::schema::Value as _;
use tantivy::{DocAddress, Executor, Index, ReloadPolicy, Searcher, TantivyDocument};

use crate::leaf::{self, CountPlan, LeafRequest, LeafResponse, Ranking, SortValue};
use crate::query::QueryBuilder;
use crate::request::{Hit, SearchRequest, SearchResponse, SearchStats};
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
    /// Bucket reads issued at once while warming a cold query.
    pub warm_up_concurrency: usize,
    /// Download every live split into the block cache ahead of queries, so
    /// no query waits on the bucket. Needs a cache as large as the index.
    pub preload_splits: bool,
}

impl Default for SearchConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self {
            manifest_staleness: Duration::from_secs(1),
            split_concurrency: cores * 2,
            max_open_splits: 4096,
            search_threads: cores,
            warm_up_concurrency: 64,
            preload_splits: false,
        }
    }
}

struct QueryContext {
    config: IndexConfig,
    builder: QueryBuilder,
}

struct Inner {
    storage: Storage,
    metastore: Metastore,
    config: SearchConfig,
    /// Splits are immutable, so an open reader never goes stale.
    readers: moka::future::Cache<String, Searcher>,
    contexts: Mutex<HashMap<String, Arc<QueryContext>>>,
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
    /// Vocabularies by (index, field, manifest version).
    vocabularies: moka::future::Cache<(String, String, u64), Arc<Vocabulary>>,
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
                contexts: Mutex::default(),
                pool: Arc::new(pool),
                io_pool: Arc::new(io_pool),
                warmed: moka::sync::Cache::builder().max_capacity(200_000).build(),
                preloaded: Mutex::default(),
                vocabularies: moka::future::Cache::builder().max_capacity(64).build(),
            }),
        }
    }

    /// Drops every open split reader, so the next search opens them again.
    pub async fn clear_readers(&self) {
        self.inner.readers.invalidate_all();
        self.inner.readers.run_pending_tasks().await;
        self.inner.warmed.invalidate_all();
        self.inner.warmed.run_pending_tasks();
        self.inner.preloaded.lock().clear();
    }

    /// Forgets cached state for an index. Call when the index is deleted.
    pub fn forget_index(&self, index: &str) {
        self.inner.contexts.lock().remove(index);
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

    async fn reader(&self, index: &str, split: &SplitMeta, opened: &AtomicUsize) -> Result<Searcher> {
        let inner = &self.inner;
        inner
            .readers
            .try_get_with(split.id.clone(), async {
                opened.fetch_add(1, Relaxed);
                let key = split_key(index, &split.id);
                let directory =
                    SplitDirectory::open(inner.storage.clone(), &key, split.size_bytes, split.footer_offset)
                        .await?;
                let pool = inner.pool.clone();
                tokio::task::spawn_blocking(move || {
                    let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
                    let mut index = Index::open(directory).map_err(err)?;
                    // Tantivy hops onto the pool even for one segment,
                    // which costs more than a selective query takes.
                    if index.searchable_segment_ids().map_err(err)?.len() > 1 {
                        index.set_executor(Executor::ThreadPool(pool));
                    }
                    let reader =
                        index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map_err(err)?;
                    Ok::<_, Error>(reader.searcher())
                })
                .await
                .map_err(join_err)?
            })
            .await
            .map_err(|e: Arc<Error>| match &*e {
                Error::NotFound(m) => Error::NotFound(m.clone()),
                Error::InvalidRequest(m) => Error::InvalidRequest(m.clone()),
                other => Error::Index(other.to_string()),
            })
    }

    pub async fn count(&self, index: &str, query: Option<serde_json::Value>) -> Result<u64> {
        let request = SearchRequest { query, size: 0, ..Default::default() };
        Ok(self.search(index, &request).await?.total)
    }

    pub async fn search(&self, index: &str, request: &SearchRequest) -> Result<SearchResponse> {
        let started = Instant::now();
        let inner = &self.inner;
        let manifest = inner.metastore.manifest(index, inner.config.manifest_staleness).await?;
        let ctx = self.context(&manifest)?;
        let mut stats = SearchStats { splits_total: manifest.splits.len(), ..Default::default() };

        // Validate everything before touching a split, so a bad request
        // fails the same way on an empty index as on a full one.
        let query = match &request.query {
            Some(dsl) => ctx.builder.build(dsl)?,
            None => Box::new(tantivy::query::AllQuery),
        };
        let ranking = match &request.sort {
            None => Ranking::Score,
            Some(sort) => {
                let (_, field_type) = ctx.builder.mapper().field(&sort.field).ok_or_else(|| {
                    Error::InvalidRequest(format!("no mapping found for sort field [{}]", sort.field))
                })?;
                Ranking::Field { name: sort.field.clone(), field_type, descending: sort.descending }
            }
        };
        let aggs: Option<Aggregations> = match &request.aggs {
            Some(aggs) => Some(
                serde_json::from_value(aggs.clone())
                    .map_err(|e| Error::InvalidRequest(format!("invalid aggregations: {e}")))?,
            ),
            None => None,
        };

        let match_all = request.is_match_all();
        // Counting everything needs no I/O: the manifest knows.
        if match_all && request.size == 0 && aggs.is_none() {
            stats.splits_pruned = stats.splits_total;
            return Ok(SearchResponse {
                took: started.elapsed(),
                total: manifest.num_docs(),
                max_score: None,
                hits: Vec::new(),
                aggregations: None,
                stats,
            });
        }
        // Per-term counts over everything come from the term dictionaries.
        if match_all
            && request.size == 0
            && let Some(aggs_json) = &request.aggs
            && let Some(plan) = TermsFromDictionary::detect(aggs_json, ctx.builder.mapper())
        {
            return self.terms_from_dictionary(index, &manifest, plan, stats, started).await;
        }

        let bounds = match (&request.query, &ctx.config.timestamp_field) {
            (Some(dsl), Some(field)) => crate::query::time_bounds(dsl, field),
            _ => (None, None),
        };
        // Owned, so the fan-out futures below borrow nothing from this frame.
        let mut splits: Vec<SplitMeta> =
            manifest.splits.iter().filter(|split| overlaps(split.time_range, bounds)).cloned().collect();

        let top_k = request.from + request.size;
        let count = match &request.query {
            // Every document matches, so the manifest has the total.
            _ if match_all && aggs.is_none() => CountPlan::Skip,
            Some(dsl) => ctx.builder.count_plan(dsl),
            None => CountPlan::Query { separate: false },
        };
        let known_total =
            matches!(count, CountPlan::Skip).then(|| splits.iter().map(|s| s.num_docs).sum::<u64>());
        let leaf_request = Arc::new(LeafRequest {
            query,
            top_k,
            ranking: ranking.clone(),
            aggs: aggs.clone(),
            tokenizers: ctx.builder.tokenizers().clone(),
            count,
        });
        let opened = Arc::new(AtomicUsize::new(0));
        let run = |i: usize, split: SplitMeta| {
            let leaf_request = leaf_request.clone();
            let opened = opened.clone();
            let service = self.clone();
            let index = index.to_string();
            async move {
                let searcher = service.reader(&index, &split, &opened).await?;
                let blocking = searcher.clone();
                let inner = service.inner.clone();
                let split_id = split.id.clone();
                let single_valued = match &leaf_request.count {
                    CountPlan::TermSum { field, .. } => split.is_single_valued(field),
                    _ => false,
                };
                let response = tokio::task::spawn_blocking(move || {
                    leaf::warm_up(&blocking, &*leaf_request.query, &inner.io_pool, &|term, positions| {
                        let key = (split_id.clone(), term.clone(), positions);
                        if inner.warmed.contains_key(&key) {
                            return false;
                        }
                        inner.warmed.insert(key, ());
                        true
                    });
                    leaf::search(&blocking, &leaf_request, &inner.pool, single_valued)
                })
                .await
                .map_err(join_err)??;
                Ok::<_, Error>((i, searcher, response))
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
        let leaves: Vec<(usize, Searcher, LeafResponse)> = match time_sorted {
            Some(descending) => {
                // Best bound first; splits without a recorded range cannot
                // be skipped, so they go first.
                splits.sort_by_key(|s| match s.time_range {
                    None => (0, 0),
                    Some((min, max)) => (1, if descending { -(max as i128) } else { min as i128 }),
                });
                let mut leaves: Vec<(usize, Searcher, LeafResponse)> = Vec::new();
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
        let mut merged_aggs: Option<IntermediateAggregationResults> = None;
        let mut candidates: Vec<(SortValue, usize, DocAddress)> = Vec::new();
        let mut searchers: HashMap<usize, Searcher> = HashMap::new();
        if let Some(known) = known_total {
            total = known;
        }
        for (i, searcher, leaf) in leaves {
            total += leaf.total;
            if let Some(leaf_aggs) = leaf.aggs {
                match &mut merged_aggs {
                    None => merged_aggs = Some(leaf_aggs),
                    Some(all) => all.merge_fruits(leaf_aggs).map_err(|e| Error::Index(e.to_string()))?,
                }
            }
            candidates.extend(leaf.hits.into_iter().map(|(value, doc)| (value, i, doc)));
            searchers.insert(i, searcher);
        }
        let descending = ranking.descending();
        // Ties break on split order then doc address, so paging is stable.
        candidates.sort_by(|a, b| a.0.rank(&b.0, descending).then_with(|| (a.1, a.2).cmp(&(b.1, b.2))));
        let max_score = match (&ranking, candidates.first()) {
            (Ranking::Score, Some((SortValue::Score(score), ..))) => Some(*score),
            _ => None,
        };
        let page: Vec<(SortValue, usize, DocAddress)> =
            candidates.into_iter().skip(request.from).take(request.size).collect();

        let hits = self.fetch(&ctx, &searchers, page, request.include_source, &ranking).await?;

        let aggregations = match (merged_aggs, aggs) {
            (Some(merged), Some(aggs)) => {
                let result = merged
                    .into_final_result(aggs, leaf::agg_limits())
                    .map_err(|e| Error::InvalidRequest(e.to_string()))?;
                Some(serde_json::to_value(result).map_err(Error::internal)?)
            }
            // No split was searched: an aggregation over nothing.
            (None, Some(_)) => Some(serde_json::json!({})),
            _ => None,
        };

        Ok(SearchResponse { took: started.elapsed(), total, max_score, hits, aggregations, stats })
    }

    /// Loads `_id` and `_source` for the final page only.
    async fn fetch(
        &self,
        ctx: &Arc<QueryContext>,
        searchers: &HashMap<usize, Searcher>,
        page: Vec<(SortValue, usize, DocAddress)>,
        include_source: bool,
        ranking: &Ranking,
    ) -> Result<Vec<Hit>> {
        // One task per document: each load is an independent read from the
        // split, so on a cold cache they wait on the bucket concurrently
        // instead of one after another.
        let fetches = page.iter().enumerate().map(|(position, (_, split, address))| {
            let searcher = searchers[split].clone();
            let ctx = ctx.clone();
            let address = *address;
            async move {
                tokio::task::spawn_blocking(move || {
                    let mapper = ctx.builder.mapper();
                    let doc: TantivyDocument =
                        searcher.doc(address).map_err(|e| Error::Index(e.to_string()))?;
                    let text = |field| doc.get_first(field).and_then(|v| v.as_str()).map(str::to_owned);
                    let id = text(mapper.id_field()).unwrap_or_default();
                    let source = match (include_source, text(mapper.source_field())) {
                        (true, Some(raw)) => Some(RawValue::from_string(raw).map_err(Error::internal)?),
                        _ => None,
                    };
                    Ok::<_, Error>((position, id, source))
                })
                .await
                .map_err(join_err)?
            }
        });
        let mut loaded: Vec<(usize, String, Option<Box<RawValue>>)> =
            futures::future::try_join_all(fetches).await?;
        loaded.sort_by_key(|(position, ..)| *position);
        Ok(loaded
            .into_iter()
            .zip(page)
            .map(|((_, id, source), (value, ..))| match ranking {
                Ranking::Score => {
                    let score = match value {
                        SortValue::Score(s) => Some(s),
                        _ => None,
                    };
                    Hit { id, score, source, sort: None }
                }
                Ranking::Field { .. } => Hit { id, score: None, source, sort: Some(value.to_json()) },
            })
            .collect())
    }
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
    /// Opens every live split of `index` and, if configured, downloads it
    /// into the block cache. Returns how many splits were newly preloaded.
    /// Run in the background so queries find everything in memory.
    pub async fn prewarm(&self, index: &str) -> Result<usize> {
        let inner = &self.inner;
        let manifest = inner.metastore.refresh(index).await?;
        let opened = AtomicUsize::new(0);
        let mut loaded = 0;
        for split in &manifest.splits {
            self.reader(index, split, &opened).await?;
            if !inner.config.preload_splits || inner.preloaded.lock().contains(&split.id) {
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
            tracing::info!(index, splits = loaded, "splits preloaded into cache");
        }
        Ok(loaded)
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
                        Ok(found) => indexes = found,
                        Err(error) => tracing::warn!(%error, "listing indexes failed"),
                    }
                }
                round += 1;
                for index in &indexes {
                    if let Err(error) = service.prewarm(index).await
                        && !matches!(error, Error::NotFound(_))
                    {
                        tracing::warn!(index, %error, "prewarm failed");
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
        let key = (index.to_string(), field.to_string(), manifest.version);
        let build = async {
            let opened = AtomicUsize::new(0);
            let mut counts: HashMap<String, u64> = HashMap::new();
            for split in &manifest.splits {
                let searcher = self.reader(index, split, &opened).await?;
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
        self.inner
            .vocabularies
            .try_get_with(key, build)
            .await
            .map_err(|e: Arc<Error>| Error::Index(e.to_string()))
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
            let words: Vec<String> = ctx.builder.tokens(text).into_iter().map(|(_, word)| word).collect();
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
        let (field, field_type) = mapper.field(terms.get("field")?.as_str()?)?;
        if field_type != ruskdb_common::FieldType::Keyword {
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
        let field = plan.field;
        let per_split: Vec<Vec<(String, u64)>> = futures::stream::iter(manifest.splits.iter().cloned())
            .map(|split| {
                let service = self.clone();
                let opened = opened.clone();
                let index = index.to_string();
                async move {
                    let searcher = service.reader(&index, &split, &opened).await?;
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
