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
use tantivy::{DocAddress, Index, ReloadPolicy, Searcher, TantivyDocument};

use crate::leaf::{self, LeafRequest, LeafResponse, Ranking, SortValue};
use crate::query::QueryBuilder;
use crate::request::{Hit, SearchRequest, SearchResponse, SearchStats};

#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// How stale a cached manifest may be before it is revalidated. Writes
    /// made through the same node are visible immediately regardless.
    pub manifest_staleness: Duration,
    /// Splits searched at once per request.
    pub split_concurrency: usize,
    /// Open split readers kept for reuse.
    pub max_open_splits: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self {
            manifest_staleness: Duration::from_secs(1),
            split_concurrency: cores * 2,
            max_open_splits: 4096,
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
        Self { inner: Arc::new(Inner { storage, metastore, config, readers, contexts: Mutex::default() }) }
    }

    /// Drops every open split reader, so the next search opens them again.
    pub async fn clear_readers(&self) {
        self.inner.readers.invalidate_all();
        self.inner.readers.run_pending_tasks().await;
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
                tokio::task::spawn_blocking(move || {
                    let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
                    let index = Index::open(directory).map_err(err)?;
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

        // Counting everything needs no I/O: the manifest knows.
        if request.is_match_all() && request.size == 0 && aggs.is_none() {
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

        let bounds = match (&request.query, &ctx.config.timestamp_field) {
            (Some(dsl), Some(field)) => crate::query::time_bounds(dsl, field),
            _ => (None, None),
        };
        // Owned, so the fan-out futures below borrow nothing from this frame.
        let splits: Vec<SplitMeta> =
            manifest.splits.iter().filter(|split| overlaps(split.time_range, bounds)).cloned().collect();
        stats.splits_pruned = stats.splits_total - splits.len();
        stats.splits_searched = splits.len();

        let top_k = request.from + request.size;
        let leaf_request = Arc::new(LeafRequest {
            query,
            top_k,
            ranking: ranking.clone(),
            aggs: aggs.clone(),
            tokenizers: ctx.builder.tokenizers().clone(),
        });
        let opened = Arc::new(AtomicUsize::new(0));
        let leaves: Vec<(usize, Searcher, LeafResponse)> =
            futures::stream::iter(splits.into_iter().enumerate())
                .map(|(i, split)| {
                    let leaf_request = leaf_request.clone();
                    let opened = opened.clone();
                    let service = self.clone();
                    let index = index.to_string();
                    async move {
                        let searcher = service.reader(&index, &split, &opened).await?;
                        let blocking = searcher.clone();
                        let response =
                            tokio::task::spawn_blocking(move || leaf::search(&blocking, &leaf_request))
                                .await
                                .map_err(join_err)??;
                        Ok::<_, Error>((i, searcher, response))
                    }
                })
                .buffer_unordered(inner.config.split_concurrency.max(1))
                .try_collect()
                .await?;
        stats.splits_opened = opened.load(Relaxed);

        // Merge: totals add, aggregations merge, hits are re-ranked globally.
        let mut total = 0u64;
        let mut merged_aggs: Option<IntermediateAggregationResults> = None;
        let mut candidates: Vec<(SortValue, usize, DocAddress)> = Vec::new();
        let mut searchers: HashMap<usize, Searcher> = HashMap::new();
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
        let mut by_split: HashMap<usize, Vec<(usize, DocAddress)>> = HashMap::new();
        for (position, (_, split, doc)) in page.iter().enumerate() {
            by_split.entry(*split).or_default().push((position, *doc));
        }
        let fetches = by_split.into_iter().map(|(split, docs)| {
            let searcher = searchers[&split].clone();
            let ctx = ctx.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let mapper = ctx.builder.mapper();
                    docs.into_iter()
                        .map(|(position, address)| {
                            let doc: TantivyDocument =
                                searcher.doc(address).map_err(|e| Error::Index(e.to_string()))?;
                            let text =
                                |field| doc.get_first(field).and_then(|v| v.as_str()).map(str::to_owned);
                            let id = text(mapper.id_field()).unwrap_or_default();
                            let source = match (include_source, text(mapper.source_field())) {
                                (true, Some(raw)) => {
                                    Some(RawValue::from_string(raw).map_err(Error::internal)?)
                                }
                                _ => None,
                            };
                            Ok((position, id, source))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .await
                .map_err(join_err)?
            }
        });
        let mut loaded: Vec<(usize, String, Option<Box<RawValue>>)> =
            futures::future::try_join_all(fetches).await?.into_iter().flatten().collect();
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
