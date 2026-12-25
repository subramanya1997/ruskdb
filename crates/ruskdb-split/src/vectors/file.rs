//! The file with the vectors of a segment.
//!
//! ```text
//! for each field:
//!   [ the vectors, one after the other, in the order of their documents ]
//!   [ the documents that have one: u32 LE each, unless all have ]
//!   [ the lengths of the vectors: f32 LE each, if the field keeps them ]
//! [ header: JSON, says what is where ]
//! [ length of the header: u32 LE ][ magic "RSV1" ]
//! [ what tantivy has at the end of each of its files ]
//! ```
//!
//! What is read to open it comes last, so that the file can be written in one
//! go. A segment without vectors has no such file.

use std::collections::BTreeMap;
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ruskdb_common::{Error, Result};
use ruskdb_vector::{Element, Numbers, Similarity, Space};
use serde::{Deserialize, Serialize};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::footer::Footer;
use tantivy::directory::{Directory, FileSlice, ManagedDirectory, OwnedBytes, TerminatingWrite, WritePtr};
use tantivy::{DocId, HasLen};

use crate::scratch::ScratchDirectory;
use crate::{index_err, read_error};

const MAGIC: &[u8; 4] = b"RSV1";
/// The length of the header and the magic.
const TAIL: usize = 8;

/// What the files of tantivy end with.
const TANTIVY_MAGIC: u32 = 1337;

