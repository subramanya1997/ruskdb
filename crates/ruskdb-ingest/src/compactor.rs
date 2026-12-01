//! Merges small splits into larger ones and deletes retired split objects.

use std::path::Path;
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, RetiredSplit, SplitMeta, now_ms, split_key};
use ruskdb_split::{SplitCache, build_split_file, unpack_split_file};
use ruskdb_storage::Storage;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, IndexWriter};

use crate::indexer::merge_time_range;

#[derive(Debug, Clone)]
pub struct MergeReport {
    pub index: String,
    pub inputs: usize,
    pub split_id: String,
    pub num_docs: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub elapsed: Duration,
}

/// How a merge is carried out.
#[derive(Debug, Clone, Copy)]
pub struct MergeOptions<'a> {
    /// Segments inside the merged split are grown to about this many
    /// documents and then left alone.
    pub segment_target_docs: u64,
    /// Segment merges run at once. More finishes sooner and takes more
    /// cores from ingest and search while it runs.
    pub concurrent_merges: usize,
    /// Local split copies: inputs held there are not downloaded, and the
    /// output is added to it.
    pub split_cache: Option<&'a SplitCache>,
}

impl MergeOptions<'_> {
    pub fn new(segment_target_docs: u64) -> Self {
        Self { segment_target_docs, concurrent_merges: 2, split_cache: None }
    }
}

