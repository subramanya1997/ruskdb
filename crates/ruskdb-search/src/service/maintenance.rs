//! Work that goes on beside searches: opening splits ahead of them and
//! keeping local copies.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Manifest, SplitMeta, split_key};
use ruskdb_split::SplitCache;
use serde_json::Value;
use tantivy::Searcher;

use super::{SearchService, join_err};
use crate::leaf::err;
use crate::nested::levels::levels_of;

/// Size of the ranges a split is downloaded in when preloading.
const PRELOAD_CHUNK: u64 = 8 << 20;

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
    /// norms. `store` is the compressed documents. Fields of nested objects
    /// are among them.
    pub async fn disk_usage(&self, index: &str) -> Result<Value> {
        let manifest = self.inner.metastore.refresh(index).await?;
        let ctx = self.context(&manifest)?;
        let mapper = ctx.builder.mapper();
        let opened = AtomicUsize::new(0);
        let mut fields: std::collections::BTreeMap<String, [u64; 5]> = Default::default();
        let (mut store, mut total) = (0u64, 0u64);
        for split in &manifest.splits {
            let open = self.reader(index, split, mapper, &opened).await?;
            let num_levels = mapper.levels().len();
            let look = move || {
                let of =
                    |searcher: &Searcher| searcher.space_usage().map_err(|e| Error::Index(e.to_string()));
                let mut usages = vec![of(&open.searcher)?];
                if let Some(levels) = levels_of(&open.searcher).map_err(err)? {
                    for level in 0..num_levels {
                        let Some(level) = levels.level(level)? else { continue };
                        usages.push(of(level.stats.searcher())?);
                    }
                }
                Ok::<_, Error>(usages)
            };
            let usages = tokio::task::spawn_blocking(look).await.map_err(join_err)??;
            total += usages.iter().map(|usage| usage.total().get_bytes()).sum::<u64>();
            for segment in usages.iter().flat_map(|usage| usage.segments()) {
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
        let mapper = ctx.builder.mapper();
        let opened = AtomicUsize::new(0);
        let mut loaded = 0;
        if let Some(cache) = &inner.config.split_cache
            && !cache.is_suspended()
        {
            loaded += self.sync_local(index, &manifest, cache).await?;
        }
        for split in &manifest.splits {
            let open = self.reader(index, split, mapper, &opened).await?;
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

    /// Keeps the registry and manifests fresh and splits open (and preloaded)
    /// for every index, so searches can use cached state without checking the
    /// bucket.
    pub fn spawn_maintenance(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let service = self.clone();
        tokio::spawn(async move {
            let mut indexes: Vec<String> = Vec::new();
            let mut round = 0u64;
            loop {
                // First, as every search needs it.
                if let Err(error) = service.inner.metastore.registry().refresh().await {
                    tracing::warn!(%error, "looking for changes of the registry failed");
                }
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
}
