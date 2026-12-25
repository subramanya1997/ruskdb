//! Documents of a split that have been deleted.
//!
//! A split is never rewritten to remove a document. The documents that no
//! longer count are listed in a small object of their own, and tantivy is
//! shown the split as if it had recorded the deletions itself: a changed
//! `meta.json` and one file of living documents per segment. Every query,
//! count and merge then leaves them out.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use ruskdb_common::{Error, Result};
use tantivy::DocId;
use tantivy::directory::{Directory, ManagedDirectory, RamDirectory, TerminatingWrite};

use crate::index_err;

const MAGIC: &[u8; 4] = b"RSD1";
/// Tantivy names the file of living documents after the operation that
/// deleted some. The number means nothing here.
const OPSTAMP: u64 = 1;

/// Deleted documents by segment, named by its id without hyphens.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeletedDocs {
    segments: BTreeMap<String, BTreeSet<DocId>>,
}

impl DeletedDocs {
    pub fn insert(&mut self, segment: &str, doc: DocId) -> bool {
        match self.segments.get_mut(segment) {
            Some(docs) => docs.insert(doc),
            None => self.segments.entry(segment.to_string()).or_default().insert(doc),
        }
    }

    pub fn contains(&self, segment: &str, doc: DocId) -> bool {
        self.segments.get(segment).is_some_and(|docs| docs.contains(&doc))
    }

    pub fn len(&self) -> u64 {
        self.segments.values().map(|docs| docs.len() as u64).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.segments.values().all(BTreeSet::is_empty)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, DocId)> {
        self.segments.iter().flat_map(|(segment, docs)| docs.iter().map(move |doc| (segment.as_str(), *doc)))
    }

    /// Those in `self` that are not in `other`.
    pub fn minus(&self, other: &Self) -> Self {
        let mut out = Self::default();
        for (segment, doc) in self.iter().filter(|(segment, doc)| !other.contains(segment, *doc)) {
            out.insert(segment, doc);
        }
        out
    }

    /// `magic`, then per segment: length and bytes of its id, number of
    /// documents, and the documents in order. All numbers are `u32` LE.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        for (segment, docs) in self.segments.iter().filter(|(_, docs)| !docs.is_empty()) {
            out.extend((segment.len() as u32).to_le_bytes());
            out.extend(segment.as_bytes());
            out.extend((docs.len() as u32).to_le_bytes());
            out.extend(docs.iter().flat_map(|doc| doc.to_le_bytes()));
        }
        out
    }

    /// Reads a list that is known to hold `count` documents. Serving a split
    /// with the wrong list would bring replaced documents back.
    pub fn read(bytes: &[u8], count: u64) -> Result<Self> {
        let deleted = Self::from_bytes(bytes)?;
        if deleted.len() != count {
            return Err(index_err(format!("list of {} deleted documents, expected {count}", deleted.len())));
        }
        Ok(deleted)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        fn corrupt() -> Error {
            Error::Index("corrupt list of deleted documents".into())
        }
        fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
            let (head, tail) = rest.split_at_checked(n).ok_or_else(corrupt)?;
            *rest = tail;
            Ok(head)
        }
        fn number(b: &[u8]) -> u32 {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        }
        let mut rest = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(corrupt)?;
        let mut segments = BTreeMap::new();
        while !rest.is_empty() {
            let length = number(take(&mut rest, 4)?) as usize;
            let segment = std::str::from_utf8(take(&mut rest, length)?).map_err(|_| corrupt())?.to_string();
            let count = number(take(&mut rest, 4)?) as usize;
            let docs = take(&mut rest, count.checked_mul(4).ok_or_else(corrupt)?)?;
            segments.insert(segment, docs.as_chunks().0.iter().map(|b| u32::from_le_bytes(*b)).collect());
        }
        Ok(Self { segments })
    }

    /// The files that differ when a split with this `meta.json` is read
    /// with these documents deleted: `meta.json` itself, and for each
    /// segment concerned its living documents.
    pub(crate) fn overlay(&self, meta: &[u8]) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut meta: serde_json::Value = serde_json::from_slice(meta).map_err(index_err)?;
        let mut files = Vec::new();
        let segments =
            meta["segments"].as_array_mut().ok_or_else(|| index_err("meta.json has no segments"))?;
        let mut known = 0;
        for segment in segments {
            let id = segment["segment_id"].as_str().unwrap_or_default().replace('-', "");
            let max_doc = segment["max_doc"].as_u64().unwrap_or(0) as u32;
            let Some(docs) = self.segments.get(&id).filter(|docs| !docs.is_empty()) else { continue };
            if docs.last().is_some_and(|last| *last >= max_doc) {
                return Err(index_err(format!("deleted document beyond the end of segment {id}")));
            }
            known += docs.len() as u64;
            let mut living = tantivy_common::BitSet::with_max_value_and_full(max_doc);
            docs.iter().for_each(|doc| living.remove(*doc));
            let path = PathBuf::from(format!("{id}.{OPSTAMP}.del"));
            files.push((path.clone(), with_footer(&path, &living)?));
            segment["deletes"] = serde_json::json!({ "num_deleted_docs": docs.len(), "opstamp": OPSTAMP });
        }
        // A list for some other split would otherwise silently delete nothing.
        if known != self.len() {
            return Err(index_err("deleted documents of a segment the split does not have"));
        }
        files.push((PathBuf::from("meta.json"), serde_json::to_vec(&meta).map_err(index_err)?));
        Ok(files)
    }
}

/// The set as tantivy stores it: its managed directory puts a checksum
/// behind every file and expects to find it there.
fn with_footer(path: &Path, living: &tantivy_common::BitSet) -> Result<Vec<u8>> {
    let memory = RamDirectory::create();
    let managed = ManagedDirectory::wrap(Box::new(memory.clone())).map_err(index_err)?;
    let mut file = managed.open_write(path).map_err(index_err)?;
    tantivy::fastfield::write_alive_bitset(living, &mut file).map_err(index_err)?;
    file.flush().map_err(index_err)?;
    file.terminate().map_err(index_err)?;
    memory.atomic_read(path).map_err(index_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_survive_a_round_trip() {
        let mut deleted = DeletedDocs::default();
        assert!(deleted.is_empty());
        assert_eq!(DeletedDocs::from_bytes(&deleted.to_bytes()).unwrap(), deleted);
        for (segment, doc) in [("aa", 7), ("aa", 0), ("bb", 3)] {
            assert!(deleted.insert(segment, doc));
        }
        assert!(!deleted.insert("aa", 7));
        assert_eq!(deleted.len(), 3);
        assert!(deleted.contains("bb", 3) && !deleted.contains("bb", 7) && !deleted.contains("cc", 0));
        assert_eq!(DeletedDocs::from_bytes(&deleted.to_bytes()).unwrap(), deleted);
        let mut fewer = DeletedDocs::default();
        fewer.insert("aa", 7);
        assert_eq!(deleted.minus(&fewer).iter().collect::<Vec<_>>(), [("aa", 0), ("bb", 3)]);
    }

    #[test]
    fn damaged_lists_are_refused() {
        let mut deleted = DeletedDocs::default();
        deleted.insert("segment", 5);
        let bytes = deleted.to_bytes();
        for cut in 0..bytes.len() {
            // Cut right after the magic it is a valid empty list.
            assert_eq!(DeletedDocs::from_bytes(&bytes[..cut]).is_ok(), cut == 4, "{cut}");
        }
        assert!(DeletedDocs::from_bytes(b"nope").is_err());
    }
}
