//! Vectors that the source of a document lacks.
//!
//! A mapping may say that `_source` is kept without some of the fields, and
//! vectors are what this is mostly said of, as they are most of a document.
//! Unlike other fields they are not lost by that. The numbers are in the
//! index, so whoever reads a document to write it again, or asks for its
//! vectors, is given them from there. The weights of a sparse vector are in
//! the index as well, but by token and not by document: they are held apart
//! from the source instead.
//!
//! Those of nested objects stay in the source, whatever the mapping says.
//! Which object of a list lacks one could not be told from what is left.
//!
//! An index that is set up to return its source as it was written leaves out
//! what it is told to, for good.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, IndexConfig, KeptSource, Kind, Result, SourceFilter};
use ruskdb_vector::Numbers;
use serde_json::value::RawValue;

use crate::{DocMapper, FeatureField, Level, VectorField};

/// Says whether what is returned as the source lacks vectors, unless they are
/// asked for.
pub(crate) const LEAVES_OUT: &str = "mapping.exclude_source_vectors";

/// Whether an index returns the source of its documents with all vectors in
/// it, as it was written.
pub fn returns_as_written(config: &IndexConfig) -> bool {
    config.settings.contains_key(LEAVES_OUT) && !config.is_set(LEAVES_OUT)
}

/// A field whose vectors, or parts of them, are not in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub name: Arc<str>,
    pub is_sparse: bool,
}

/// The fields of vectors that an index does not keep in the source, although
/// it is to return them.
pub(crate) fn left_out(
    config: &IndexConfig,
    source: &KeptSource,
    vectors: &[VectorField],
    features: &[FeatureField],
) -> Vec<LeftOut> {
    let KeptSource::Part(filter) = source else { return Vec::new() };
    if returns_as_written(config) {
        return Vec::new();
    }
    // A sub-field has no value of its own.
    let sparse = features
        .iter()
        .filter(|field| field.options.kind == Kind::SparseVector && field.source == *field.name);
    let sparse = sparse.map(|field| LeftOut { name: field.name.clone(), is_sparse: true });
    let dense = vectors.iter().map(|field| LeftOut { name: field.name.clone(), is_sparse: false });
    dense.chain(sparse).filter(|field| !filter.keeps_whole(&field.name)).collect()
}

/// The fields of vectors that nested objects have.
pub(crate) fn vectors_in_objects(levels: &[Level]) -> impl Iterator<Item = String> {
    levels.iter().flat_map(|level| {
        let sparse = level.mapper.features.iter().filter(|field| field.options.kind == Kind::SparseVector);
        let dense = level.mapper.vectors.iter().map(|field| &field.name);
        dense.chain(sparse.map(|field| &field.name)).map(|name| name.to_string())
    })
}

/// What is kept of a document with the `left_out` fields in it all the same.
pub(crate) fn with_vectors(source: &KeptSource, left_out: &[LeftOut]) -> Option<SourceFilter> {
    match source {
        KeptSource::Part(filter) if !left_out.is_empty() => {
            let always = left_out.iter().map(|field| field.name.to_string()).collect();
            Some(SourceFilter { always, ..filter.clone() })
        }
        _ => None,
    }
}

impl DocMapper {
    /// The fields of vectors that the source lacks.
    pub fn left_out(&self) -> &[LeftOut] {
        &self.left_out
    }

    /// `source` with the vectors that the document has in `fields`. Those of
    /// a dense field are read by `vector`, and `apart` is what is
    /// [held apart](Self::held_apart) from the source.
    pub fn put_back<'a>(
        &self,
        source: &'a str,
        apart: Option<&str>,
        fields: &[LeftOut],
        mut vector: impl FnMut(&str) -> Result<Option<Numbers>>,
    ) -> Result<Cow<'a, str>> {
        let apart = apart.filter(|_| fields.iter().any(|field| field.is_sparse));
        let apart: BTreeMap<String, Vec<&RawValue>> =
            apart.map_or(Ok(BTreeMap::new()), serde_json::from_str).map_err(Error::internal)?;
        let mut values: Vec<(&str, String)> = Vec::new();
        for LeftOut { name, is_sparse } in fields {
            let value = if *is_sparse {
                apart.get(&**name).and_then(|held| held.first()).map(|held| held.get().to_string())
            } else {
                let text = vector(name)?.map(|numbers| match numbers {
                    Numbers::Floats(floats) => serde_json::to_string(&floats),
                    Numbers::Bytes(bytes) => serde_json::to_string(&bytes),
                });
                text.transpose().map_err(Error::internal)?
            };
            values.extend(value.map(|value| (&**name, value)));
        }
        if values.is_empty() {
            return Ok(source.into());
        }
        let more: usize = values.iter().map(|(path, value)| path.len() + value.len() + 4).sum();
        let mut out = String::with_capacity(source.len() + more);
        put_in(source, values.iter().map(|(path, value)| (*path, value.as_str())).collect(), &mut out)?;
        Ok(out.into())
    }

    /// What an update finds of a document that has only just been written:
    /// what is kept of it, and its vectors.
    pub fn keep_for_update<'a>(&self, raw: Cow<'a, str>) -> Result<Option<Cow<'a, str>>> {
        match &self.with_vectors {
            Some(filter) => Ok(Some(String::from(Box::<str>::from(filter.apply_to_text(&raw)?)).into())),
            None => self.keep(raw, None),
        }
    }
}

