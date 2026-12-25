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

/// The `meta.json` of an index that has the segments of several, whose files
/// have been put together.
pub fn combine_metas(metas: Vec<serde_json::Value>) -> Result<serde_json::Value> {
    let schema = widest_schema(&metas)?;
    let mut metas = metas.into_iter();
    let mut combined = metas.next().ok_or_else(|| Error::invalid("nothing to merge"))?;
    combined["schema"] = schema;
    for mut meta in metas {
        let segments = meta["segments"].take();
        let (Some(all), serde_json::Value::Array(more)) = (combined["segments"].as_array_mut(), segments)
        else {
            return Err(Error::Index("split meta.json has no segments".into()));
        };
        all.extend(more);
        let opstamp = combined["opstamp"].as_u64().max(meta["opstamp"].as_u64());
        combined["opstamp"] = opstamp.into();
    }
    Ok(combined)
}

/// Whether the files of an index are as they were written. Merging copies
/// much of the data without looking at it, and what went into it is removed
/// after. So damage has to be noticed before.
pub fn check_files(index: &Index) -> Result<()> {
    let directory = index.directory();
    for file in index.load_metas().map_err(index_err)?.list_segment_files() {
        let intact = !directory.exists(&file).map_err(index_err)?
            || directory.validate_checksum(&file).map_err(index_err)?;
        if !intact {
            let file = file.display();
            return Err(Error::Index(format!("a split to merge is damaged: checksum of {file}")));
        }
    }
    Ok(())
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
