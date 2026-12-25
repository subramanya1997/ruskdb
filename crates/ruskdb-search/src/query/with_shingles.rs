//! Which documents have a shingle at all.

use ruskdb_split::ToldShingles;
use tantivy::query::{BitSetDocSet, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};
use tantivy_common::BitSet;

use super::constant::no_match;
use super::shingles::lengths_by_shingles;

/// Documents with a value of `size` words or more. Every document is looked
/// at.
#[derive(Debug, Clone)]
pub(super) struct WithShingles {
    pub field: Field,
    pub size: usize,
}

impl Query for WithShingles {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for WithShingles {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut found = BitSet::with_max_value(segment.max_doc());
        let mut add = |doc| {
            found.insert(doc);
        };
        let entry = segment.schema().get_field_entry(self.field);
        if entry.has_fieldnorms() {
            let lengths = lengths_by_shingles(segment, self.field, self.size)?;
            let has = |doc: &DocId| lengths.fieldnorm(*doc) as usize >= self.size;
            (0..segment.max_doc()).filter(has).for_each(&mut add);
        } else if let Some(told) = ToldShingles::read(segment, entry.name(), self.size..=self.size)? {
            told.each(|doc, _| add(doc))?;
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(found), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(segment, 1.0)?;
        let at = if scorer.doc() < doc { scorer.seek(doc) } else { scorer.doc() };
        match at == doc && at != TERMINATED {
            true => Ok(Explanation::new_with_string(format!("{} words side by side", self.size), 1.0)),
            false => Err(no_match(doc)),
        }
    }
}
