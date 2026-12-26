//! Whose the words of texts are that are held in memory.

use std::collections::{BTreeMap, HashMap, HashSet};

use ruskdb_metastore::Manifest;
use tantivy::index::SegmentId;
use tantivy::{Searcher, SegmentReader};

use super::SearchService;
use crate::fielddata::{self, Held};
use crate::nested::levels::levels_of;

/// What is held for the texts of all indexes at one moment.
#[derive(Default)]
pub struct Fielddata {
    /// By the split as it was opened.
    splits: HashMap<String, Vec<Held>>,
}

/// What is held for some of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FielddataSizes {
    /// The bytes of each field that was read since the node started.
    pub fields: BTreeMap<String, u64>,
    /// How often a segment had to make room for others.
    pub evictions: u64,
}

impl FielddataSizes {
    pub fn add(&mut self, other: &Self) {
        for (field, bytes) in &other.fields {
            *self.fields.entry(field.clone()).or_default() += bytes;
        }
        self.evictions += other.evictions;
    }

    fn of<'h>(held: impl Iterator<Item = &'h Held>) -> Self {
        let mut sizes = Self::default();
        for held in held {
            *sizes.fields.entry(held.field.clone()).or_default() += held.bytes;
            sizes.evictions += held.evictions;
        }
        sizes
    }

    pub fn bytes(&self) -> u64 {
        self.fields.values().sum()
    }
}

impl Fielddata {
    pub fn of(&self, manifest: &Manifest) -> FielddataSizes {
        if self.splits.is_empty() {
            return FielddataSizes::default();
        }
        FielddataSizes::of(
            manifest.splits.iter().filter_map(|split| self.splits.get(&split.view())).flatten(),
        )
    }

    /// All there is on this node, also of splits that have been closed.
    pub fn everywhere() -> FielddataSizes {
        FielddataSizes::of(fielddata::held().iter())
    }
}

impl SearchService {
    pub fn fielddata(&self) -> Fielddata {
        let mut held: HashMap<SegmentId, Vec<Held>> = HashMap::new();
        for one in fielddata::held() {
            held.entry(one.segment).or_default().push(one);
        }
        let mut splits: HashMap<String, Vec<Held>> = HashMap::new();
        if !held.is_empty() {
            for (view, open) in &self.inner.readers {
                let segments = segments_in(&open.searcher).into_iter();
                let own: Vec<Held> =
                    segments.filter_map(|segment| held.get(&segment)).flatten().cloned().collect();
                if !own.is_empty() {
                    splits.insert(view.to_string(), own);
                }
            }
        }
        Fielddata { splits }
    }

    /// Frees the memory of an index for the fields that `is_meant` takes.
    pub fn clear_fielddata(&self, manifest: &Manifest, is_meant: impl Fn(&str) -> bool) {
        let views: HashSet<String> = manifest.splits.iter().map(|split| split.view()).collect();
        fielddata::clear(&self.segments_of(&views), is_meant);
    }

    /// The same once nothing will ask for these splits again.
    pub(super) fn forget_fielddata(&self, views: &HashSet<String>) {
        if !fielddata::is_empty() {
            fielddata::forget(&self.segments_of(views));
        }
    }

    fn segments_of(&self, views: &HashSet<String>) -> HashSet<SegmentId> {
        let open = self.inner.readers.iter().filter(|(view, _)| views.contains(&**view));
        open.flat_map(|(_, open)| segments_in(&open.searcher)).collect()
    }
}

/// The segments of a split with its documents, and those with nested objects
/// that have been opened.
fn segments_in(searcher: &Searcher) -> Vec<SegmentId> {
    let mut segments: Vec<SegmentId> =
        searcher.segment_readers().iter().map(SegmentReader::segment_id).collect();
    if let Ok(Some(levels)) = levels_of(searcher) {
        segments.extend(levels.opened());
    }
    segments
}
