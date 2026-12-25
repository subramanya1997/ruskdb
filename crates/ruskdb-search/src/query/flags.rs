//! Flags of fields without an index. Tantivy has no ranges over their
//! columns, as it has for numbers.

use tantivy::query::{BitSetDocSet, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, Score, SegmentReader};
use tantivy_common::BitSet;

use super::constant::no_match;

/// Documents with `flag` among their values. Every document is looked at.
#[derive(Debug, Clone)]
pub(super) struct FlagQuery {
    pub name: String,
    pub flag: bool,
}

impl Query for FlagQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for FlagQuery {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut found = BitSet::with_max_value(segment.max_doc());
        if let Some(column) = segment.fast_fields().column_opt::<bool>(&self.name)? {
            let has = |doc: &DocId| column.values_for_doc(*doc).any(|flag| flag == self.flag);
            for doc in (0..segment.max_doc()).filter(has) {
                found.insert(doc);
            }
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(found), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let column = segment.fast_fields().column_opt::<bool>(&self.name)?;
        match column.is_some_and(|column| column.values_for_doc(doc).any(|flag| flag == self.flag)) {
            true => Ok(Explanation::new_with_string(format!("[{}] is {}", self.name, self.flag), 1.0)),
            false => Err(no_match(doc)),
        }
    }
}