/// Merges `inputs` into one split and swaps it into the manifest atomically.
pub async fn merge_splits(
    storage: &Storage,
    metastore: &Metastore,
    index: &str,
    inputs: &[SplitMeta],
    data_dir: &Path,
    options: MergeOptions<'_>,
) -> Result<MergeReport> {
    let MergeOptions { segment_target_docs, concurrent_merges, split_cache } = options;
    let started = Instant::now();
    // Oldest first, so segments that end up side by side (and get merged
    // together) cover adjacent stretches of time.
    let mut ordered = inputs.to_vec();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    let inputs = &ordered[..];
    std::fs::create_dir_all(data_dir).map_err(Error::internal)?;
    let dir = tempfile::Builder::new().prefix("merge-").tempdir_in(data_dir).map_err(Error::internal)?;

    // Splits go bucket -> local file -> unpacked index files, one at a
    // time, so memory use does not depend on how large the splits are.
    let mut metas = Vec::with_capacity(inputs.len());
    for split in inputs {
        let (target, footer_offset) = (dir.path().to_path_buf(), split.footer_offset);
        // A copy already on local disk saves the download.
        if let Some(held) = split_cache.and_then(|cache| cache.file(index, &split.id)) {
            let target = target.clone();
            let unpacked =
                tokio::task::spawn_blocking(move || unpack_split_file(&held, footer_offset, &target))
                    .await
                    .map_err(Error::internal)?;
            if let Ok(meta) = unpacked {
                metas.push(meta);
                continue;
            }
        }
        let key = split_key(index, &split.id);
        let local = dir.path().join("input.split");
        storage
            .download(&key, &local)
            .await?
            .ok_or_else(|| Error::NotFound(format!("split object {key}")))?;
        let meta = tokio::task::spawn_blocking(move || {
            let meta = unpack_split_file(&local, footer_offset, &target);
            let _ = std::fs::remove_file(&local);
            meta
        })
        .await
        .map_err(Error::internal)??;
        metas.push(meta);
    }

    let path = dir.path().to_path_buf();
    let built = tokio::task::spawn_blocking(move || {
        let err = |e: &dyn std::fmt::Display| Error::Index(e.to_string());
        // Every split's segment files now sit side by side (names are unique
        // UUIDs); write one meta.json that lists all of their segments.
        let mut combined: Option<serde_json::Value> = None;
        for meta in &metas {
            let mut meta: serde_json::Value = serde_json::from_slice(meta).map_err(|e| err(&e))?;
            match &mut combined {
                None => combined = Some(meta),
                Some(all) => {
                    let segments = meta["segments"].take();
                    let (Some(dst), serde_json::Value::Array(src)) =
                        (all["segments"].as_array_mut(), segments)
                    else {
                        return Err(Error::Index("split meta.json has no segments".into()));
                    };
                    dst.extend(src);
                    let opstamp = all["opstamp"].as_u64().max(meta["opstamp"].as_u64());
                    all["opstamp"] = opstamp.into();
                }
            }
        }
        let combined = combined.ok_or_else(|| Error::invalid("nothing to merge"))?;
        std::fs::write(path.join("meta.json"), serde_json::to_vec(&combined).map_err(|e| err(&e))?)
            .map_err(|e| err(&e))?;

        let index = Index::open_in_dir(&path).map_err(|e| err(&e))?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 64 << 20).map_err(|e| err(&e))?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // Merge neighbouring segments into groups of about the target size.
        // Segments already that large are left as they are, so a document
        // stops being rewritten once its segment is full.
        let mut groups: Vec<Vec<tantivy::index::SegmentId>> = Vec::new();
        let (mut group, mut docs) = (Vec::new(), 0u64);
        for segment in index.searchable_segment_metas().map_err(|e| err(&e))? {
            group.push(segment.id());
            docs += u64::from(segment.num_docs());
            if docs >= segment_target_docs.max(1) {
                groups.push(std::mem::take(&mut group));
                docs = 0;
            }
        }
        if !group.is_empty() {
            groups.push(group);
        }
        let pending: Vec<&Vec<_>> = groups.iter().filter(|g| g.len() > 1).collect();
        for pair in pending.chunks(concurrent_merges.max(1)) {
            let merges: Vec<_> = pair.iter().map(|g| writer.merge(g)).collect();
            for merge in merges {
                merge.wait().map_err(|e| err(&e))?;
            }
        }
        writer.wait_merging_threads().map_err(|e| err(&e))?;
        build_split_file(&path, &path.join("split.bundle"))
    })
    .await
    .map_err(Error::internal)??;

    let split_id = ulid::Ulid::new().to_string().to_lowercase();
    let output = SplitMeta {
        id: split_id.clone(),
        num_docs: built.num_docs,
        size_bytes: built.size_bytes,
        footer_offset: built.footer_offset,
        time_range: inputs.iter().fold(None, |acc, s| merge_time_range(acc, s.time_range)),
        // Known only if every input knew; then it is their union.
        multi_valued_fields: inputs
            .iter()
            .map(|s| s.multi_valued_fields.clone())
            .collect::<Option<Vec<Vec<String>>>>()
            .map(|lists| {
                let mut all: Vec<String> = lists.into_iter().flatten().collect();
                all.sort();
                all.dedup();
                all
            }),
        created_at_ms: now_ms(),
    };
    let expected: u64 = inputs.iter().map(|s| s.num_docs).sum();
    if output.num_docs != expected {
        return Err(Error::Internal(format!(
            "merge of {} splits produced {} docs, expected {expected}",
            inputs.len(),
            output.num_docs
        )));
    }
    storage.put_file(&split_key(index, &split_id), &built.path).await?;
    let adopted = split_cache.is_some_and(|c| c.adopt(index, &split_id, &built.path, built.size_bytes));

    let committed = metastore
        .commit(index, |m| {
            // Another compactor may have taken some inputs already. Merging
            // them again would duplicate their documents, so give up.
            if !inputs.iter().all(|i| m.splits.iter().any(|s| s.id == i.id)) {
                return Err(Error::Conflict("merge inputs are no longer live".into()));
            }
            m.splits.retain(|s| !inputs.iter().any(|i| i.id == s.id));
            m.splits.push(output.clone());
            let retired_at_ms = now_ms();
            m.retired.extend(inputs.iter().map(|i| RetiredSplit { id: i.id.clone(), retired_at_ms }));
            Ok(())
        })
        .await;
    if let Some(cache) = split_cache {
        match &committed {
            // The inputs are no longer searched; free their space now.
            Ok(_) => inputs.iter().for_each(|input| cache.remove(index, &input.id)),
            Err(_) if adopted => cache.remove(index, &split_id),
            Err(_) => {}
        }
    }
    committed?;

    Ok(MergeReport {
        index: index.to_string(),
        inputs: inputs.len(),
        split_id,
        num_docs: output.num_docs,
        input_bytes: inputs.iter().map(|s| s.size_bytes).sum(),
        output_bytes: output.size_bytes,
        elapsed: started.elapsed(),
    })
}

/// Deletes the objects of splits retired more than `grace` ago and drops
/// them from the manifest. Returns how many were deleted.
pub async fn collect_garbage(
    storage: &Storage,
    metastore: &Metastore,
    index: &str,
    grace: Duration,
) -> Result<usize> {
    let manifest = metastore.refresh(index).await?;
    let cutoff = now_ms().saturating_sub(grace.as_millis() as u64);
    let expired: Vec<String> =
        manifest.retired.iter().filter(|r| r.retired_at_ms <= cutoff).map(|r| r.id.clone()).collect();
    if expired.is_empty() {
        return Ok(0);
    }
    // Objects first: if we crash in between, the manifest still lists them
    // as retired and the next run deletes them again (delete is idempotent).
    for id in &expired {
        storage.delete(&split_key(index, id)).await?;
    }
    metastore
        .commit(index, |m| {
            m.retired.retain(|r| !expired.contains(&r.id));
            Ok(())
        })
        .await?;
    Ok(expired.len())
}
