//! Sorting by the values of nested objects.

use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::Result;
use tantivy::query::{EnableScoring, Query, Scorer};
use tantivy::{DocId, SegmentReader};

use super::levels::Way;
use crate::leaf::{SplitStats, err};

/// Whose values to sort by.
#[derive(Debug, Clone)]
pub(crate) struct Within {
    /// The numbers of the level of what is sorted, `None` for documents, and
    /// of the objects.
    pub around: Option<usize>,
    pub level: usize,
    /// Which of the objects count. `None` for all.
    pub filter: Option<Arc<dyn Query>>,
    /// How many of these at most, from the first one on.
    pub most: usize,
}

/// The objects that count in a segment.
pub(crate) struct Counted {
    way: Way,
    /// Used by one thread at a time, for documents in ascending order.
    filter: Option<Mutex<Box<dyn Scorer>>>,
    most: usize,
}

impl Within {
    /// With the segment the objects are in. `None` if there are none.
    pub fn open(
        &self,
        split: &SplitStats,
        segment: &SegmentReader,
    ) -> Result<Option<(Counted, SegmentReader)>> {
        let Some(levels) = split.levels() else { return Ok(None) };
        let Some(way) = levels.way(self.around, self.level, segment.segment_id())? else { return Ok(None) };
        let Some(level) = levels.level(self.level)? else { return Ok(None) };
        let reader = level.segment(&way).clone();
        let filter = match &self.filter {
            None => None,
            Some(filter) => {
                let scoring = EnableScoring::disabled_from_searcher(level.stats.searcher());
                Some(Mutex::new(filter.weight(scoring).and_then(|w| w.scorer(&reader, 1.0)).map_err(err)?))
            }
        };
        Ok(Some((Counted { way, filter, most: self.most }, reader)))
    }
}

impl Counted {
    /// Calls `with` for the objects of `parent` that count. It says whether
    /// an object has anything to sort by: those without are not among the
    /// most there may be.
    #[inline]
    pub fn each(&self, parent: DocId, mut with: impl FnMut(DocId) -> bool) {
        let range = self.way.objects(parent);
        let mut left = self.most;
        let Some(filter) = &self.filter else {
            for object in range {
                if left == 0 {
                    break;
                }
                left -= usize::from(with(object));
            }
            return;
        };
        if range.is_empty() {
            return;
        }
        let mut objects = filter.lock();
        if objects.doc() < range.start {
            objects.seek(range.start);
        }
        while left > 0 && objects.doc() < range.end {
            left -= usize::from(with(objects.doc()));
            objects.advance();
        }
    }
}
