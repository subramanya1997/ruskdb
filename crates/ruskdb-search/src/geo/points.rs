//! Where the points of documents are.

use parking_lot::Mutex;
use ruskdb_split::Scalar;
use tantivy::columnar::{Cardinality, Column};
use tantivy::{DocId, SegmentReader};

use crate::scripts::{Computed, Reader};

/// The points of the documents of a segment.
pub(crate) enum Points {
    Column(Column<i64>),
    /// Those of a runtime field. Used by one thread at a time.
    Made(Box<Mutex<Reader>>),
}

impl Points {
    /// `None` if no document of the segment has any.
    pub fn open(
        segment: &SegmentReader,
        name: &str,
        computed: Option<&Computed>,
    ) -> tantivy::Result<Option<Self>> {
        if let Some(field) = computed {
            return Ok(Some(Self::Made(Box::new(field.on(segment).into()))));
        }
        Ok(segment.fast_fields().column_opt(name)?.map(Self::Column))
    }

    /// The column, if none of the documents has more than one point.
    pub fn single(&self) -> Option<&Column<i64>> {
        match self {
            Self::Column(column) if column.get_cardinality() != Cardinality::Multivalued => Some(column),
            _ => None,
        }
    }

    /// The points of a document, as a column has them.
    pub fn each(&self, doc: DocId, mut see: impl FnMut(i64)) {
        match self {
            Self::Column(column) => column.values_for_doc(doc).for_each(see),
            Self::Made(reader) => {
                for value in reader.lock().values(doc).unwrap_or_default() {
                    if let Scalar::Point(point) = value {
                        see(point.held());
                    }
                }
            }
        }
    }

    /// To be called by the thread that has read them, once it is done.
    pub fn rest(&self) {
        if let Self::Made(reader) = self {
            reader.lock().rest();
        }
    }
}
