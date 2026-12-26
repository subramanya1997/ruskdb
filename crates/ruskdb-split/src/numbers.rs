//! Versions and sequence numbers of documents.
//!
//! A sequence number says which write a document comes from, a version how
//! many there have been for its `_id`. Both depend on what else is committed
//! before a split is, so neither is known when it is written. A document only
//! records its place among the operations of its commit. What that has to be
//! added to, and the versions that are not 1, are kept beside the split.
//! Merging brings documents of many commits together: then each segment has a
//! table that says where those of one commit begin.

use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};
use std::path::PathBuf;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use tantivy::columnar::{Cardinality, Column, StrColumn};
use tantivy::directory::Directory;
use tantivy::directory::error::OpenReadError;
use tantivy::{DocId, SegmentReader};

use crate::directory::SplitDirectory;
use crate::scratch::ScratchDirectory;
use crate::{index_err, read_error};

/// The column with a document's place among the operations of its commit.
pub const PLACE_FIELD: &str = "_seq_no";

const MAGIC: &[u8; 4] = b"RSN1";

/// Tables up to this size are read along with the footer of their split.
pub(crate) const HOT_TABLE_BYTES: u64 = 4 << 10;

/// Which of some numbered things have another version than 1, as runs of
/// neighbours with the same one: (first, how many, version).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Versions {
    runs: Vec<(u64, u64, u64)>,
}

impl Versions {
    pub fn from_runs(runs: &[(u64, u64, u64)]) -> Self {
        Self { runs: runs.to_vec() }
    }

    pub fn runs(&self) -> &[(u64, u64, u64)] {
        &self.runs
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Records the version of what comes after everything recorded so far.
    pub fn push(&mut self, at: u64, version: u64) {
        match self.runs.last_mut() {
            _ if version == 1 => {}
            Some((first, count, same)) if *same == version && *first + *count == at => *count += 1,
            _ => self.runs.push((at, 1, version)),
        }
    }

    pub fn get(&self, at: u64) -> u64 {
        let after = self.runs.partition_point(|(first, ..)| *first <= at);
        match after.checked_sub(1).map(|n| self.runs[n]) {
            Some((first, count, version)) if at - first < count => version,
            _ => 1,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        self.write(&mut out);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut rest = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(corrupt)?;
        let versions = Self::read(&mut rest)?;
        if rest.is_empty() { Ok(versions) } else { Err(corrupt()) }
    }

    fn write(&self, out: &mut Vec<u8>) {
        write_number(out, self.runs.len() as u64);
        let (mut end, mut before) = (0, 0);
        for (first, count, version) in &self.runs {
            write_number(out, first - end);
            write_number(out, *count);
            write_step(out, before, *version);
            (end, before) = (first + count, *version);
        }
    }

    fn read(rest: &mut &[u8]) -> Result<Self> {
        let count = read_count(rest, 3)?;
        let mut runs = Vec::with_capacity(count);
        let (mut end, mut before) = (0u64, 0);
        for _ in 0..count {
            let first = end.checked_add(read_number(rest)?).ok_or_else(corrupt)?;
            let count = read_number(rest)?;
            before = read_step(rest, before)?;
            end = first.checked_add(count).ok_or_else(corrupt)?;
            runs.push((first, count, before));
        }
        Ok(Self { runs })
    }
}

/// The numbers of the documents of one segment of a merged split.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SegmentTable {
    /// From which document on what is added to their places.
    firsts: Vec<(DocId, u64)>,
    /// By document.
    versions: Versions,
    docs: DocId,
}

impl SegmentTable {
    fn push(&mut self, first: u64, version: u64) {
        if self.firsts.last().is_none_or(|(_, before)| *before != first) {
            self.firsts.push((self.docs, first));
        }
        self.versions.push(u64::from(self.docs), version);
        self.docs += 1;
    }

    fn first(&self, doc: DocId) -> u64 {
        let after = self.firsts.partition_point(|(start, _)| *start <= doc);
        after.checked_sub(1).map_or(0, |n| self.firsts[n].1)
    }

