//! Adds the nested objects of its documents to an index.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use ruskdb_common::{Error, Result};
use tantivy::directory::Directory;
use tantivy::{Index, SegmentReader, SingleSegmentIndexWriter, TantivyDocument};

use super::{LEVELS_FILE, LevelDirectory, LevelFile, LevelsFile, Links, Objects, in_parallel};
use crate::grow::combine_metas;
use crate::index_err;
use crate::mapper::DocMapper;
use crate::numbers::{place, places};
use crate::scratch::ScratchDirectory;
use crate::tokens::TokenCounts;
use crate::vectors::{Owner, SpooledVectors};

/// The objects of one level that go into one segment.
#[derive(Default)]
struct Segment {
    docs: Vec<TantivyDocument>,
    /// By whom the vectors of each are known, if any have some.
    owners: Vec<Owner>,
    parents: Vec<u64>,
    num_parents: u32,
}

/// Bytes for the table of words that is there to begin with. It grows.
fn room(docs: usize) -> usize {
    (docs * 500).clamp(1 << 20, 64 << 20)
}

fn write(
    scratch: &ScratchDirectory,
    mapper: &DocMapper,
    segment: Segment,
    vectors: &SpooledVectors,
) -> Result<(String, serde_json::Value)> {
    let directory = LevelDirectory::new(scratch.clone());
    let mut writer: SingleSegmentIndexWriter = Index::builder()
        .schema(mapper.schema().clone())
        .settings(mapper.index_settings())
        .tokenizers(mapper.tokenizers().clone())
        .single_segment_index_writer(directory.clone(), room(segment.docs.len()))
        .map_err(index_err)?;
    for doc in segment.docs {
        writer.add_document(doc).map_err(index_err)?;
    }
    let index = writer.finalize().map_err(index_err)?;
    let ids = index.searchable_segment_ids().map_err(index_err)?;
    let id = ids.first().ok_or_else(|| Error::Internal("nested objects left no segment".into()))?;
    let id = id.uuid_string();
    Links::write(scratch, &id, &segment.parents, segment.num_parents)?;
    if let Ok(count @ 1..) = u32::try_from(segment.owners.len()) {
        let owner = |object: u32| segment.owners.get(object as usize).copied();
        vectors.write(&id, count, &mapper.vectors, owner)?;
    }
    Ok((id, directory.meta()?))
}

/// The objects of the documents in one segment, by the number of their level.
fn of_segment(
    documents: &SegmentReader,
    mapper: &DocMapper,
    objects: &mut HashMap<u64, Vec<Objects>>,
    vectors: &SpooledVectors,
) -> Result<Vec<Segment>> {
    let levels = mapper.levels();
    let has_vectors: Vec<bool> = levels.iter().map(|level| vectors.has_any(&level.mapper.vectors)).collect();
    let mut found: Vec<Segment> = Vec::new();
    found.resize_with(levels.len(), Segment::default);
    let places = places(documents)?.ok_or_else(|| index_err("an index this old has no nested objects"))?;
    for doc in 0..documents.max_doc() {
        let place = place(&places, doc);
        let Some(of_doc) = objects.remove(&place) else { continue };
        // Where those of this document begin at each level.
        let starts: Vec<u64> = found.iter().map(|segment| segment.docs.len() as u64).collect();
        for Objects { path, docs } in of_doc {
            let number = levels.iter().position(|level| level.path == path).ok_or_else(|| {
                Error::Internal(format!("nested objects at [{path}], which the mapping does not have"))
            })?;
            let start = levels[number].above.map_or(u64::from(doc), |above| starts[above]);
            if has_vectors[number] {
                found[number].owners.extend((0..docs.len() as u32).map(|object| (place, object)));
            }
            for (parent, object) in docs {
                found[number].parents.push(start + u64::from(parent));
                found[number].docs.push(object);
            }
        }
    }
    for number in 0..levels.len() {
        let above = levels[number].above.map(|above| found[above].docs.len() as u32);
        found[number].num_parents = above.unwrap_or(documents.max_doc());
    }
    Ok(found)
}

/// Adds nested objects to the index in `scratch`, which has been committed
/// and merged. They are found by the [place](DocMapper::set_place) of their
/// document, and so are their `vectors`. Those of documents that are no longer
/// there are left out.
pub fn write_objects(
    scratch: &ScratchDirectory,
    mapper: &DocMapper,
    mut objects: HashMap<u64, Vec<Objects>>,
    vectors: &SpooledVectors,
    threads: usize,
) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let index = Index::open(scratch.clone()).map_err(index_err)?;
    let levels = mapper.levels();
    let (mut documents, mut tasks) = (Vec::new(), Vec::new());
    for segment in index.searchable_segments().map_err(index_err)? {
        let reader = SegmentReader::open(&segment).map_err(index_err)?;
        for (level, objects) in of_segment(&reader, mapper, &mut objects, vectors)?.into_iter().enumerate() {
            if !objects.docs.is_empty() {
                tasks.push((documents.len(), level, objects));
            }
        }
        documents.push(segment.id().uuid_string());
    }
    drop(objects);
    // The ids of the segments, by that of the documents and by level.
    let mut ids: Vec<Vec<Option<String>>> = vec![vec![None; levels.len()]; documents.len()];
    let mut metas: Vec<Vec<serde_json::Value>> = vec![Vec::new(); levels.len()];
    // The largest first, so that none is left to wait for at the end.
    tasks.sort_by_key(|(_, _, objects)| std::cmp::Reverse(objects.docs.len()));
    let written = in_parallel(threads, tasks, |(segment, level, objects)| {
        write(scratch, &levels[level].mapper, objects, vectors).map(|written| (segment, level, written))
    })?;
    for (segment, level, (id, meta)) in written {
        ids[segment][level] = Some(id);
        metas[level].push(meta);
    }
    let mut files = Vec::new();
    for (number, metas) in metas.into_iter().enumerate().filter(|(_, metas)| !metas.is_empty()) {
        let level = &levels[number];
        let mut meta = combine_metas(metas)?;
        TokenCounts::default().record(&mut meta)?;
        let segments = documents.iter().zip(&ids).filter_map(|(documents, ids)| {
            let around = level.above.map_or(Some(documents), |above| ids[above].as_ref());
            Some((around?.clone(), ids[number].clone()?))
        });
        files.push(LevelFile {
            path: level.path.to_string(),
            above: level.above.map(|above| levels[above].path.to_string()),
            segments: segments.collect::<BTreeMap<_, _>>(),
            meta,
        });
    }
    if files.is_empty() {
        return Ok(());
    }
    let file = serde_json::to_vec(&LevelsFile::new(files)).map_err(index_err)?;
    scratch.atomic_write(Path::new(LEVELS_FILE), &file).map_err(index_err)
}
