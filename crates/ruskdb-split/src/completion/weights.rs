//! The weights of the suggestions of a segment, beside its terms.
//!
//! The terms of a field are in the order of their words, so those that begin
//! the same way are neighbours. This file has the weight of each by its place
//! among them, and the greatest one of every [`CHUNK`]. With that the
//! heaviest of a stretch are found without looking at the others.
//!
//! ```text
//! for each field:
//!   [ for each chunk, how much less than the greatest its weights are ]
//!   [ the chunks: greatest weight, bytes of each number above, their start ]
//! [ header: JSON, says what is where ][ its length: u32 LE ][ magic "RSW1" ]
//! [ footer with a checksum, as every tantivy file has ]
//! ```
//!
//! It says nothing that the terms do not, and is made from them when a split
//! is put together. Merging segments therefore needs nothing of its own.

use std::collections::BTreeMap;
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;

use ruskdb_common::{Error, Result};
use serde::{Deserialize, Serialize};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory, FileSlice, OwnedBytes, TerminatingWrite, WritePtr};
use tantivy::{HasLen, Index, SegmentReader};

use super::{CompletionField, Key};
use crate::scratch::ScratchDirectory;
use crate::{index_err, read_error};

const MAGIC: &[u8; 4] = b"RSW1";
const TAIL: usize = 8;

/// Terms whose greatest weight is known.
pub const CHUNK: u64 = 1024;
/// What is said about a chunk: its greatest weight, the bytes each number
/// takes up, and where they start.
const ENTRY: usize = 4 + 1 + 8;

pub(crate) fn weights_path(segment: &str) -> PathBuf {
    PathBuf::from(format!("{segment}.weights"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FieldHeader {
    name: String,
    terms: u64,
    /// Where its chunks are told about.
    chunks: u64,
}

fn corrupt() -> Error {
    Error::Index("corrupt file of weights".into())
}

/// The weights in one field of a segment.
#[derive(Clone)]
pub struct Weights {
    file: FileSlice,
    terms: u64,
    chunks: u64,
}

/// A run of terms: which, and the greatest weight one of them may have.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub terms: Range<u64>,
    pub greatest: u32,
    width: u8,
    start: u64,
}

/// What the file of a segment says about each field, and where that begins.
/// `None` if there is no such file.
fn headers(directory: &dyn Directory, segment: &str) -> Result<Option<(FileSlice, Vec<FieldHeader>, u64)>> {
    let file = match directory.open_read(&weights_path(segment)) {
        Ok(file) => file,
        Err(OpenReadError::FileDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(read_error(e)),
    };
    let len = file.len();
    let tail = read(&file, len.checked_sub(TAIL).ok_or_else(corrupt)?..len)?;
    let size = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as usize;
    let start = (len - TAIL).checked_sub(size).filter(|_| tail[4..] == MAGIC[..]).ok_or_else(corrupt)?;
    let fields = serde_json::from_slice(&read(&file, start..len - TAIL)?).map_err(|_| corrupt())?;
    Ok(Some((file, fields, start as u64)))
}

/// The bytes of the weights of a segment for each field, which goes by its name
/// in the schema.
pub fn weight_bytes(directory: &dyn Directory, segment: &str) -> Result<Vec<(String, u64)>> {
    let Some((_, fields, _)) = headers(directory, segment)? else { return Ok(Vec::new()) };
    let mut start = 0;
    let bytes = |FieldHeader { name, terms, chunks }: FieldHeader| {
        let end = chunks + terms.div_ceil(CHUNK) * ENTRY as u64;
        (name, end - std::mem::replace(&mut start, end))
    };
    Ok(fields.into_iter().map(bytes).collect())
}

/// Adds up the bytes that each field takes up in a segment, with its terms.
pub(crate) fn count_bytes(
    directory: &dyn Directory,
    segment: &SegmentReader,
    bytes: &mut BTreeMap<String, u64>,
) -> Result<()> {
    let weights = weight_bytes(directory, &segment.segment_id().uuid_string())?;
    if weights.is_empty() {
        return Ok(());
    }
    let usage = segment.space_usage().map_err(index_err)?;
    for (name, of_weights) in weights {
        let of_field = usage.termdict().fields().chain(usage.postings().fields());
        let of_terms = of_field.filter(|usage| usage.field_name() == name);
        let of_terms: u64 = of_terms.map(|usage| usage.total().get_bytes()).sum();
        let path = CompletionField::path(&name).unwrap_or(&name);
        *bytes.entry(path.to_string()).or_default() += of_terms + of_weights;
    }
    Ok(())
}

impl Weights {
    /// Those of a field, called as in the schema. `None` if no document of
    /// the segment has a value for it. Call from a blocking thread.
    pub fn open(directory: &dyn Directory, segment: &str, field: &str) -> Result<Option<Self>> {
        let Some((file, fields, start)) = headers(directory, segment)? else { return Ok(None) };
        let Some(FieldHeader { terms, chunks, .. }) = fields.into_iter().find(|known| known.name == field)
        else {
            return Ok(None);
        };
        let end = terms.div_ceil(CHUNK).checked_mul(ENTRY as u64).and_then(|size| size.checked_add(chunks));
        match end.is_some_and(|end| end <= start) {
            true => Ok(Some(Self { file, terms, chunks })),
            false => Err(corrupt()),
        }
    }

    pub fn num_terms(&self) -> u64 {
        self.terms
    }

    /// The chunks that have some of these terms, which may have others too.
    pub fn chunks(&self, terms: Range<u64>) -> Result<Vec<Chunk>> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if terms.end > self.terms {
            return Err(corrupt());
        }
        let (first, last) = (terms.start / CHUNK, (terms.end - 1) / CHUNK);
        let at = |chunk: u64| self.chunks as usize + chunk as usize * ENTRY;
        let table = read(&self.file, at(first)..at(last + 1))?;
        let chunk = |(entry, number): (&[u8; ENTRY], u64)| {
            let start = number * CHUNK;
            Chunk {
                terms: start..(start + CHUNK).min(self.terms),
                greatest: u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]),
                width: entry[4],
                start: u64::from_le_bytes(std::array::from_fn(|n| entry[5 + n])),
            }
        };
        Ok(table.as_chunks().0.iter().zip(first..).map(chunk).collect())
    }

    /// The weights of the terms of a chunk.
    pub fn of(&self, chunk: &Chunk) -> Result<Vec<u32>> {
        let count = (chunk.terms.end - chunk.terms.start) as usize;
        let width = usize::from(chunk.width);
        if width == 0 {
            return Ok(vec![chunk.greatest; count]);
        }
        let start = usize::try_from(chunk.start).map_err(|_| corrupt())?;
        let range = start..start.checked_add(count * width).ok_or_else(corrupt)?;
        if width > 4 || range.end as u64 > self.chunks {
            return Err(corrupt());
        }
        let less = read(&self.file, range)?;
        let number = |bytes: &[u8]| bytes.iter().rev().fold(0, |sum, byte| sum << 8 | u32::from(*byte));
        Ok(less.chunks_exact(width).map(|less| chunk.greatest.saturating_sub(number(less))).collect())
    }
}