    /// The table of a segment that has been written by one commit.
    pub fn of_commit(segment: &SegmentReader, first_seq_no: u64, versions: &Versions) -> Result<Self> {
        let places = places(segment)?.filter(|_| !versions.is_empty());
        let mut table = Self::default();
        match places {
            None => table.firsts.push((0, first_seq_no)),
            Some(places) => (0..segment.max_doc()).for_each(|doc| {
                table.push(first_seq_no, versions.get(place(&places, doc)));
            }),
        }
        table.docs = segment.max_doc();
        Ok(table)
    }

    /// The table of a segment that has the documents of these one after the
    /// other, as far as they are alive.
    pub fn joined<'a, A: Fn(DocId) -> bool>(parts: impl IntoIterator<Item = (&'a Self, A)>) -> Self {
        let mut joined = Self::default();
        for (part, is_alive) in parts {
            let mut firsts = part.firsts.iter().peekable();
            let mut first = 0;
            for doc in 0..part.docs {
                while let Some((_, next)) = firsts.next_if(|(start, _)| *start <= doc) {
                    first = *next;
                }
                if is_alive(doc) {
                    joined.push(first, part.versions.get(u64::from(doc)));
                }
            }
        }
        joined
    }

    pub fn num_docs(&self) -> DocId {
        self.docs
    }

    /// Whether it says no more than there being no table does.
    fn is_trivial(&self) -> bool {
        self.versions.is_empty() && self.firsts.iter().all(|(_, first)| *first == 0)
    }

    /// Puts the table where the other files of the segment are.
    pub fn write(&self, scratch: &ScratchDirectory, segment: &str) -> Result<()> {
        if self.is_trivial() {
            return Ok(());
        }
        let mut out = MAGIC.to_vec();
        write_number(&mut out, u64::from(self.docs));
        write_number(&mut out, self.firsts.len() as u64);
        let mut before = (0, 0);
        for (start, first) in &self.firsts {
            write_number(&mut out, u64::from(start - before.0));
            write_step(&mut out, before.1, *first);
            before = (*start, *first);
        }
        self.versions.write(&mut out);
        scratch.put(&table_path(segment), out).map_err(index_err)
    }

    /// The table of a segment, if it has one.
    pub fn read_from(scratch: &ScratchDirectory, segment: &str) -> Result<Option<Self>> {
        match scratch.atomic_read(&table_path(segment)) {
            Ok(bytes) => Self::from_bytes(&bytes).map(Some),
            Err(OpenReadError::FileDoesNotExist(_)) => Ok(None),
            Err(e) => Err(index_err(e)),
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut rest = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(corrupt)?;
        let docs = DocId::try_from(read_number(&mut rest)?).map_err(|_| corrupt())?;
        let count = read_count(&mut rest, 2)?;
        let mut firsts = Vec::with_capacity(count);
        let (mut start, mut first) = (0 as DocId, 0);
        for _ in 0..count {
            let step = DocId::try_from(read_number(&mut rest)?).map_err(|_| corrupt())?;
            start = start.checked_add(step).ok_or_else(corrupt)?;
            first = read_step(&mut rest, first)?;
            firsts.push((start, first));
        }
        let versions = Versions::read(&mut rest)?;
        if rest.is_empty() { Ok(Self { firsts, versions, docs }) } else { Err(corrupt()) }
    }
}

/// The file with the table of a segment.
pub(crate) fn table_path(segment: &str) -> PathBuf {
    PathBuf::from(format!("{segment}.numbers"))
}

/// The version and the sequence number of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocNumbers {
    pub version: u64,
    pub seq_no: u64,
}

/// What is known about the numbers of a split's documents.
#[derive(Debug, Default)]
pub struct SplitNumbers {
    /// As the manifest has them, for a split that is not merged.
    first_seq_no: u64,
    versions: Arc<Versions>,
    /// Of a merged split, by segment.
    tables: HashMap<String, Arc<SegmentTable>>,
}

