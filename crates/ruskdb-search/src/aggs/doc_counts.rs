//! Documents that stand for several, as their `_doc_count` says.

use ruskdb_common::{DOC_COUNT, Result};
use ruskdb_split::read_error;
use tantivy::columnar::Column;
use tantivy::{DocId, SegmentReader};

/// How many documents those of a segment stand for. Only buckets count that
/// way: metrics, hits and samples have each document once.
#[derive(Clone)]
pub(crate) struct DocCounts(Column<u64>);

impl DocCounts {
    pub fn open(segment: &SegmentReader) -> Result<Option<Self>> {
        let column = segment.fast_fields().column_opt(DOC_COUNT).map_err(read_error)?;
        Ok(column.map(Self))
    }

    /// Puts them into `out`, in the order of `docs`.
    pub fn of(&self, docs: &[DocId], out: &mut Vec<u32>) {
        let count = |doc: &DocId| self.0.first(*doc).map_or(1, |count| count as u32);
        out.clear();
        out.extend(docs.iter().map(count));
    }
}
