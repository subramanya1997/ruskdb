//! Carries nested objects along when the documents they are in are merged.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;
use tantivy::directory::Directory;
use tantivy::fastfield::AliveBitSet;
use tantivy::indexer::merge_filtered_segments;
use tantivy::{DocId, Index, Segment, SegmentReader};

use super::{LEVELS_FILE, LevelDirectory, LevelFile, LevelsFile, Links, in_parallel};
use crate::deletes::DeletedDocs;
use crate::grow::{check_files, combine_metas, complete_lengths};
use crate::index_err;
use crate::scratch::ScratchDirectory;
use crate::tokens::TokenCounts;
use crate::vectors::{Part, SegmentVectors, join_vectors};

/// What has become of some segments. Of those that stay as they are, there
/// is one, and it is `merged` as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedSegment {
    pub parts: Vec<String>,
    /// `None` if nothing is left of them.
    pub merged: Option<String>,
}

/// Which documents of a segment are left. Those that are keep their order.
#[derive(Debug, Clone, Default)]
struct Kept {
    docs: DocId,
    /// Those that are not, in order.
    deleted: Vec<DocId>,
}

impl Kept {
    fn left(&self) -> DocId {
        self.docs - self.deleted.len() as DocId
    }

    fn alive(&self) -> Option<AliveBitSet> {
        if self.deleted.is_empty() {
            return None;
        }
        let mut alive = tantivy_common::BitSet::with_max_value_and_full(self.docs);
        self.deleted.iter().for_each(|doc| alive.remove(*doc));
        Some(AliveBitSet::from(tantivy_common::ReadOnlyBitSet::from(&alive)))
    }

    /// The segment with its vectors, to be joined with others.
    fn part_with(&self, vectors: SegmentVectors) -> Part<'_> {
        let is_alive = Box::new(|doc| self.deleted.binary_search(&doc).is_err());
        Part { vectors, max_doc: self.docs, is_alive }
    }
}

/// The nested objects of splits that are being merged.
#[derive(Default)]
pub struct NestedParts {
    /// By path, which has every level after the one around it.
    levels: BTreeMap<String, Vec<LevelFile>>,
    /// Objects by the segment of documents they are in.
    objects: HashMap<String, u64>,
}

impl NestedParts {
    /// Adds what a split says about its nested objects, if it has any.
    pub fn add(&mut self, file: Option<&[u8]>) -> Result<()> {
        let Some(file) = file else { return Ok(()) };
        // From a segment to that of the documents around.
        let mut documents: HashMap<String, String> = HashMap::new();
        for level in LevelsFile::parse(file)?.levels {
            let segments = level.meta["segments"].as_array().into_iter().flatten();
            let count = |segment: &Value| {
                Some((segment["segment_id"].as_str()?.replace('-', ""), segment["max_doc"].as_u64()?))
            };
            let counts: HashMap<String, u64> = segments.filter_map(count).collect();
            for (around, id) in &level.segments {
                let outermost = documents.get(around).unwrap_or(around).clone();
                *self.objects.entry(outermost.clone()).or_default() += counts.get(id).copied().unwrap_or(0);
                documents.insert(id.clone(), outermost);
            }
            self.levels.entry(level.path.clone()).or_default().push(level);
        }
        Ok(())
    }

    /// How many objects the documents of a segment have.
    pub fn num_objects(&self, segment: &str) -> u64 {
        self.objects.get(segment).copied().unwrap_or(0)
    }

    /// Merges the objects as their documents have been, whose `segments` come
    /// with how many each had. `deleted` are those that are left out. The
    /// files of all splits are in `scratch`.
    pub fn merge(
        self,
        scratch: &ScratchDirectory,
        documents: Vec<MergedSegment>,
        segments: &HashMap<String, DocId>,
        deleted: &[Arc<DeletedDocs>],
        threads: usize,
    ) -> Result<()> {
        if self.levels.is_empty() {
            return Ok(());
        }
        let mut kept: HashMap<String, Kept> = segments
            .iter()
            .map(|(id, docs)| (id.clone(), Kept { docs: *docs, deleted: Vec::new() }))
            .collect();
        for (segment, doc) in deleted.iter().flat_map(|deleted| deleted.iter()) {
            if let Some(kept) = kept.get_mut(segment) {
                kept.deleted.push(doc);
            }
        }
        // For each level, by its path: what became of its segments.
        let mut merged = HashMap::from([(None, documents)]);
        let mut files = Vec::new();
        for (path, parts) in self.levels {
            let above = parts.first().and_then(|part| part.above.clone());
            if parts.iter().any(|part| part.above != above) {
                return Err(index_err(format!("[{path}] is in different objects in splits to merge")));
            }
            let around = merged.get(&above).ok_or_else(|| {
                index_err(format!("a split to merge has nested objects at [{path}] in none"))
            })?;
            let (file, became) = Merge { scratch, threads, kept: &mut kept }.level(parts, around)?;
            files.extend(file);
            merged.insert(Some(path), became);
        }
        if files.is_empty() {
            return Ok(());
        }
        let file = serde_json::to_vec(&LevelsFile::new(files)).map_err(index_err)?;
        scratch.atomic_write(Path::new(LEVELS_FILE), &file).map_err(index_err)
    }
}

