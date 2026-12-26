//! The versions and sequence numbers of documents, for whatever goes by them
//! while splits are searched.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use parking_lot::RwLock;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::{SegmentNumbers, SplitNumbers};
use tantivy::index::SegmentId;
use tantivy::{DocId, SegmentReader};

use super::Fields;
use crate::query::Occasion;

/// The fields that are kept apart from the others of a document.
pub(crate) const VERSION: &str = "_version";
pub(crate) const SEQ_NO: &str = "_seq_no";

/// What has been read of the splits that scripts are run on. The splits
/// themselves keep it.
#[derive(Default)]
pub(crate) struct Numbers(RwLock<HashMap<SegmentId, Weak<SplitNumbers>>>);

impl Numbers {
    pub fn learn(&self, segments: &[SegmentReader], numbers: &Arc<SplitNumbers>) {
        let is_known = |segment: &SegmentReader| self.of(segment).is_some();
        if segments.iter().all(is_known) {
            return;
        }
        let mut known = self.0.write();
        known.retain(|_, numbers| numbers.strong_count() > 0);
        known.extend(segments.iter().map(|segment| (segment.segment_id(), Arc::downgrade(numbers))));
    }

    pub fn of(&self, segment: &SegmentReader) -> Option<Arc<SplitNumbers>> {
        self.0.read().get(&segment.segment_id())?.upgrade()
    }
}

/// The versions or the sequence numbers of the documents of an index.
#[derive(Debug, Clone)]
pub(crate) struct Numbered {
    fields: Arc<Fields>,
    versions: bool,
}

impl PartialEq for Numbered {
    fn eq(&self, other: &Self) -> bool {
        self.versions == other.versions
    }
}

impl Numbered {
    /// Those that the field `name` has, if it is one of these. Sees to it that
    /// they are read before a split is searched.
    pub fn of(name: &str, fields: &Arc<Fields>, occasion: &Occasion) -> Result<Option<Self>, Problem> {
        match name {
            SEQ_NO => fields.mapper.check_seq_no()?,
            VERSION => {}
            _ => return Ok(None),
        }
        occasion.mishap.expect_numbers();
        Ok(Some(Self { fields: fields.clone(), versions: name == VERSION }))
    }

    pub fn on(&self, segment: &SegmentReader) -> Result<OneOfThem> {
        let numbers = self.fields.numbers.of(segment);
        let numbers = numbers.ok_or_else(|| Error::internal("numbers of documents have not been read"))?;
        Ok(OneOfThem { numbers: numbers.of(segment)?, versions: self.versions })
    }
}

/// The same for one segment.
pub(crate) struct OneOfThem {
    pub numbers: SegmentNumbers,
    versions: bool,
}

impl OneOfThem {
    pub fn get(&self, doc: DocId) -> u64 {
        let both = self.numbers.get(doc);
        if self.versions { both.version } else { both.seq_no }
    }
}
