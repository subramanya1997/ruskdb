//! The parts of a stored document, parsed no further than they are needed.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};

use ruskdb_common::Kind;
use ruskdb_geo::points_in;
use ruskdb_split::MappedField;
use serde_json::Value;
use serde_json::value::RawValue;

/// What is stored of a document.
pub(crate) struct Held<'a> {
    /// Without any field if the source is not kept.
    pub source: Document<'a>,
    /// Values the source may not have.
    apart: Document<'a>,
    /// Values that scripts have made, by the names of the fields.
    made: HashMap<String, Vec<Value>>,
}

impl<'a> Held<'a> {
    pub fn new(source: Option<&'a str>, apart: Option<&'a str>) -> Self {
        let read = |raw: Option<&'a str>| Document::new(raw.unwrap_or("{}"));
        Self { source: read(source), apart: read(apart), made: HashMap::new() }
    }

    /// What is held apart under this name.
    pub fn apart(&self, name: &str) -> Vec<&Value> {
        self.apart.values(name)
    }

    /// With the values of some fields by their names.
    pub fn with(self, made: HashMap<String, Vec<Value>>) -> Self {
        Self { made, ..self }
    }

    /// The values of a field that are not in the source, if there are any.
    pub fn stored(&self, field: &MappedField) -> Option<Vec<&Value>> {
        if let Some(made) = self.made.get(&field.name) {
            return Some(made.iter().collect());
        }
        let there = field.stored && self.apart.fields.contains_key(&field.stored_as);
        there.then(|| self.apart.given(field, &field.stored_as))
    }
}

/// A document by its top-level fields. A product is mostly long text that
/// is searched but not shown, and parsing it all costs more than finding it.
pub(crate) struct Document<'a> {
    pub fields: BTreeMap<String, &'a RawValue>,
    /// The values looked into so far. Most hits are shown as they are.
    parsed: OnceCell<BTreeMap<String, OnceCell<Value>>>,
}

impl<'a> Document<'a> {
    pub fn new(raw: &'a str) -> Self {
        Self { fields: serde_json::from_str(raw).unwrap_or_default(), parsed: OnceCell::new() }
    }

    fn parsed(&self) -> &BTreeMap<String, OnceCell<Value>> {
        self.parsed.get_or_init(|| self.fields.keys().map(|key| (key.clone(), OnceCell::new())).collect())
    }

    pub fn top(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.parsed().keys().map(|key| (key.as_str(), self.value(key)))
    }

    fn value(&self, key: &str) -> &Value {
        static NULL: Value = Value::Null;
        match (self.parsed().get(key), self.fields.get(key)) {
            (Some(cell), Some(raw)) => {
                cell.get_or_init(|| serde_json::from_str(raw.get()).unwrap_or_default())
            }
            _ => &NULL,
        }
    }

    /// Every value at `path`, those in lists one by one.
    pub fn values(&self, path: &str) -> Vec<&Value> {
        self.at(path).into_iter().flat_map(leaves).collect()
    }

    /// The same as `field` takes them: a point may be a list.
    pub fn given(&self, field: &MappedField, path: &str) -> Vec<&Value> {
        match field.kind {
            Kind::GeoPoint | Kind::Point => self.at(path).into_iter().flat_map(points_in).flatten().collect(),
            _ => self.values(path),
        }
    }

    /// What is at `path`, in each of the objects of a list.
    fn at(&self, path: &str) -> Vec<&Value> {
        let mut out = Vec::new();
        if self.fields.contains_key(path) {
            out.push(self.value(path));
        }
        for (at, _) in path.match_indices('.') {
            if self.fields.contains_key(&path[..at]) {
                collect(self.value(&path[..at]), &path[at + 1..], &mut out);
            }
        }
        out
    }
}

/// All that stands at a path like `a.b` of a source, in whatever arrays it is.
pub(crate) fn values_at<'v>(source: &'v Value, path: &str) -> Vec<&'v Value> {
    let mut found = Vec::new();
    collect(source, path, &mut found);
    found.into_iter().flat_map(leaves).collect()
}

fn leaves(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().flat_map(leaves).collect(),
        value => vec![value],
    }
}

fn collect<'v>(value: &'v Value, path: &str, out: &mut Vec<&'v Value>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect(item, path, out)),
        Value::Object(object) => {
            if let Some(value) = object.get(path) {
                out.push(value);
            }
            for (at, _) in path.match_indices('.') {
                if let Some(value) = object.get(&path[..at]) {
                    collect(value, &path[at + 1..], out);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_by_path() {
        let raw = r#"{"a":{"b":[1,[2]],"c.d":3},"a.b":4,"l":[{"x":5},{"x":[6]},7],"n":null}"#;
        let document = Document::new(raw);
        let at = |path: &str| serde_json::to_string(&document.values(path)).unwrap();
        assert_eq!(at("a.b"), "[4,1,2]");
        assert_eq!(at("a.c.d"), "[3]");
        assert_eq!(at("l.x"), "[5,6]");
        assert_eq!(at("n"), "[null]");
        assert_eq!(at("zz.a"), "[]");
        assert_eq!(at("a"), r#"[{"b":[1,[2]],"c.d":3}]"#);
    }
}