impl SplitNumbers {
    /// Reads the tables of the split in `directory`, if it has any. Call from
    /// a blocking thread.
    pub fn open<'a>(
        directory: &SplitDirectory,
        segments: impl IntoIterator<Item = &'a SegmentReader>,
        first_seq_no: u64,
        versions: Versions,
    ) -> Result<Self> {
        let mut tables = HashMap::new();
        for segment in segments {
            let id = segment.segment_id().uuid_string();
            let path = table_path(&id);
            if directory.exists(&path).map_err(read_error)? {
                let bytes = directory.atomic_read(&path).map_err(read_error)?;
                tables.insert(id, Arc::new(SegmentTable::from_bytes(&bytes)?));
            }
        }
        Ok(Self { first_seq_no, versions: Arc::new(versions), tables })
    }

    /// Whether every document has version 1.
    pub fn all_first_versions(&self) -> bool {
        self.versions.is_empty() && self.tables.values().all(|table| table.versions.is_empty())
    }

    pub fn of(&self, segment: &SegmentReader) -> Result<SegmentNumbers> {
        Ok(SegmentNumbers {
            first_seq_no: self.first_seq_no,
            versions: self.versions.clone(),
            table: self.tables.get(&segment.segment_id().uuid_string()).cloned(),
            places: places(segment)?,
        })
    }
}

/// The numbers of the documents of one segment.
pub struct SegmentNumbers {
    /// Those of the split, which count if there is no table.
    first_seq_no: u64,
    versions: Arc<Versions>,
    table: Option<Arc<SegmentTable>>,
    places: Option<Column<u64>>,
}

impl SegmentNumbers {
    /// Adds those of `docs` to `found` whose sequence numbers are `wanted`.
    pub fn find(&self, wanted: &RangeInclusive<u64>, docs: Range<DocId>, found: &mut Vec<DocId>) {
        let of_split = [(0, self.first_seq_no)];
        let commits = self.table.as_ref().map_or(&of_split[..], |table| &table.firsts);
        let mut next = commits.partition_point(|(start, _)| *start <= docs.start);
        let (mut at, mut some) = (docs.start, Vec::new());
        while at < docs.end {
            let first = next.checked_sub(1).map_or(0, |n| commits[n].1);
            let end = commits.get(next).map_or(docs.end, |(start, _)| docs.end.min(*start));
            if !wanted.is_empty() && *wanted.end() >= first {
                let within = wanted.start().saturating_sub(first)..=wanted.end() - first;
                match &self.places {
                    Some(places) if places.get_cardinality() == Cardinality::Full => {
                        some.clear();
                        places.get_docids_for_value_range(within, at..end, &mut some);
                        found.append(&mut some);
                    }
                    Some(places) => {
                        found.extend((at..end).filter(|doc| within.contains(&place(places, *doc))))
                    }
                    None if within.contains(&0) => found.extend(at..end),
                    None => {}
                }
            }
            (at, next) = (end, next + 1);
        }
    }

    pub fn get(&self, doc: DocId) -> DocNumbers {
        let place = self.places.as_ref().map(|places| place(places, doc));
        let at = place.unwrap_or(0);
        match &self.table {
            Some(table) => DocNumbers {
                version: table.versions.get(u64::from(doc)),
                seq_no: table.first(doc).saturating_add(at),
            },
            None => DocNumbers {
                version: place.map_or(1, |place| self.versions.get(place)),
                seq_no: self.first_seq_no.saturating_add(at),
            },
        }
    }
}

/// `None` for an index from before places were recorded. All documents of a
/// commit then have the number of its first operation.
pub(crate) fn places(segment: &SegmentReader) -> Result<Option<Column<u64>>> {
    segment.fast_fields().column_opt::<u64>(PLACE_FIELD).map_err(read_error)
}

pub(crate) fn place(places: &Column<u64>, doc: DocId) -> u64 {
    places.first(doc).unwrap_or(0)
}

/// One of the hidden fields that hold names.
pub struct Names(Option<StrColumn>);

/// The field with what a document is to be routed by.
pub const ROUTING_FIELD: &str = "_routing";
/// The field that names those of a document's fields which have values that
/// could not be indexed.
pub const IGNORED_FIELD: &str = "_ignored";

impl Names {
    pub fn open(segment: &SegmentReader, field: &str) -> Result<Self> {
        segment.fast_fields().str(field).map(Self).map_err(read_error)
    }

