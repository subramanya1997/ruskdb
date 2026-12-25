//! Vectors of documents that have not got their numbers yet.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_vector::Space;
use tantivy::Index;
use tantivy::directory::{Directory, MmapDirectory};

use super::DocVector;
use super::file::VectorsWriter;
use crate::numbers::places;
use crate::{index_err, read_error};

/// Holds the vectors of a split being written, on disk. A document is known
/// by its place among the operations of the commit.
pub struct VectorSpool {
    dir: PathBuf,
    fields: BTreeMap<Arc<str>, Spooled>,
}

struct Spooled {
    space: Space,
    file: PathBuf,
    out: BufWriter<File>,
    /// Of the documents, in the order their vectors came.
    places: Vec<u64>,
    magnitudes: Vec<f32>,
}

impl VectorSpool {
    /// For the split written in `dir`. Nothing is there before there are
    /// vectors.
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), fields: BTreeMap::new() }
    }

    /// Adds the vectors of the document at `place`.
    pub fn add(&mut self, place: u64, vectors: Vec<DocVector>) -> Result<()> {
        for DocVector { field, space, vector } in vectors {
            let number = self.fields.len();
            let spooled = match self.fields.entry(field.clone()) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let file = PathBuf::from(format!("{number}.spool"));
                    let out = File::create(self.dir.join(&file)).map_err(index_err)?;
                    let out = BufWriter::with_capacity(256 << 10, out);
                    new.insert(Spooled { space, file, out, places: Vec::new(), magnitudes: Vec::new() })
                }
            };
            if spooled.space != space {
                return Err(Error::Internal(format!("vectors of [{field}] of two kinds")));
            }
            spooled.out.write_all(&vector.bytes).map_err(index_err)?;
            spooled.places.push(place);
            spooled.magnitudes.push(vector.magnitude);
        }
        Ok(())
    }

    /// Gives each segment of the committed `index` the vectors of its
    /// documents. Those of documents that are gone are dropped.
    pub fn finish(mut self, index: &Index) -> Result<()> {
        if self.fields.is_empty() {
            return Ok(());
        }
        let dir = MmapDirectory::open(&self.dir).map_err(index_err)?;
        let mut stored = Vec::with_capacity(self.fields.len());
        for field in self.fields.values_mut() {
            field.out.flush().map_err(index_err)?;
            let mut by_place: Vec<_> =
                field.places.iter().zip(0usize..).map(|(place, at)| (*place, at)).collect();
            by_place.sort_unstable();
            stored.push((dir.get_file_handle(&field.file).map_err(read_error)?, by_place));
        }
        for segment in index.searchable_segments().map_err(index_err)? {
            let id = segment.id().uuid_string();
            let segment = tantivy::SegmentReader::open(&segment).map_err(index_err)?;
            let places =
                places(&segment)?.ok_or_else(|| Error::Internal("documents without places".into()))?;
            let mut writer = VectorsWriter::new(&self.dir, &id, segment.max_doc());
            for ((name, field), (stored, by_place)) in self.fields.iter().zip(&stored) {
                let size = field.space.bytes();
                let mut out = writer.field(name, field.space);
                for doc in 0..segment.max_doc() {
                    let Some(place) = places.first(doc) else { continue };
                    let Ok(found) = by_place.binary_search_by_key(&place, |(place, _)| *place) else {
                        continue;
                    };
                    let at = by_place[found].1;
                    let vector = stored.read_bytes(at * size..(at + 1) * size).map_err(index_err)?;
                    out.push(doc, &vector, field.magnitudes[at])?;
                }
                out.finish()?;
            }
            writer.finish()?;
        }
        drop(stored);
        for field in self.fields.values() {
            std::fs::remove_file(self.dir.join(&field.file)).map_err(index_err)?;
        }
        Ok(())
    }
}