/// Whether a value is an object or a list that has one.
fn has_object(raw: &str) -> bool {
    match raw.as_bytes().first() {
        Some(b'{') => true,
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(raw).unwrap_or_default();
            items.iter().any(|item| has_object(item.get()))
        }
        _ => false,
    }
}

/// Writes an object with more values in it, each given with its path from
/// here. A value goes into the innermost object on its path that is there,
/// under what is left of the path. Of a list it is the first object.
fn put_in(raw: &str, values: Vec<(&str, &str)>, out: &mut String) -> Result<()> {
    if raw.starts_with('[') {
        let items: Vec<&RawValue> = serde_json::from_str(raw).map_err(Error::internal)?;
        let first = items.iter().position(|item| has_object(item.get()));
        let mut values = Some(values);
        out.push('[');
        for (at, item) in items.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            match values.take_if(|_| first == Some(at)) {
                Some(values) => put_in(item.get(), values, out)?,
                None => out.push_str(item.get()),
            }
        }
        out.push(']');
        return Ok(());
    }
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw).map_err(Error::internal)?;
    // Many vectors may go into one long list, which is looked into once.
    let mut known: BTreeMap<&str, bool> = BTreeMap::new();
    let mut opens = |name| {
        *known.entry(name).or_insert_with(|| fields.get(name).is_some_and(|raw| has_object(raw.get())))
    };
    let mut inside: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    let mut here: BTreeMap<&str, &str> = BTreeMap::new();
    for (path, value) in values {
        match path.match_indices('.').map(|(dot, _)| dot).find(|dot| opens(&path[..*dot])) {
            Some(dot) => inside.entry(&path[..dot]).or_default().push((&path[dot + 1..], value)),
            None => drop(here.insert(path, value)),
        }
    }
    let mut is_first = true;
    let mut begin = |name: &str, out: &mut String| -> Result<()> {
        out.push(if std::mem::take(&mut is_first) { '{' } else { ',' });
        out.push_str(&serde_json::to_string(name).map_err(Error::internal)?);
        out.push(':');
        Ok(())
    };
    for (name, value) in fields.iter().filter(|(name, _)| !here.contains_key(name.as_str())) {
        begin(name, out)?;
        match inside.remove(name.as_str()) {
            Some(values) => put_in(value.get(), values, out)?,
            None => out.push_str(value.get()),
        }
    }
    for (path, value) in here {
        begin(path, out)?;
        out.push_str(value);
    }
    if is_first {
        out.push('{');
    }
    out.push('}');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_go_into_the_innermost_object_there_is() {
        for (source, path, expected) in [
            (r#"{"n":1.10}"#, "v", r#"{"n":1.10,"v":[1]}"#),
            ("{}", "o.v", r#"{"o.v":[1]}"#),
            (r#"{"o":{"t":1}}"#, "o.v", r#"{"o":{"t":1,"v":[1]}}"#),
            (r#"{"o":{}}"#, "o.p.v", r#"{"o":{"p.v":[1]}}"#),
            (r#"{"o.p":{"t":1}}"#, "o.p.v", r#"{"o.p":{"t":1,"v":[1]}}"#),
            (r#"{"o":[7,{"t":1},{"t":2}]}"#, "o.v", r#"{"o":[7,{"t":1,"v":[1]},{"t":2}]}"#),
            (r#"{"o":[[{"t":1}]]}"#, "o.v", r#"{"o":[[{"t":1,"v":[1]}]]}"#),
            (r#"{"o":[]}"#, "o.v", r#"{"o":[],"o.v":[1]}"#),
            (r#"{"o":null}"#, "o.v", r#"{"o":null,"o.v":[1]}"#),
            // A part of it was there.
            (r#"{"o":{"v":{"a":1}},"z":0}"#, "o.v", r#"{"o":{"v":[1]},"z":0}"#),
        ] {
            let mut out = String::new();
            put_in(source, vec![(path, "[1]")], &mut out).unwrap();
            assert_eq!(out, expected, "{source}");
        }
        let mut out = String::new();
        let values = vec![("o.v", "1"), ("a", "2"), ("o.p.v", "3"), ("o.w", "4")];
        put_in(r#"{"o":{"p":{}}}"#, values, &mut out).unwrap();
        assert_eq!(out, r#"{"o":{"p":{"v":3},"v":1,"w":4},"a":2}"#);
    }
}
