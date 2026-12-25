//! How many vectors a split has, for its entry in the manifest.

use std::collections::BTreeMap;
use std::path::Path;

use ruskdb_common::Result;
use tantivy::directory::Directory;
use tantivy::{Index, SegmentReader, Term};

use super::SegmentVectors;
use crate::nested::{LEVELS_FILE, LevelDirectory, LevelsFile};
use crate::{ScratchDirectory, index_err};

/// Counts the vectors of each field that has any in the `index` in `files`:
/// those in files of vectors, and those of the `others`, as far as these are
/// not in such files. A document has one at most, and so has a nested object.
/// No document may be marked as deleted, and the nested objects have to be
/// written. Call from a blocking thread.
pub fn count_vectors<'a>(
    index: &Index,
    files: &ScratchDirectory,
    others: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, u64>> {
    let mut others: Vec<&str> = others.into_iter().collect();
    let mut counts = BTreeMap::new();
    let file = Path::new(LEVELS_FILE);
    if !others.is_empty() && files.exists(file).map_err(index_err)? {
        // A level comes after the one around it, which has none of its fields.
        let levels = LevelsFile::parse(&files.atomic_read(file).map_err(index_err)?)?.levels;
        for level in levels.into_iter().rev() {
            let is_in =
                |name: &&str| name.strip_prefix(&*level.path).is_some_and(|rest| rest.starts_with('.'));
            let (within, rest) = others.into_iter().partition::<Vec<_>, _>(is_in);
            others = rest;
            if !within.is_empty() {
                let meta = serde_json::to_vec(&level.meta).map_err(index_err)?;
                let objects = LevelDirectory::with_meta(files.clone(), meta);
                count_in(&Index::open(objects).map_err(index_err)?, &within, &mut counts)?;
            }
        }
    }
    count_in(index, &others, &mut counts)?;
    Ok(counts)
}

fn count_in(index: &Index, others: &[&str], counts: &mut BTreeMap<String, u64>) -> Result<()> {
    let segments = index.searchable_segments().map_err(index_err)?;
    for segment in &segments {
        let vectors = SegmentVectors::open(index.directory(), &segment.id().uuid_string())?;
        for (name, count) in vectors.counts() {
            *counts.entry(name.to_string()).or_default() += count as u64;
        }
    }
    let others: Vec<&str> = others.iter().copied().filter(|name| !counts.contains_key(*name)).collect();
    let listed = index.schema().get_field("_field_names").ok().filter(|_| !others.is_empty());
    let Some(listed) = listed else { return Ok(()) };
    for segment in &segments {
        let names = SegmentReader::open(segment).and_then(|segment| segment.inverted_index(listed));
        let names = names.map_err(index_err)?;
        for name in &others {
            let count = names.doc_freq(&Term::from_field_text(listed, name)).map_err(index_err)?;
            if count > 0 {
                *counts.entry(name.to_string()).or_default() += u64::from(count);
            }
        }
    }
    Ok(())
}
