//! Vectors of documents that have not got their numbers yet.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_vector::Space;
use tantivy::Index;
use tantivy::directory::{Directory, TerminatingWrite, WritePtr};

use super::DocVector;
use super::file::VectorsWriter;
use crate::numbers::places;
use crate::scratch::ScratchDirectory;
use crate::{index_err, read_error};

/// Holds the vectors of a split being written. A document is known
/// by its place among the operations of the commit.
pub struct VectorSpool {
    files: ScratchDirectory,
    fields: BTreeMap<Arc<str>, Spooled>,
}

struct Spooled {
    space: Space,
    file: PathBuf,
    out: WritePtr,
    /// Of the documents, in the order their vectors came.
    places: Vec<u64>,
    magnitudes: Vec<f32>,
    keeps_lengths: bool,
}

impl VectorSpool {
    /// For the split put together in `files`. Nothing is there before there
    /// are vectors.
    pub fn new(files: ScratchDirectory) -> Self {
        Self { files, fields: BTreeMap::new() }
    }

    /// Adds the vectors of the document at `place`.
    pub fn add(&mut self, place: u64, vectors: Vec<DocVector>) -> Result<()> {
        for DocVector { field, space, vector, keeps_length } in vectors {
            let number = self.fields.len();
            let spooled = match self.fields.entry(field.clone()) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let file = PathBuf::from(format!("{number}.spool"));
                    let out = self.files.open_write(&file).map_err(index_err)?;
                    new.insert(Spooled {
                        space,
                        file,
                        out,
                        places: Vec::new(),
                        magnitudes: Vec::new(),
                        keeps_lengths: true,
                    })
                }
            };
            if spooled.space != space {
                return Err(Error::Internal(format!("vectors of [{field}] of two kinds")));
            }
            spooled.out.write_all(&vector.bytes).map_err(index_err)?;
            spooled.places.push(place);
            spooled.magnitudes.push(vector.magnitude);
            spooled.keeps_lengths &= keeps_length;
        }
        Ok(())
    }

    /// Gives each segment of the committed `index` the vectors of its
    /// documents. Those of documents that are gone are dropped.
    pub fn finish(self, index: &Index) -> Result<()> {
        let mut spooled = Vec::with_capacity(self.fields.len());
        for (name, Spooled { space, file, out, places, magnitudes, keeps_lengths }) in self.fields {
            out.terminate().map_err(index_err)?;
            let mut by_place: Vec<(u64, usize)> = places.into_iter().zip(0..).collect();
            by_place.sort_unstable();
            let stored = self.files.get_file_handle(&file).map_err(read_error)?;
            spooled.push((name, space, file, stored, by_place, magnitudes, keeps_lengths));
        }
        if spooled.is_empty() {
            return Ok(());
        }
        for segment in index.searchable_segments().map_err(index_err)? {
            let id = segment.id().uuid_string();
            let segment = tantivy::SegmentReader::open(&segment).map_err(index_err)?;
            let places =
                places(&segment)?.ok_or_else(|| Error::Internal("documents without places".into()))?;
            let mut writer = VectorsWriter::new(&self.files, &id, segment.max_doc());
            for (name, space, _, stored, by_place, magnitudes, keeps_lengths) in &spooled {
                let size = space.bytes();
                let mut out = writer.field(name, *space, *keeps_lengths);
                for doc in 0..segment.max_doc() {
                    let Some(place) = places.first(doc) else { continue };
                    let Ok(found) = by_place.binary_search_by_key(&place, |(place, _)| *place) else {
                        continue;
                    };
                    let at = by_place[found].1;
                    let vector = stored.read_bytes(at * size..(at + 1) * size).map_err(index_err)?;
                    out.push(doc, &vector, magnitudes[at])?;
                }
                out.finish()?;
            }
            writer.finish()?;
        }
        for (_, _, file, stored, ..) in spooled {
            drop(stored);
            self.files.delete(&file).map_err(index_err)?;
        }
        Ok(())
    }
}
