//! Merging splits written before the mapping grew with later ones.

use std::io::Write;

use ruskdb_common::{Error, Result};
use tantivy::Index;
use tantivy::directory::{CompositeFile, CompositeWrite, Directory};
use tantivy::index::SegmentComponent;
use tantivy::schema::Field;

use crate::directory::{fields, same_fields};
use crate::index_err;

/// Of the `meta.json` of several splits, the schema with the most fields.
/// The others are beginnings of it, since a mapping only ever grows.
pub fn widest_schema(metas: &[serde_json::Value]) -> Result<serde_json::Value> {
    let schemas = || metas.iter().map(|meta| &meta["schema"]);
    let widest = schemas().max_by_key(|schema| fields(schema).len());
    let widest = widest.ok_or_else(|| Error::invalid("nothing to merge"))?;
    schemas().try_for_each(|schema| same_fields(schema, widest))?;
    Ok(widest.clone())
}

/// Records for the segments of `index` that lack them the lengths of fields
/// they do not have: zero for every document. Merging asks for the lengths
/// of all fields of the schema, though it does without everything else.
pub fn complete_lengths(index: &Index) -> Result<()> {
    let schema = index.schema();
    let with_lengths = schema.fields().filter(|(_, entry)| entry.has_fieldnorms()).map(|(field, _)| field);
    let with_lengths: Vec<Field> = with_lengths.collect();
    for segment in index.searchable_segments().map_err(index_err)? {
        let path = segment.meta().relative_path(SegmentComponent::FieldNorms);
        let file = segment.open_read(SegmentComponent::FieldNorms).map_err(index_err)?;
        let known = CompositeFile::open(&file).map_err(index_err)?;
        if with_lengths.iter().all(|field| known.open_read(*field).is_some()) {
            continue;
        }
        let mut lengths = Vec::with_capacity(with_lengths.len());
        for field in &with_lengths {
            lengths.push(match known.open_read(*field) {
                Some(data) => data.read_bytes().map_err(index_err)?.as_slice().to_vec(),
                None => vec![0; segment.meta().max_doc() as usize],
            });
        }
        let directory = index.directory();
        directory.delete(&path).map_err(index_err)?;
        let write = directory.open_write(&path).map_err(index_err)?;
        let mut out = CompositeWrite::wrap(write);
        let written = with_lengths
            .iter()
            .zip(&lengths)
            .try_for_each(|(field, data)| out.for_field(*field).write_all(data))
            .and_then(|()| out.close());
        written.map_err(|e| Error::Index(e.to_string()))?;
    }
    Ok(())
}
