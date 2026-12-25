//! Exact word counts for fields whose documents' lengths are not recorded.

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

/// How many words segments hold of each field without length norms (keywords,
/// and values analyzed whole).
///
/// BM25 weighs a match by the average length of the field, which tantivy
/// derives from a count kept with every segment. A merge that leaves deleted
/// documents out cannot know how many words they had, so it takes their share
/// of the total. Where few documents have a field and those are the ones that
/// get replaced, that is wrong by nearly all of them, each time, and the field
/// comes to weigh more and more. So such a merge counts what it has written.
/// A value given twice by one document counts once here.
///
/// The counts travel in `meta.json`, in the member tantivy leaves to its users.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Segment, field, words.
    #[serde(default)]
    token_counts: HashMap<String, HashMap<String, u64>>,
}

impl TokenCounts {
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

    pub fn get(&self, segment: SegmentId, field: &str) -> Option<u64> {
        if self.token_counts.is_empty() {
            return None;
        }
        self.token_counts.get(&segment.uuid_string())?.get(field).copied()
    }

    pub fn extend(&mut self, other: Self) {
        self.token_counts.extend(other.token_counts);
    }

    /// Counts the words of a segment without deleted documents.
    pub fn count(&mut self, segment: &SegmentReader) -> Result<()> {
        let mut counts = HashMap::new();
        for (field, entry) in segment.schema().fields() {
            if !entry.is_indexed() || entry.has_fieldnorms() {
                continue;
            }
            let index = segment.inverted_index(field).map_err(index_err)?;
            let has_freqs = entry.field_type().index_record_option().is_some_and(|option| option.has_freq());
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

    /// Records the counts of the segments the index in `scratch` has.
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
        meta["payload"] = match self.token_counts.is_empty() {
            true => serde_json::Value::Null,
            false => serde_json::to_string(&self).map_err(index_err)?.into(),
        };
        Ok(())
    }
}
