//! Vectors of documents that have not got their numbers yet.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_vector::Space;
use tantivy::directory::{Directory, FileHandle, TerminatingWrite, WritePtr};
use tantivy::{DocId, Index};

use super::file::VectorsWriter;
use super::{DocVector, VectorField};
use crate::numbers::places;
use crate::scratch::ScratchDirectory;
use crate::{index_err, read_error};

/// Whose a vector is: the place of the document among the operations of the
/// commit, and the number of the [object](DocVector::object) in it.
pub(crate) type Owner = (u64, u32);

/// Holds the vectors of a split being written.
pub struct VectorSpool {
    files: ScratchDirectory,
    fields: BTreeMap<Arc<str>, Spooled>,
}

struct Spooled {
    space: Space,
    file: PathBuf,
    out: WritePtr,
    /// In the order in which the vectors came.
    owners: Vec<Owner>,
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
        for DocVector { field, space, vector, object, keeps_length } in vectors {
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
                        owners: Vec::new(),
                        magnitudes: Vec::new(),
                        keeps_lengths: true,
                    })
                }
            };
            if spooled.space != space {
                return Err(Error::Internal(format!("vectors of [{field}] of two kinds")));
            }
            spooled.out.write_all(&vector.bytes).map_err(index_err)?;
            spooled.owners.push((place, object));
            spooled.magnitudes.push(vector.magnitude);
            spooled.keeps_lengths &= keeps_length;
        }
        Ok(())
    }

    /// Once all have come.
    pub fn close(self) -> Result<SpooledVectors> {
        let Self { files, fields } = self;
        let closed = fields.into_iter().map(|(name, spooled)| {
            let Spooled { space, file, out, owners, magnitudes, keeps_lengths } = spooled;
            out.terminate().map_err(index_err)?;
            let mut by_owner: Vec<(Owner, usize)> = owners.into_iter().zip(0..).collect();
            by_owner.sort_unstable();
            let stored = files.get_file_handle(&file).map_err(read_error)?;
            Ok((name, Closed { space, file, stored, by_owner, magnitudes, keeps_lengths }))
        });
        let fields = closed.collect::<Result<_>>()?;
        Ok(SpooledVectors { files, fields })
    }
}

/// All vectors of a split, to be given to its segments.
pub struct SpooledVectors {
    files: ScratchDirectory,
    fields: BTreeMap<Arc<str>, Closed>,
}

struct Closed {
    space: Space,
    file: PathBuf,
    stored: Arc<dyn FileHandle>,
    by_owner: Vec<(Owner, usize)>,
    magnitudes: Vec<f32>,
    keeps_lengths: bool,
}

impl SpooledVectors {
    /// Whether there are vectors in any of these fields.
    pub(crate) fn has_any(&self, fields: &[VectorField]) -> bool {
        fields.iter().any(|field| self.fields.contains_key(&field.name))
    }

    /// Gives each segment of the committed `index` the vectors its documents
    /// have in `fields`. Those of documents that are gone are dropped.
    pub fn give(&self, index: &Index, fields: &[VectorField]) -> Result<()> {
        if !self.has_any(fields) {
            return Ok(());
        }
        for segment in index.searchable_segments().map_err(index_err)? {
            let id = segment.id().uuid_string();
            let segment = tantivy::SegmentReader::open(&segment).map_err(index_err)?;
            let places =
                places(&segment)?.ok_or_else(|| Error::Internal("documents without places".into()))?;
            let owner = |doc| places.first(doc).map(|place| (place, 0));
            self.write(&id, segment.max_doc(), fields, owner)?;
        }
        Ok(())
    }

    /// Writes the vectors of a segment, given who has which number in it.
    pub(crate) fn write(
        &self,
        segment: &str,
        max_doc: DocId,
        fields: &[VectorField],
        owner: impl Fn(DocId) -> Option<Owner>,
    ) -> Result<()> {
        let mut writer = VectorsWriter::new(&self.files, segment, max_doc);
        for (name, closed) in &self.fields {
            if !fields.iter().any(|field| field.name == *name) {
                continue;
            }
            let Closed { space, stored, by_owner, magnitudes, keeps_lengths, .. } = closed;
            let size = space.bytes();
            let mut out = writer.field(name, *space, *keeps_lengths);
            for doc in 0..max_doc {
                let Some(owner) = owner(doc) else { continue };
                let Ok(found) = by_owner.binary_search_by_key(&owner, |(owner, _)| *owner) else {
                    continue;
                };
                let at = by_owner[found].1;
                let vector = stored.read_bytes(at * size..(at + 1) * size).map_err(index_err)?;
                out.push(doc, &vector, magnitudes[at])?;
            }
            out.finish()?;
        }
        writer.finish()
    }

    /// Takes away the files they are in.
    pub fn remove(self) -> Result<()> {
        for Closed { file, stored, .. } in self.fields.into_values() {
            drop(stored);
            self.files.delete(&file).map_err(index_err)?;
        }
        Ok(())
    }
}