/// The file with the vectors of a segment.
pub(crate) fn vectors_path(segment: &str) -> PathBuf {
    PathBuf::from(format!("{segment}.vectors"))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Section(u64, u64);

impl Section {
    fn range(self) -> Range<usize> {
        self.0 as usize..self.1 as usize
    }

    fn len(self) -> u64 {
        self.1.saturating_sub(self.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FieldHeader {
    name: String,
    element: String,
    similarity: String,
    dims: usize,
    /// How many documents have a vector.
    count: usize,
    vectors: Section,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    docs: Option<Section>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    magnitudes: Option<Section>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Header {
    fields: Vec<FieldHeader>,
}

fn corrupt() -> Error {
    Error::Index("corrupt file of vectors".into())
}

impl FieldHeader {
    /// What its vectors are like, if the rest of the header fits that.
    fn space(&self, file_len: u64) -> Option<Space> {
        let space = Space {
            element: Element::parse(&self.element)?,
            similarity: Similarity::parse(&self.similarity)?,
            dims: self.dims,
        };
        let (least, most) = space.element.dims();
        let fits = |section: Section, each: usize| {
            section.1 <= file_len && Some(section.len()) == (self.count as u64).checked_mul(each as u64)
        };
        let sound = (least..=most).contains(&self.dims)
            && fits(self.vectors, space.bytes())
            && self.docs.is_none_or(|docs| fits(docs, 4))
            && self.magnitudes.is_none_or(|magnitudes| fits(magnitudes, 4))
            && (self.magnitudes.is_some() || !space.keeps_magnitudes());
        sound.then_some(space)
    }
}

/// The vectors of a segment.
#[derive(Debug, Clone, Default)]
pub struct SegmentVectors {
    fields: Vec<FieldVectors>,
}

impl SegmentVectors {
    /// Reads what there is in the segment with this uuid, and no vector yet.
    /// Call from a blocking thread.
    pub fn open(directory: &ManagedDirectory, segment: &str) -> Result<Self> {
        let path = vectors_path(segment);
        if !directory.exists(&path).map_err(read_error)? {
            return Ok(Self::default());
        }
        let file = directory.open_read(&path).map_err(read_error)?;
        let read = |range| read(&file, range);
        let len = file.len();
        let tail = read(len.checked_sub(TAIL).ok_or_else(corrupt)?..len)?;
        let size = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as usize;
        let start = (len - TAIL).checked_sub(size).filter(|_| tail[4..] == MAGIC[..]).ok_or_else(corrupt)?;
        let header: Header = serde_json::from_slice(&read(start..len - TAIL)?).map_err(|_| corrupt())?;
        let field = |header: FieldHeader| {
            let space = header.space(start as u64).ok_or_else(corrupt)?;
            Ok(FieldVectors { file: file.clone(), space, header: Arc::new(header), docs: Arc::default() })
        };
        Ok(Self { fields: header.fields.into_iter().map(field).collect::<Result<_>>()? })
    }

    /// How many there are in each field.
    pub(super) fn counts(&self) -> impl Iterator<Item = (&str, usize)> {
        self.fields.iter().map(|field| (&*field.header.name, field.header.count))
    }

    pub fn field(&self, name: &str) -> Option<&FieldVectors> {
        self.fields.iter().find(|field| field.header.name == name)
    }

    /// The bytes that each field takes up.
    pub fn sizes(&self) -> impl Iterator<Item = (&str, u64)> {
        self.fields.iter().map(|field| {
            let header = &field.header;
            let sections = [Some(header.vectors), header.docs, header.magnitudes];
            (header.name.as_str(), sections.into_iter().flatten().map(Section::len).sum())
        })
    }
}

fn read(file: &FileSlice, range: Range<usize>) -> Result<OwnedBytes> {
    file.read_bytes_slice(range).map_err(|e| read_error(OpenReadError::wrap_io_error(e, PathBuf::new())))
}

/// The vectors that the documents of a segment have in one field. They are
/// numbered in the order of the documents.
#[derive(Debug, Clone)]
pub struct FieldVectors {
    file: FileSlice,
    space: Space,
    header: Arc<FieldHeader>,
    /// Read once.
    docs: Arc<OnceLock<DocIds>>,
}

impl FieldVectors {
    pub fn space(&self) -> Space {
        self.space
    }

    pub fn len(&self) -> usize {
        self.header.count
    }

    pub fn is_empty(&self) -> bool {
        self.header.count == 0
    }

    /// Whose they are.
    pub fn docs(&self) -> Result<DocIds> {
        if let Some(docs) = self.docs.get() {
            return Ok(docs.clone());
        }
        let docs = match self.header.docs {
            Some(docs) => DocIds::These(read(&self.file, docs.range())?),
            None => DocIds::All(self.header.count as DocId),
        };
        Ok(self.docs.get_or_init(|| docs).clone())
    }

    /// The lengths of those of these numbers, if they are kept.
    pub fn magnitudes(&self, range: Range<usize>) -> Result<Magnitudes> {
        let Some(section) = self.header.magnitudes else { return Ok(Magnitudes(None)) };
        let start = section.0 as usize;
        read(&self.file, start + range.start * 4..start + range.end * 4).map(|bytes| Magnitudes(Some(bytes)))
    }

    /// The vector of a document.
    pub fn of(&self, doc: DocId) -> Result<Option<Numbers>> {
        let Some(number) = self.docs()?.number_of(doc) else { return Ok(None) };
        let one = number..number + 1;
        let (vector, magnitude) = (self.vectors(one.clone())?, self.magnitudes(one)?.get(0));
        Ok(Some(self.space.decode(&vector, magnitude)))
    }

    /// The vectors of these numbers, one after the other.
    pub fn vectors(&self, range: Range<usize>) -> Result<OwnedBytes> {
        let (start, each) = (self.header.vectors.0 as usize, self.space.bytes());
        read(&self.file, start + range.start * each..start + range.end * each)
    }
}

/// The lengths of some vectors, by their place among those read.
pub struct Magnitudes(Option<OwnedBytes>);

impl Magnitudes {
    #[inline]
    pub fn get(&self, at: usize) -> f32 {
        let Some(bytes) = &self.0 else { return 1.0 };
        let bytes = &bytes[at * 4..at * 4 + 4];
        f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    pub fn are_kept(&self) -> bool {
        self.0.is_some()
    }
}

/// The documents that have a vector, in order.
#[derive(Debug, Clone)]
pub enum DocIds {
    /// All there are, this many.
    All(DocId),
    These(OwnedBytes),
}

impl DocIds {
    pub fn len(&self) -> usize {
        match self {
            Self::All(count) => *count as usize,
            Self::These(ids) => ids.len() / 4,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The document of the vector with this number.
    #[inline]
    pub fn get(&self, number: usize) -> DocId {
        match self {
            Self::All(_) => number as DocId,
            Self::These(ids) => {
                let bytes = &ids[number * 4..number * 4 + 4];
                DocId::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            }
        }
    }

    /// The number of the first vector of this document or a later one, given
    /// that it is not before `from`.
    pub fn at_or_after(&self, doc: DocId, from: usize) -> usize {
        match self {
            Self::All(count) => (doc.min(*count) as usize).max(from),
            Self::These(_) => {
                let (mut low, mut high) = (from, self.len());
                while low < high {
                    let middle = low + (high - low) / 2;
                    if self.get(middle) < doc { low = middle + 1 } else { high = middle }
                }
                low
            }
        }
    }

    /// The number of the vector of a document, if it has one.
    pub fn number_of(&self, doc: DocId) -> Option<usize> {
        let at = self.at_or_after(doc, 0);
        (at < self.len() && self.get(at) == doc).then_some(at)
    }
}

/// Writes the file of a segment, one field after the other.
pub(crate) struct VectorsWriter {
    files: ScratchDirectory,
    path: PathBuf,
    /// Not there before the first vector is.
    out: Option<WritePtr>,
    written: u64,
    checksum: crc32fast::Hasher,
    max_doc: DocId,
    header: Header,
}

impl VectorsWriter {
    pub fn new(files: &ScratchDirectory, segment: &str, max_doc: DocId) -> Self {
        Self {
            files: files.clone(),
            path: vectors_path(segment),
            out: None,
            written: 0,
            checksum: crc32fast::Hasher::new(),
            max_doc,
            header: Header::default(),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let out = match &mut self.out {
            Some(out) => out,
            none => none.insert(self.files.open_write(&self.path).map_err(index_err)?),
        };
        self.written += bytes.len() as u64;
        self.checksum.update(bytes);
        out.write_all(bytes).map_err(index_err)
    }

    /// The vectors that come from here on are of this field. Their lengths
    /// are kept if comparing them takes that, or `keeps_lengths` says so.
    pub fn field(&mut self, name: &str, space: Space, keeps_lengths: bool) -> FieldWriter<'_> {
        let keeps = keeps_lengths || space.keeps_magnitudes();
        let (start, magnitudes) = (self.written, keeps.then(Vec::new));
        FieldWriter { file: self, name: name.into(), space, start, docs: Vec::new(), magnitudes }
    }

    pub fn finish(mut self) -> Result<()> {
        if self.header.fields.is_empty() {
            return Ok(());
        }
        let header = serde_json::to_vec(&self.header).map_err(Error::internal)?;
        self.write(&header)?;
        self.write(&(header.len() as u32).to_le_bytes())?;
        self.write(MAGIC)?;
        let footer = Footer { version: tantivy::version().clone(), crc: self.checksum.clone().finalize() };
        let footer = serde_json::to_vec(&footer).map_err(Error::internal)?;
        self.write(&footer)?;
        self.write(&(footer.len() as u32).to_le_bytes())?;
        self.write(&TANTIVY_MAGIC.to_le_bytes())?;
        self.out.into_iter().try_for_each(TerminatingWrite::terminate).map_err(index_err)
    }
}

/// Writes the vectors of one field, in the order of their documents.
pub(crate) struct FieldWriter<'a> {
    file: &'a mut VectorsWriter,
    name: String,
    space: Space,
    start: u64,
    docs: Vec<DocId>,
    magnitudes: Option<Vec<f32>>,
}

impl FieldWriter<'_> {
    pub fn push(&mut self, doc: DocId, vector: &[u8], magnitude: f32) -> Result<()> {
        if vector.len() != self.space.bytes() || self.docs.last().is_some_and(|last| *last >= doc) {
            return Err(Error::Internal("a vector out of place".into()));
        }
        self.docs.push(doc);
        self.magnitudes.iter_mut().for_each(|magnitudes| magnitudes.push(magnitude));
        self.file.write(vector)
    }

    pub fn finish(self) -> Result<()> {
        let Self { file, name, space, start, docs, magnitudes } = self;
        if docs.is_empty() {
            return Ok(());
        }
        let vectors = Section(start, file.written);
        let max_doc = file.max_doc as usize;
        let mut section = |bytes: Vec<u8>| {
            let start = file.written;
            file.write(&bytes).map(|()| Section(start, file.written))
        };
        let count = docs.len();
        let listed = (count < max_doc).then(|| docs.iter().flat_map(|doc| doc.to_le_bytes()).collect());
        let docs = listed.map(&mut section).transpose()?;
        let magnitudes = magnitudes
            .map(|magnitudes| magnitudes.iter().flat_map(|n| n.to_le_bytes()).collect())
            .map(&mut section)
            .transpose()?;
        file.header.fields.push(FieldHeader {
            name,
            element: space.element.name().into(),
            similarity: space.similarity.name().into(),
            dims: space.dims,
            count,
            vectors,
            docs,
            magnitudes,
        });
        Ok(())
    }
}

/// A segment to be merged: its vectors, how many documents it has, and which
/// of them are kept.
pub struct Part<'a> {
    pub vectors: SegmentVectors,
    pub max_doc: DocId,
    pub is_alive: Box<dyn Fn(DocId) -> bool + 'a>,
}

/// Writes the vectors of a segment with `max_doc` documents, which are those
/// of the `parts` one after the other, as far as they are kept.
pub fn join_vectors(
    files: &ScratchDirectory,
    segment: &str,
    max_doc: DocId,
    parts: &[Part<'_>],
) -> Result<()> {
    /// How many vectors are read at once.
    const CHUNK: usize = 256;
    let mut spaces = BTreeMap::new();
    for field in parts.iter().flat_map(|part| &part.vectors.fields) {
        let (known, all_keep) = spaces.entry(field.header.name.as_str()).or_insert((field.space, true));
        *all_keep &= field.header.magnitudes.is_some();
        if *known != field.space {
            return Err(Error::Internal(format!("vectors of [{}] of two kinds", field.header.name)));
        }
    }
    let mut writer = VectorsWriter::new(files, segment, max_doc);
    for (name, (space, all_keep)) in spaces {
        let mut out = writer.field(name, space, all_keep);
        // How many documents have been kept.
        let mut kept: DocId = 0;
        for part in parts {
            let field = part.vectors.field(name);
            let docs = field.map(FieldVectors::docs).transpose()?;
            let count = docs.as_ref().map_or(0, DocIds::len);
            let mut doc = 0;
            for start in (0..count).step_by(CHUNK) {
                let (Some(field), Some(docs)) = (field, &docs) else { break };
                let range = start..(start + CHUNK).min(count);
                let (vectors, magnitudes) = (field.vectors(range.clone())?, field.magnitudes(range.clone())?);
                for (at, vector) in vectors.chunks_exact(space.bytes()).enumerate() {
                    let of = docs.get(start + at);
                    kept += (doc..of).filter(|doc| (part.is_alive)(*doc)).count() as DocId;
                    doc = of + 1;
                    if (part.is_alive)(of) {
                        out.push(kept, vector, magnitudes.get(at))?;
                        kept += 1;
                    }
                }
            }
            kept += (doc..part.max_doc).filter(|doc| (part.is_alive)(*doc)).count() as DocId;
        }
        if kept != max_doc {
            return Err(Error::Internal("a merged segment has other documents than its parts".into()));
        }
        out.finish()?;
    }
    writer.finish()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// A folder to write to, and the way tantivy reads it.
    fn folder(dir: &Path) -> (ScratchDirectory, ManagedDirectory) {
        let scratch = ScratchDirectory::open(dir).unwrap();
        (scratch.clone(), ManagedDirectory::wrap(Box::new(scratch)).unwrap())
    }

    fn space(similarity: Similarity) -> Space {
        Space { element: Element::Float, similarity, dims: 2 }
    }

    /// A segment whose document `n` has the vector `[n, first]` in each field
    /// that lists it. All lengths are kept, but not in the segment `b`.
    fn segment(
        files: &ScratchDirectory,
        name: &str,
        max_doc: DocId,
        first: f32,
        fields: &[(&str, Similarity, &[DocId])],
    ) {
        let mut writer = VectorsWriter::new(files, name, max_doc);
        for (field, similarity, docs) in fields {
            let mut out = writer.field(field, space(*similarity), name != "b");
            for doc in *docs {
                let numbers = Numbers::Floats(vec![*doc as f32, first]);
                let vector = space(*similarity).encode(&numbers).unwrap();
                out.push(*doc, &vector.bytes, vector.magnitude).unwrap();
            }
            out.finish().unwrap();
        }
        writer.finish().unwrap();
    }

    fn contents(vectors: &SegmentVectors, field: &str) -> Vec<(DocId, Vec<f32>, f32)> {
        let field = vectors.field(field).unwrap();
        let (docs, all) = (field.docs().unwrap(), 0..field.len());
        let (bytes, magnitudes) =
            (field.vectors(all.clone()).unwrap(), field.magnitudes(all.clone()).unwrap());
        all.map(|at| {
            let Numbers::Floats(floats) = field.space().decode(&bytes[at * 8..at * 8 + 8], 1.0) else {
                panic!()
            };
            (docs.get(at), floats, magnitudes.get(at))
        })
        .collect()
    }

    #[test]
    fn merging_keeps_vectors_with_their_documents() {
        use Similarity::{Cosine, L2Norm};
        let dir = tempfile::tempdir().unwrap();
        let (scratch, files) = folder(dir.path());
        let first = [("v", Cosine, &[1, 3][..]), ("w", L2Norm, &[0, 1, 2, 3]), ("x", L2Norm, &[0])];
        segment(&scratch, "a", 4, 7.0, &first);
        segment(&scratch, "b", 2, 8.0, &[("v", Cosine, &[0, 1]), ("x", L2Norm, &[0])]);
        segment(&scratch, "none", 3, 9.0, &[]);
        assert!(!scratch.has(Path::new("none.vectors")));

        let part = |name: &str, max_doc, dead: &'static [DocId]| Part {
            vectors: SegmentVectors::open(&files, name).unwrap(),
            max_doc,
            is_alive: Box::new(move |doc| !dead.contains(&doc)),
        };
        let parts = [part("a", 4, &[1, 2]), part("none", 3, &[0]), part("b", 2, &[])];
        join_vectors(&scratch, "c", 6, &parts).unwrap();
        let joined = SegmentVectors::open(&files, "c").unwrap();
        assert!(files.validate_checksum(Path::new("c.vectors")).unwrap());
        let length = |a: f32, b: f32| (a * a + b * b).sqrt();
        assert_eq!(
            contents(&joined, "v"),
            [
                (1, vec![3.0, 7.0], length(3.0, 7.0)),
                (4, vec![0.0, 8.0], 8.0),
                (5, vec![1.0, 8.0], length(1.0, 8.0))
            ]
        );
        assert_eq!(contents(&joined, "w"), [(0, vec![0.0, 7.0], 7.0), (1, vec![3.0, 7.0], length(3.0, 7.0))]);
        assert_eq!(contents(&joined, "x"), [(0, vec![0.0, 7.0], 1.0), (4, vec![0.0, 8.0], 1.0)]);
        assert!(join_vectors(&scratch, "d", 7, &parts).is_err());

        let docs = joined.field("v").unwrap().docs().unwrap();
        assert_eq!(
            [0, 1, 2, 4, 5, 6].map(|doc| docs.number_of(doc)),
            [None, Some(0), None, Some(1), Some(2), None]
        );
        let all = SegmentVectors::open(&files, "b").unwrap().field("v").unwrap().docs().unwrap();
        assert!(matches!(all, DocIds::All(2)));
        assert_eq!([0, 1, 2].map(|doc| all.number_of(doc)), [Some(0), Some(1), None]);
    }

    #[test]
    fn damaged_files_are_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let (scratch, files) = folder(dir.path());
        segment(&scratch, "a", 2, 7.0, &[("v", Similarity::L2Norm, &[0, 1])]);
        let bytes = files.atomic_read(Path::new("a.vectors")).unwrap();
        let header = files.open_read(Path::new("a.vectors")).unwrap().len();
        for damaged in [
            &bytes[..3],
            &bytes[1..],
            &bytes[..bytes.len() - 1],
            &[&bytes[..header - 8], &[0xff; 4], &bytes[header - 4..]].concat(),
        ] {
            scratch.put(Path::new("b.vectors"), damaged.to_vec()).unwrap();
            assert!(SegmentVectors::open(&files, "b").is_err());
        }
    }
}
