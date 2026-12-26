//! Merges small splits into larger ones and deletes retired split objects.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, RetiredSplit, SplitMeta, deletes_key, now_ms, split_key};
use ruskdb_split::{
    MergedSegment, NestedParts, Part, ScratchDirectory, SegmentTable, SegmentVectors, SplitCache,
    TokenCounts, Versions, apply_deletes, build_split_file, check_files, combine_metas, complete_lengths,
    count_vectors, join_vectors, unpack_split_file,
};
use ruskdb_storage::Storage;
use tantivy::directory::Directory;
use tantivy::index::SegmentId;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, IndexWriter, SegmentReader};

use crate::ids::SplitLookup;
use crate::indexer::merge_time_range;
use crate::publish::Publisher;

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
    /// Shared with ingest, so splits it has open are not opened again.
    pub lookup: Option<&'a SplitLookup>,
}

impl MergeOptions<'_> {
    pub fn new(segment_target_docs: u64) -> Self {
        Self { segment_target_docs, concurrent_merges: 2, split_cache: None, lookup: None }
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
    let MergeOptions { segment_target_docs, concurrent_merges, split_cache, lookup } = options;
    let own_lookup = lookup.is_none().then(|| SplitLookup::new(storage.clone(), metastore.clone(), None));
    let lookup = lookup.or(own_lookup.as_ref()).expect("one of the two");
    let started = Instant::now();
    // Oldest first, so segments that end up side by side (and get merged
    // together) cover adjacent stretches of time.
    let mut ordered = inputs.to_vec();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    let inputs = &ordered[..];
    std::fs::create_dir_all(data_dir).map_err(Error::internal)?;
    let dir = tempfile::Builder::new().prefix("merge-").tempdir_in(data_dir).map_err(Error::internal)?;
    let scratch = ScratchDirectory::open(dir.path())?;

    // Splits go bucket -> local file -> unpacked index files, one at a
    // time, so memory use does not depend on how large the splits are.
    let mut unpacked = Vec::with_capacity(inputs.len());
    let mut deleted = Vec::with_capacity(inputs.len());
    let mut numbers = Vec::with_capacity(inputs.len());
    for split in inputs {
        deleted.push(lookup.deleted(index, split).await?);
        numbers.push((split.first_seq_no, lookup.versions(index, split).await?));
        let (target, footer_offset) = (scratch.clone(), split.footer_offset);
        // A copy already on local disk saves the download.
        if let Some(held) = split_cache.and_then(|cache| cache.file(index, &split.id)) {
            let target = target.clone();
            let files = tokio::task::spawn_blocking(move || unpack_split_file(&held, footer_offset, &target))
                .await
                .map_err(Error::internal)?;
            if let Ok(files) = files {
                unpacked.push(files);
                continue;
            }
        }
        let key = split_key(index, &split.id);
        let local = dir.path().join("input.split");
        storage
            .download(&key, &local)
            .await?
            .ok_or_else(|| Error::Storage(format!("split object {key} is missing")))?;
        let files = tokio::task::spawn_blocking(move || {
            let files = unpack_split_file(&local, footer_offset, &target);
            let _ = std::fs::remove_file(&local);
            files
        })
        .await
        .map_err(Error::internal)??;
        unpacked.push(files);
    }

    let bundle = dir.path().join("split.bundle");
    let dropped = deleted.clone();
    let of_vectors: BTreeSet<String> =
        inputs.iter().flat_map(|split| split.vectors.keys()).cloned().collect();
    let (built, vectors) = tokio::task::spawn_blocking(move || {
        let err = |e: &dyn std::fmt::Display| Error::Index(e.to_string());
        // Every split's segment files now sit side by side (names are unique
        // UUIDs); write one meta.json that lists all of their segments.
        let mut counts = TokenCounts::default();
        // Segments of splits that may have a wrong number of words.
        let mut uncounted = HashSet::new();
        let mut parsed = Vec::with_capacity(unpacked.len());
        let mut nested = NestedParts::default();
        // The commit that wrote each segment, unless it has been merged.
        let mut commits = HashMap::new();
        // Documents in each segment, deleted ones included.
        let mut sizes = HashMap::new();
        // Segments nothing is left of. Tantivy forgets them at some point of
        // the first merge, and then fails to find them for the next.
        let mut dead = Vec::new();
        for ((files, dropped), numbers) in unpacked.iter().zip(&dropped).zip(&numbers) {
            let meta = apply_deletes(&files.meta, dropped, &scratch)?;
            nested.add(files.levels.as_deref())?;
            let mut meta: serde_json::Value = serde_json::from_slice(&meta).map_err(|e| err(&e))?;
            let own_counts = TokenCounts::of_meta(&meta);
            if let Some(segments) = meta["segments"].as_array_mut() {
                for id in segments.iter().filter_map(|segment| segment["segment_id"].as_str()) {
                    let segment = SegmentId::from_uuid_string(id).map_err(|e| err(&e))?;
                    if !own_counts.knows(segment) {
                        uncounted.insert(segment);
                    }
                }
                segments.retain(|segment| {
                    let id = segment["segment_id"].as_str().unwrap_or_default().replace('-', "");
                    let docs = segment["max_doc"].as_u64().unwrap_or(0);
                    sizes.insert(id.clone(), docs as u32);
                    let is_dead = segment["deletes"]["num_deleted_docs"].as_u64() == Some(docs);
                    if is_dead {
                        dead.push(id);
                    } else {
                        commits.insert(id, numbers);
                    }
                    !is_dead
                });
            }
            counts.extend(own_counts);
            parsed.push(meta);
        }
        let combined = combine_metas(parsed)?;
        let combined = serde_json::to_vec(&combined).map_err(|e| err(&e))?;
        scratch.atomic_write(Path::new("meta.json"), &combined).map_err(|e| err(&e))?;

        let index = Index::open(scratch.clone()).map_err(|e| err(&e))?;
        check_files(&index)?;
        complete_lengths(&index)?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 64 << 20).map_err(|e| err(&e))?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // Merge neighbouring segments into groups of about the target size.
        // Segments already that large are left as they are, so a document
        // stops being rewritten once its segment is full, or once documents
        // of it have been deleted, which only rewriting leaves out.
        let mut groups: Vec<Vec<SegmentId>> = Vec::new();
        let (mut group, mut docs) = (Vec::new(), 0u64);
        let mut shrunk = std::collections::HashSet::new();
        for segment in index.searchable_segment_metas().map_err(|e| err(&e))? {
            group.push(segment.id());
            // Nested objects are as much work as documents.
            docs += nested.num_objects(&segment.id().uuid_string());
            if segment.has_deletes() {
                shrunk.insert(segment.id());
            }
            docs += u64::from(segment.num_docs());
            if docs >= segment_target_docs.max(1) {
                groups.push(std::mem::take(&mut group));
                docs = 0;
            }
        }
        if !group.is_empty() {
            groups.push(group);
        }
        let pending: Vec<&Vec<_>> =
            groups.iter().filter(|g| g.len() > 1 || g.iter().any(|s| shrunk.contains(s))).collect();
        let mut to_count = Vec::new();
        let mut became: HashMap<SegmentId, Option<SegmentId>> = HashMap::new();
        let tables = number_tables(&index, &scratch, &commits)?;
        for pair in pending.chunks(concurrent_merges.max(1)) {
            let merges: Vec<_> = pair.iter().map(|g| (g, writer.merge(g))).collect();
            for (group, merge) in merges {
                let merged = merge.wait().map_err(|e| err(&e))?;
                became.insert(group[0], merged.as_ref().map(|segment| segment.id()));
                let parts: Vec<_> = group.iter().filter_map(|id| tables.get(id)).collect();
                if let Some(merged) = &merged {
                    let table = SegmentTable::joined(parts.iter().map(|(table, segment)| {
                        let alive = segment.alive_bitset();
                        (table, move |doc| alive.is_none_or(|alive| alive.is_alive(doc)))
                    }));
                    if parts.len() != group.len() || table.num_docs() != merged.max_doc() {
                        return Err(Error::Internal(
                            "a merged segment has other documents than its parts".into(),
                        ));
                    }
                    table.write(&scratch, &merged.id().uuid_string())?;
                    let vectors = group.iter().zip(&parts).map(|(id, (_, segment))| {
                        let alive = segment.alive_bitset();
                        Ok(Part {
                            vectors: SegmentVectors::open(index.directory(), &id.uuid_string())?,
                            max_doc: segment.max_doc(),
                            is_alive: Box::new(move |doc| alive.is_none_or(|alive| alive.is_alive(doc))),
                        })
                    });
                    let vectors: Vec<Part<'_>> = vectors.collect::<Result<_>>()?;
                    join_vectors(&scratch, &merged.id().uuid_string(), merged.max_doc(), &vectors)?;
                }
                if group.iter().any(|s| shrunk.contains(s) || counts.covers(*s) || uncounted.contains(s)) {
                    to_count.extend(merged.map(|segment| segment.id()));
                }
            }
        }
        writer.wait_merging_threads().map_err(|e| err(&e))?;
        let merged: HashSet<SegmentId> = pending.into_iter().flatten().copied().collect();
        for (id, (table, _)) in tables.iter().filter(|(id, _)| !merged.contains(id)) {
            table.write(&scratch, &id.uuid_string())?;
        }
        for segment in index.searchable_segments().map_err(|e| err(&e))? {
            if to_count.contains(&segment.id()) || uncounted.contains(&segment.id()) {
                counts.count(&SegmentReader::open(&segment).map_err(|e| err(&e))?)?;
            }
        }
        counts.write(&scratch)?;
        let merged = groups.iter().map(|group| MergedSegment {
            parts: group.iter().map(|id| id.uuid_string()).collect(),
            merged: became.get(&group[0]).copied().unwrap_or(Some(group[0])).map(|id| id.uuid_string()),
        });
        let dead = dead.into_iter().map(|id| MergedSegment { parts: vec![id], merged: None });
        nested.merge(&scratch, merged.chain(dead).collect(), &sizes, &dropped, concurrent_merges)?;
        let vectors = count_vectors(&index, &scratch, of_vectors.iter().map(String::as_str))?;
        Ok::<_, Error>((build_split_file(&scratch, &bundle)?, vectors))
    })
    .await
    .map_err(Error::internal)??;

    let split_id = ulid::Ulid::new().to_string().to_lowercase();
    let mut output = SplitMeta {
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
        deletes: None,
        first_seq_no: 0,
        versions: None,
        vectors,
        crc32: None,
        suggested_bytes: built.suggested_bytes,
    };
    let expected: u64 = inputs.iter().map(|s| s.num_docs).sum();
    if output.num_docs != expected {
        return Err(Error::Internal(format!(
            "merge of {} splits produced {} docs, expected {expected}",
            inputs.len(),
            output.num_docs
        )));
    }
    output.crc32 = Some(storage.put_file(&split_key(index, &split_id), &built.path).await?.crc32);
    let adopted = split_cache.is_some_and(|c| c.adopt(index, &split_id, &built.path, built.size_bytes));

    let publisher = Publisher { index, uuid: "", storage, metastore, lookup };
    let committed = publisher.replace(inputs, &deleted, &output).await;
    match &committed {
        Ok(()) => lookup.forget(inputs).await,
        Err(failed) if !failed.uncertain => publisher.discard(&split_id).await,
        Err(_) => {}
    }
    if let Some(cache) = split_cache {
        match &committed {
            // The inputs are no longer searched; free their space now.
            Ok(_) => inputs.iter().for_each(|input| cache.remove(index, &input.id)),
            Err(_) if adopted => cache.remove(index, &split_id),
            Err(_) => {}
        }
    }
    committed.map_err(|failed| failed.error)?;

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