/// What a group of segments becomes.
enum Next {
    /// The segment stays, but its links may have changed.
    Stays(String),
    Merged(Vec<Segment>),
}

struct Merge<'a> {
    scratch: &'a ScratchDirectory,
    threads: usize,
    /// Of the segments of all levels so far.
    kept: &'a mut HashMap<String, Kept>,
}

impl Merge<'_> {
    /// Leaves out the objects whose parents are left out.
    fn leave_out(&mut self, links: &Links, around: &str) -> Result<Kept> {
        let missing = || index_err(format!("nested objects in segment {around}, which is not there"));
        let around = self.kept.get(around).ok_or_else(missing)?;
        if around.docs != links.num_parents() {
            return Err(index_err("a split to merge is damaged: nested objects of other documents"));
        }
        let deleted = around.deleted.iter().flat_map(|parent| links.objects(*parent)).collect();
        Ok(Kept { docs: links.num_objects(), deleted })
    }

    /// Merges the segments of one level as the groups `around` them have
    /// been. Returns what is left of it, and what became of its segments.
    fn level(
        mut self,
        parts: Vec<LevelFile>,
        around: &[MergedSegment],
    ) -> Result<(Option<LevelFile>, Vec<MergedSegment>)> {
        let (path, above) = match parts.first() {
            Some(first) => (first.path.clone(), first.above.clone()),
            None => return Ok((None, Vec::new())),
        };
        let mut counts = TokenCounts::default();
        let (mut metas, mut by_parent) = (Vec::with_capacity(parts.len()), HashMap::new());
        for part in parts {
            counts.extend(TokenCounts::of_meta(&part.meta));
            metas.push(part.meta);
            by_parent.extend(part.segments);
        }
        let mut meta = combine_metas(metas)?;
        let directory = LevelDirectory::with_meta(self.scratch.clone(), meta.to_string().into_bytes());
        let index = Index::open(directory).map_err(index_err)?;
        check_files(&index)?;
        complete_lengths(&index)?;
        let segments = index.searchable_segments().map_err(index_err)?;
        let segments: HashMap<String, Segment> =
            segments.into_iter().map(|segment| (segment.id().uuid_string(), segment)).collect();
        let mut links = HashMap::new();
        for (parents, id) in &by_parent {
            let of_segment = Links::open(self.scratch, id)?;
            let kept = self.leave_out(&of_segment, parents)?;
            self.kept.insert(id.clone(), kept);
            links.insert(id.clone(), of_segment);
        }

        // What there is to do for each group that has any objects left.
        let mut tasks = Vec::new();
        let mut became = Vec::new();
        for group in around {
            let Some(target) = &group.merged else { continue };
            let ids: Vec<&String> = group.parts.iter().filter_map(|part| by_parent.get(part)).collect();
            let left: Vec<&String> =
                ids.into_iter().filter(|id| self.kept.get(*id).is_some_and(|kept| kept.left() > 0)).collect();
            let next = match left[..] {
                [] => continue,
                [id] if self.kept[id].deleted.is_empty() => Next::Stays(id.clone()),
                _ => {
                    let segments = left.iter().map(|id| segments.get(*id).cloned());
                    let segments: Option<Vec<_>> = segments.collect();
                    Next::Merged(segments.ok_or_else(|| index_err("nested objects of no segment"))?)
                }
            };
            tasks.push((group, target.clone(), left.into_iter().cloned().collect::<Vec<_>>(), next));
        }
        let kept = &*self.kept;
        let settings = index.settings();
        let results = in_parallel(self.threads, tasks, |(group, target, parts, next)| {
            let (id, meta) = match next {
                Next::Stays(id) => (id, None),
                Next::Merged(segments) => {
                    let alive = parts.iter().map(|id| kept[id].alive()).collect();
                    let output = LevelDirectory::new(self.scratch.clone());
                    let merged = merge_filtered_segments(&segments, settings.clone(), alive, output.clone());
                    let ids = merged.and_then(|merged| merged.searchable_segment_ids()).map_err(index_err)?;
                    let id = ids.first().ok_or_else(|| index_err("merging nested objects left nothing"))?;
                    let id = id.uuid_string();
                    let vectors = parts.iter().map(|part| {
                        let vectors = SegmentVectors::open(index.directory(), part)?;
                        Ok(kept[part].part_with(vectors))
                    });
                    let vectors = vectors.collect::<Result<Vec<_>>>()?;
                    let left = parts.iter().map(|part| kept[part].left()).sum();
                    join_vectors(self.scratch, &id, left, &vectors)?;
                    (id, Some(output.meta()?))
                }
            };
            // A segment that stays has the same links if its parents stayed.
            if meta.is_some() || group.parts.len() > 1 || group.merged.as_ref() != group.parts.first() {
                let (parents, num_parents) = joined(group, &by_parent, &links, kept)?;
                Links::write(self.scratch, &id, &parents, num_parents)?;
            }
            Ok((target, parts, id, meta))
        })?;

        let mut files = BTreeMap::new();
        let mut merged_metas = Vec::new();
        for (target, parts, id, merged) in results {
            if let Some(merged) = merged {
                merged_metas.push((parts.clone(), merged));
            }
            files.insert(target, id.clone());
            became.push(MergedSegment { parts, merged: Some(id) });
        }
        if files.is_empty() {
            return Ok((None, became));
        }
        let is_left = |segment: &Value| {
            let id = segment["segment_id"].as_str().unwrap_or_default().replace('-', "");
            files.values().any(|left| *left == id)
        };
        let mut left: Vec<Value> = meta["segments"].as_array().cloned().unwrap_or_default();
        left.retain(is_left);
        let mut to_count = Vec::new();
        for (parts, merged) in &mut merged_metas {
            let covered = |id: &String| segments.get(id).is_some_and(|segment| counts.covers(segment.id()));
            if parts.iter().any(|id| !kept[id].deleted.is_empty() || covered(id)) {
                to_count.extend(merged["segments"][0]["segment_id"].as_str().map(|id| id.replace('-', "")));
            }
            if let Some(segments) = merged["segments"].as_array_mut() {
                left.append(segments);
            }
        }
        meta["segments"] = left.into();
        let directory = LevelDirectory::with_meta(self.scratch.clone(), meta.to_string().into_bytes());
        for segment in
            Index::open(directory).and_then(|index| index.searchable_segments()).map_err(index_err)?
        {
            if to_count.contains(&segment.id().uuid_string()) {
                counts.count(&SegmentReader::open(&segment).map_err(index_err)?)?;
            }
        }
        counts.record(&mut meta)?;
        Ok((Some(LevelFile { path, above, meta, segments: files }), became))
    }
}

/// The parents of all objects that are left of a group, as they are numbered
/// once it has been merged, and how many parents that has.
fn joined(
    group: &MergedSegment,
    by_parent: &HashMap<String, String>,
    links: &HashMap<String, Links>,
    kept: &HashMap<String, Kept>,
) -> Result<(Vec<u64>, DocId)> {
    let mut all = Vec::new();
    let mut before = 0;
    for part in &group.parts {
        let around = kept.get(part).ok_or_else(|| index_err("a merged segment that is not there"))?;
        if let Some(links) = by_parent.get(part).and_then(|id| links.get(id)) {
            let mut deleted = around.deleted.iter().peekable();
            let mut gone = 0;
            for object in 0..links.num_objects() {
                let parent = links.parent(object);
                while deleted.next_if(|doc| **doc < parent).is_some() {
                    gone += 1;
                }
                if deleted.peek().is_none_or(|doc| **doc != parent) {
                    all.push(before + u64::from(parent - gone));
                }
            }
        }
        before += u64::from(around.left());
    }
    let parents = DocId::try_from(before).map_err(|_| index_err("too many documents in a segment"))?;
    Ok((all, parents))
}
