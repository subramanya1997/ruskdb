//! Sorting by the values of nested objects.

use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::Result;
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Query};
use tantivy::{DocId, SegmentReader};

use super::levels::Way;
use crate::leaf::{SplitStats, err};
use crate::query::mishap::Mishap;
use crate::query::two_steps::{TwoSteps, steps_of};

/// Whose values to sort by.
#[derive(Debug, Clone)]
pub(crate) struct Within {
    /// The numbers of the level of what is sorted, `None` for documents, and
    /// of the objects.
    pub around: Option<usize>,
    pub level: usize,
    /// Which of the objects count. `None` for all.
    pub filter: Option<Arc<dyn Query>>,
    /// How many of these at most, from the first one on. Those without a value
    /// are not counted.
    pub most: usize,
    pub mishap: Mishap,
}

/// The objects that count in a segment.
pub(crate) struct Counted {
    way: Way,
    /// Used by one thread at a time, for documents in ascending order.
    filter: Option<Mutex<Box<dyn TwoSteps>>>,
    most: usize,
    mishap: Mishap,
    /// Of what is sorted.
    segment: SegmentId,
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
                let scorer = filter.weight(scoring).and_then(|weight| weight.scorer(&reader, 1.0));
                Some(Mutex::new(steps_of(scorer.map_err(err)?)))
            }
        };
        let (most, mishap, segment) = (self.most, self.mishap.clone(), segment.segment_id());
        Ok(Some((Counted { way, filter, most, mishap, segment }, reader)))
    }
}

impl Counted {
    /// Calls `with` for the objects of `parent` that count, which says whether
    /// one has a value.
    #[inline]
    pub fn each(&self, parent: DocId, mut with: impl FnMut(DocId) -> bool) {
        let mut range = self.way.objects(parent);
        let mut left = self.most;
        if left == 0 {
            return;
        }
        let mut is_enough = |object| {
            left -= usize::from(with(object));
            left == 0
        };
        let Some(filter) = &self.filter else {
            range.any(is_enough);
            return;
        };
        if range.is_empty() {
            return;
        }
        let mut objects = filter.lock();
        let mut from = range.start;
        while let Some(object) = objects.first_within(from..range.end) {
            if is_enough(object) {
                break;
            }
            from = object + 1;
        }
        self.mishap.done_with(self.segment, parent);
    }
}