/// The versions and sequence numbers in each segment of the `index`, along
/// with the segment. `commits` has the first number of the commit that wrote
/// it, and the versions that brought.
fn number_tables(
    index: &Index,
    scratch: &ScratchDirectory,
    commits: &HashMap<String, &(u64, Versions)>,
) -> Result<HashMap<SegmentId, (SegmentTable, SegmentReader)>> {
    let mut tables = HashMap::new();
    for segment in index.searchable_segments().map_err(|e| Error::Index(e.to_string()))? {
        let id = segment.id();
        let reader = SegmentReader::open(&segment).map_err(|e| Error::Index(e.to_string()))?;
        let table = match SegmentTable::read_from(scratch, &id.uuid_string())? {
            Some(table) => table,
            None => {
                let commit = commits.get(&id.uuid_string());
                let (first, versions) = commit
                    .ok_or_else(|| Error::Internal(format!("no split has segment {}", id.uuid_string())))?;
                SegmentTable::of_commit(&reader, *first, versions)?
            }
        };
        tables.insert(id, (table, reader));
    }
    Ok(tables)
}

/// Deletes the objects of splits, and lists of deleted documents, retired
/// more than `grace` ago and drops them from the manifest. What a pinned
/// version refers to stays for another time. Returns how many were deleted.
pub async fn collect_garbage(
    storage: &Storage,
    metastore: &Metastore,
    index: &str,
    grace: Duration,
) -> Result<usize> {
    let manifest = metastore.refresh(index).await?;
    let expired = |now: u64, retired: &[RetiredSplit]| -> HashSet<String> {
        let cutoff = now.saturating_sub(grace.as_millis() as u64);
        retired.iter().filter(|r| r.retired_at_ms <= cutoff).map(|r| r.id.clone()).collect()
    };
    let expired = |now: u64| (expired(now, &manifest.retired), expired(now, &manifest.retired_deletes));
    let now = now_ms();
    let (mut splits, mut deletes) = expired(now);
    if !splits.is_empty() || !deletes.is_empty() {
        // The clock of this node may be ahead.
        (splits, deletes) = expired(now.min(metastore.bucket_time().await?));
        let pinned = metastore.pinned(index, &manifest.uuid).await?;
        splits.retain(|id| !pinned.contains(id));
        deletes.retain(|id| !pinned.contains(id));
    }
    if splits.is_empty() && deletes.is_empty() {
        return Ok(0);
    }
    // Objects first: if we crash in between, the manifest still lists them
    // as retired and the next run deletes them again (delete is idempotent).
    let mut objects: Vec<String> = splits.iter().map(|id| split_key(index, id)).collect();
    objects.extend(deletes.iter().map(|id| deletes_key(index, id)));
    storage.delete_all(objects).await?;
    metastore
        .commit(index, |m| {
            m.retired.retain(|r| !splits.contains(&r.id));
            m.retired_deletes.retain(|r| !deletes.contains(&r.id));
            Ok(())
        })
        .await?;
    Ok(splits.len() + deletes.len())
}
