//! How many vectors a split has, for its entry in the manifest.

use std::collections::BTreeMap;

use ruskdb_common::Result;
use tantivy::{Index, SegmentReader, Term};

use super::SegmentVectors;
use crate::index_err;

/// Counts the documents that have a vector, for each field that has any:
/// those in files of vectors, and those that have one of the `others`, as far
/// as these are not in such files. No document may be marked as deleted. Call
/// from a blocking thread.
pub fn count_vectors<'a>(
    index: &Index,
    others: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, u64>> {
    let segments = index.searchable_segments().map_err(index_err)?;
    let mut counts = BTreeMap::new();
    for segment in &segments {
        let vectors = SegmentVectors::open(index.directory(), &segment.id().uuid_string())?;
        for (name, count) in vectors.counts() {
            *counts.entry(name.to_string()).or_default() += count as u64;
        }
    }
    let others: Vec<&str> = others.into_iter().filter(|name| !counts.contains_key(*name)).collect();
    let listed = index.schema().get_field("_field_names").ok().filter(|_| !others.is_empty());
    let Some(listed) = listed else { return Ok(counts) };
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
    Ok(counts)
}