fn read(file: &FileSlice, range: Range<usize>) -> Result<OwnedBytes> {
    file.read_bytes_slice(range).map_err(|e| read_error(OpenReadError::wrap_io_error(e, PathBuf::new())))
}

struct Writer {
    out: WritePtr,
    written: u64,
}

impl Writer {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.written += bytes.len() as u64;
        self.out.write_all(bytes).map_err(index_err)
    }

    /// Writes what a chunk has below its greatest weight and tells about it.
    fn chunk(&mut self, weights: &mut Vec<u32>, table: &mut Vec<u8>) -> Result<()> {
        let Some((least, greatest)) = weights.iter().min().copied().zip(weights.iter().max().copied()) else {
            return Ok(());
        };
        let width = (32 - (greatest - least).leading_zeros()).div_ceil(8) as usize;
        table.extend(greatest.to_le_bytes());
        table.push(width as u8);
        table.extend(self.written.to_le_bytes());
        let mut bytes = Vec::with_capacity(weights.len() * width);
        weights.drain(..).for_each(|weight| bytes.extend(&(greatest - weight).to_le_bytes()[..width]));
        self.write(&bytes)
    }
}

/// Puts the weights of every segment beside its other files, where they are
/// not there yet.
pub(crate) fn write_weights(scratch: &ScratchDirectory) -> Result<()> {
    let index = Index::open(scratch.clone()).map_err(index_err)?;
    for segment in index.searchable_segments().map_err(index_err)? {
        let path = weights_path(&segment.id().uuid_string());
        if !scratch.has(&path) {
            write_segment(index.directory(), path, &SegmentReader::open(&segment).map_err(index_err)?)?;
        }
    }
    Ok(())
}

fn write_segment(directory: &dyn Directory, path: PathBuf, segment: &SegmentReader) -> Result<()> {
    let mut writer = None;
    let mut fields = Vec::new();
    for (field, entry) in segment.schema().fields() {
        let Some(has_contexts) = CompletionField::is_called(entry.name()) else { continue };
        let index = segment.inverted_index(field).map_err(index_err)?;
        let terms = index.terms();
        if terms.num_terms() == 0 {
            continue;
        }
        let writer = match &mut writer {
            Some(writer) => writer,
            none => none.insert(Writer { out: directory.open_write(&path).map_err(index_err)?, written: 0 }),
        };
        let (mut weights, mut table) = (Vec::with_capacity(CHUNK as usize), Vec::new());
        let mut stream = terms.stream().map_err(index_err)?;
        while stream.advance() {
            weights.push(Key::read(stream.key(), has_contexts)?.weight);
            if weights.len() as u64 == CHUNK {
                writer.chunk(&mut weights, &mut table)?;
            }
        }
        writer.chunk(&mut weights, &mut table)?;
        fields.push(FieldHeader {
            name: entry.name().to_string(),
            terms: terms.num_terms() as u64,
            chunks: writer.written,
        });
        writer.write(&table)?;
    }
    let Some(mut writer) = writer else { return Ok(()) };
    let header = serde_json::to_vec(&fields).map_err(Error::internal)?;
    writer.write(&header)?;
    writer.write(&(header.len() as u32).to_le_bytes())?;
    writer.write(MAGIC)?;
    writer.out.terminate().map_err(index_err)
}
