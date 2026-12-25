//! Exact word counts of segments that a merge has left documents out of.

use std::collections::HashMap;
use std::path::Path;

use ruskdb_common::Result;
use serde::{Deserialize, Serialize};
use tantivy::directory::Directory;
use tantivy::index::SegmentId;
use tantivy::schema::IndexRecordOption;
use tantivy::{Index, SegmentReader};

use crate::index_err;
use crate::scratch::ScratchDirectory;

/// How many words segments hold of each field.
///
/// BM25 weighs a match by the average length of the field, which tantivy
/// derives from a count kept with every segment. A merge that leaves deleted
/// documents out cannot know how many words they had, so it goes by what the
/// others are said to have, which is rounded down by up to an eighth above 40
/// words, or without length norms by their share of the total. Where few
/// documents have a field and those are the ones that get replaced, that is
/// wrong by nearly all of them, each time, and the field comes to weigh more
/// and more. So such a merge counts what it has written. A value given twice
/// by one document counts once here if the field does not keep how often its
/// words occur.
///
/// The counts travel in `meta.json`, in the member tantivy leaves to its users.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Segment, field, words.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    token_counts: HashMap<String, HashMap<String, u64>>,
    /// Whether tantivy's own counts are right for all segments that are not
    /// listed. Splits have not always said so, nor always been counted.
    #[serde(default)]
    exact: bool,
}

impl TokenCounts {
    /// What a new index has in its `meta.json`, as long as nothing has been
    /// deleted from it.
    pub const OF_NEW: &str = r#"{"exact":true}"#;

    fn of_payload(payload: Option<&str>) -> Self {
        payload.and_then(|payload| serde_json::from_str(payload).ok()).unwrap_or_default()
    }

    /// The counts of a `meta.json`.
    pub fn of_meta(meta: &serde_json::Value) -> Self {
        Self::of_payload(meta["payload"].as_str())
    }

    pub fn of_index(index: &Index) -> Result<Self> {
        Ok(Self::of_payload(index.load_metas().map_err(crate::read_error)?.payload.as_deref()))
    }

    /// Whether tantivy's own count is not to be used for this segment.
    pub fn covers(&self, segment: SegmentId) -> bool {
        self.token_counts.contains_key(&segment.uuid_string())
    }

    /// Whether the number of words in this segment is known.
    pub fn knows(&self, segment: SegmentId) -> bool {
        self.exact || self.covers(segment)
    }

    pub fn get(&self, segment: SegmentId, field: &str) -> Option<u64> {
        if self.token_counts.is_empty() {
            return None;
        }
        self.token_counts.get(&segment.uuid_string())?.get(field).copied()
    }

    /// Takes in the counts of another split.
    pub fn extend(&mut self, other: Self) {
        self.token_counts.extend(other.token_counts);
    }

    /// Counts the words of a segment without deleted documents.
    pub fn count(&mut self, segment: &SegmentReader) -> Result<()> {
        let mut counts = HashMap::new();
        for (field, entry) in segment.schema().fields() {
            let has_freqs = entry.field_type().index_record_option().is_some_and(|option| option.has_freq());
            // Lengths come closer than words whose repetitions are not known.
            if !entry.is_indexed() || (entry.has_fieldnorms() && !has_freqs) {
                continue;
            }
            let index = segment.inverted_index(field).map_err(index_err)?;
            let mut words = 0;
            let mut terms = index.terms().stream().map_err(index_err)?;
            while terms.advance() {
                let term = terms.value();
                if !has_freqs {
                    words += u64::from(term.doc_freq);
                    continue;
                }
                let mut postings = index
                    .read_block_postings_from_terminfo(term, IndexRecordOption::WithFreqs)
                    .map_err(index_err)?;
                while postings.block_len() > 0 {
                    words += postings.freqs().iter().map(|freq| u64::from(*freq)).sum::<u64>();
                    postings.advance();
                }
            }
            counts.insert(entry.name().to_string(), words);
        }
        self.token_counts.insert(segment.segment_id().uuid_string(), counts);
        Ok(())
    }

    /// Records the counts of the segments the index in `scratch` has. All
    /// others have to be right as tantivy has them.
    pub fn write(self, scratch: &ScratchDirectory) -> Result<()> {
        let path = Path::new("meta.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&scratch.atomic_read(path).map_err(index_err)?).map_err(index_err)?;
        self.record(&mut meta)?;
        scratch.put(path, serde_json::to_vec(&meta).map_err(index_err)?).map_err(index_err)
    }

    /// Records in a `meta.json` the counts of the segments it has.
    pub(crate) fn record(mut self, meta: &mut serde_json::Value) -> Result<()> {
        let segments = meta["segments"].as_array().map(Vec::as_slice).unwrap_or_default();
        let present: Vec<String> = segments
            .iter()
            .filter_map(|segment| Some(segment["segment_id"].as_str()?.replace('-', "")))
            .collect();
        self.token_counts.retain(|segment, _| present.contains(segment));
        self.exact = true;
        meta["payload"] = serde_json::to_string(&self).map_err(index_err)?.into();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_only_trusted_where_a_split_says_so() {
        let id = SegmentId::generate_random();
        let older = TokenCounts::of_payload(None);
        assert!(!older.knows(id) && older.get(id, "k").is_none());
        let listed = format!(r#"{{"token_counts":{{"{}":{{"k":7}}}}}}"#, id.uuid_string());
        let listed = TokenCounts::of_payload(Some(&listed));
        assert_eq!((listed.knows(id), listed.get(id, "k")), (true, Some(7)));
        assert!(!listed.knows(SegmentId::generate_random()));
        let new = TokenCounts::of_payload(Some(TokenCounts::OF_NEW));
        assert!(new.knows(id) && !new.covers(id));
    }
}