    /// The names a document has there, sorted.
    pub fn of(&self, doc: DocId) -> Result<Vec<String>> {
        let Some(column) = &self.0 else { return Ok(Vec::new()) };
        let name = |ordinal| {
            let mut name = String::new();
            column.ord_to_str(ordinal, &mut name).map_err(index_err)?;
            Ok(name)
        };
        column.term_ords(doc).map(name).collect()
    }
}

fn corrupt() -> Error {
    Error::Index("corrupt table of document versions".into())
}

/// Seven bits to a byte, the lowest first.
fn write_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn read_number(rest: &mut &[u8]) -> Result<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, tail) = rest.split_first().ok_or_else(corrupt)?;
        *rest = tail;
        let bits = u64::from(byte & 0x7f);
        if bits << shift >> shift != bits {
            return Err(corrupt());
        }
        n |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(n);
        }
    }
    Err(corrupt())
}

/// A count of things that take at least `size` bytes each.
fn read_count(rest: &mut &[u8], size: usize) -> Result<usize> {
    let count = usize::try_from(read_number(rest)?).map_err(|_| corrupt())?;
    if count > rest.len() / size { Err(corrupt()) } else { Ok(count) }
}

/// How far `to` is from `from`, small either way.
fn write_step(out: &mut Vec<u8>, from: u64, to: u64) {
    let step = to.wrapping_sub(from) as i64;
    write_number(out, ((step << 1) ^ (step >> 63)) as u64);
}

fn read_step(rest: &mut &[u8], from: u64) -> Result<u64> {
    let step = read_number(rest)?;
    let step = (step >> 1) as i64 ^ -((step & 1) as i64);
    Ok(from.wrapping_add(step as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_kept_as_runs() {
        let given = [1, 1, 2, 2, 2, 1, 3, 2, u64::MAX, 0, 0, 1];
        let mut versions = Versions::default();
        (0..).zip(given).for_each(|(at, version)| versions.push(at, version));
        assert_eq!(versions.runs().len(), 5);
        let read = Versions::from_bytes(&versions.to_bytes()).unwrap();
        assert_eq!(read, versions);
        let all: Vec<u64> = (0..given.len() as u64).map(|at| read.get(at)).collect();
        assert_eq!(all, given);
        assert_eq!(read.get(1_000), 1);
        assert_eq!(Versions::default().get(0), 1);
    }

    #[test]
    fn joined_tables_leave_deleted_documents_out() {
        let commit = |first: u64, versions: &[u64]| {
            let mut table = SegmentTable::default();
            versions.iter().for_each(|version| table.push(first, *version));
            table
        };
        let (a, b, c) = (commit(10, &[1, 2, 1]), commit(0, &[5, 1]), commit(10, &[1]));
        let without = |deleted: Option<DocId>| move |doc| Some(doc) != deleted;
        let once = SegmentTable::joined([(&a, without(Some(0))), (&b, without(None))]);
        let twice = SegmentTable::joined([(&once, without(Some(2))), (&c, without(None))]);
        let read = SegmentTable::from_bytes(&{
            let dir = tempfile::tempdir().unwrap();
            let scratch = ScratchDirectory::open(dir.path()).unwrap();
            twice.write(&scratch, "a").unwrap();
            scratch.atomic_read(&table_path("a")).unwrap()
        });
        let read = read.unwrap();
        assert_eq!(read, twice);
        let numbers: Vec<(u64, u64)> =
            (0..read.num_docs()).map(|doc| (read.first(doc), read.versions.get(u64::from(doc)))).collect();
        assert_eq!(numbers, [(10, 2), (10, 1), (0, 1), (10, 1)]);
    }

    #[test]
    fn damaged_tables_are_refused() {
        let versions = Versions::from_runs(&[(3, 200, 2), (1_000, 1, 1 << 40)]);
        let bytes = versions.to_bytes();
        for cut in 0..bytes.len() {
            assert!(Versions::from_bytes(&bytes[..cut]).is_err(), "{cut}");
        }
        assert!(Versions::from_bytes(&[bytes.as_slice(), &[0]].concat()).is_err());
        // A count that would have more memory set aside than there are bytes.
        assert!(Versions::from_bytes(b"RSN1\xff\xff\xff\xff\x7f").is_err());
        assert!(SegmentTable::from_bytes(b"RSN1\x01\xff\xff\xff\xff\x7f").is_err());
    }
}
