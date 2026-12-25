//! The versions and sequence numbers of documents, for scripts that ask.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use parking_lot::RwLock;
use ruskdb_split::SplitNumbers;
use tantivy::SegmentReader;
use tantivy::index::SegmentId;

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
