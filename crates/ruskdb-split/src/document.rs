//! JSON documents to what is indexed of them.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use ruskdb_common::{
    Dynamic, Error, FieldMapping, FieldType, IndexConfig, Kind, METADATA, Mapping, Problem, Result, java_text,
};
use serde_json::{Map, Value};
use tantivy::{DateTime, TantivyDocument};

use crate::infer::{Inference, not_allowed};
use crate::mapper::{DocMapper, MappedField};
use crate::values::Scalar;

/// Fields that a document has and its mapping lacks, as they would be added.
pub type NewFields = BTreeMap<String, FieldMapping>;

/// A document ready to be indexed.
pub struct Built {
    pub doc: TantivyDocument,
    /// Its time in microseconds, if the index has a timestamp field and the
    /// document a value for it.
    pub timestamp: Option<i64>,
    /// What has to be added to the mapping first. The document is then to be
    /// built again: as it is, it lacks these.
    pub missing: NewFields,
}

/// The mapped names, by their parts.
pub(crate) struct Tree {
    root: Node,
    inference: Option<Inference>,
    /// Whether fields of documents are held against the mapping the way
    /// Elasticsearch does. An older index takes what it always took.
    exact: bool,
    /// Objects that the lists of a document may hold.
    max_listed_objects: u64,
}

#[derive(Default)]
struct Node {
    children: HashMap<String, Node>,
    /// The fields that index the values found here.
    fields: Vec<usize>,
    /// Paths of the fields that get a copy of the values.
    copy_to: Vec<String>,
    /// Whether it is a field, though maybe one nothing is indexed of.
    leaf: bool,
    /// What becomes of keys that are not among `children`.
    dynamic: Dynamic,
    disabled: bool,
}

impl Node {
    fn at(&mut self, path: &str) -> &mut Node {
        path.split('.').fold(self, |node, part| {
            let dynamic = node.dynamic;
            node.children.entry(part.to_string()).or_insert_with(|| Node { dynamic, ..Node::default() })
        })
    }

    fn find(&self, path: &str) -> Option<&Node> {
        path.split('.').try_fold(self, |node, part| node.children.get(part))
    }

    /// Takes over what the mapping says about objects and copies.
    fn describe(&mut self, name: &str, mapping: &FieldMapping) -> Result<()> {
        if matches!(mapping.kind, Kind::Nested | Kind::Passthrough) {
            let kind = mapping.kind.name();
            return Err(Error::invalid(format!("field [{name}]: type [{kind}] is not supported yet")));
        }
        if !mapping.flag("subobjects", true) || mapping.text("subobjects").is_some() {
            return Err(Error::invalid(format!("field [{name}]: [subobjects] is not supported yet")));
        }
        let node = self.at(name);
        node.leaf = !mapping.kind.is_object();
        node.disabled = !mapping.flag("enabled", true);
        if let Some(dynamic) = mapping.dynamic() {
            node.dynamic = dynamic;
        }
        let targets = mapping.options.get("copy_to").and_then(Value::as_array);
        node.copy_to = targets.into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)).collect();
        // Parents first, so that children inherit from them.
        for (name, field) in &mapping.properties {
            node.describe(name, field)?;
        }
        Ok(())
    }
}

/// What is known so far of the document being read.
struct Draft<'a> {
    id: &'a str,
    doc: TantivyDocument,
    timestamp: Option<i64>,
    /// How many values each field has got.
    counts: Vec<u32>,
    ignored: BTreeSet<Cow<'a, str>>,
    missing: NewFields,
    /// Objects seen in lists.
    listed_objects: u64,
}

/// The objects in a list and in lists within it, and `everywhere` in what
/// those hold.
fn listed(items: &[Value], everywhere: bool) -> u64 {
    fn inside(value: &Value) -> u64 {
        match value {
            Value::Array(items) => listed(items, true),
            Value::Object(object) => object.values().map(inside).sum(),
            _ => 0,
        }
    }
    let count = |item: &Value| match item {
        Value::Object(_) => 1 + if everywhere { inside(item) } else { 0 },
        Value::Array(items) => listed(items, everywhere),
        _ => 0,
    };
    items.iter().map(count).sum()
}

impl Tree {
    pub fn new(config: &IndexConfig, fields: &[MappedField]) -> Result<Self> {
        let Mapping { properties, options } = &config.mapping;
        if options.get("subobjects").is_some_and(|v| v != &Value::Bool(true)) {
            return Err(Error::invalid("[subobjects] is not supported yet"));
        }
        let mut root = Node {
            dynamic: config.dynamic(),
            disabled: !config.mapping.flag("enabled", true),
            ..Node::default()
        };
        for (name, field) in properties {
            root.describe(name, field)?;
        }
        let owners = fields.iter().enumerate().filter(|(_, field)| field.stored_as == field.name);
        for (number, field) in owners {
            root.at(&field.source).fields.push(number);
        }
        let exact = config.can_grow();
        let inference = exact.then(|| Inference::new(config)).transpose()?;
        Ok(Self { root, inference, exact, max_listed_objects: config.max_listed_objects() })
    }
}

/// An error of a document, with what is behind it.
fn refused(reason: String, why: String) -> Error {
    let cause = Problem::bad("illegal_argument_exception", why);
    Problem::bad("document_parsing_exception", reason).because(cause).into()
}

impl DocMapper {
    /// Builds a document. `raw` is the JSON text `value` was parsed from; it
    /// is stored as `_source`.
    pub fn build(&self, id: &str, raw: &str, value: &Value) -> Result<Built> {
        self.build_tracking(id, raw, value, &mut BTreeSet::new())
    }

    /// Like [`build`](Self::build), and also records in `multi_valued` the
    /// name of every field this document gives more than one value. A split
    /// that knows which fields are single-valued can count term matches
    /// from the term dictionary alone.
    pub fn build_tracking(
        &self,
        id: &str,
        raw: &str,
        value: &Value,
        multi_valued: &mut BTreeSet<String>,
    ) -> Result<Built> {
        let mut draft = self.read(id, value)?;
        draft.doc.add_text(self.id_field(), id);
        draft.doc.add_text(self.source_field(), raw);
        for (field, count) in self.fields.iter().zip(&draft.counts) {
            if *count > 1 && !multi_valued.contains(&field.name) {
                multi_valued.insert(field.name.clone());
            }
            if let (Some(system), false, true, true) =
                (self.system_fields(), field.fast, field.indexed, *count > 0)
            {
                draft.doc.add_text(system.field_names, &field.name);
            }
        }
        if let Some(system) = self.system_fields() {
            for name in &draft.ignored {
                draft.doc.add_text(system.ignored, name.as_ref());
            }
        }
        Ok(Built { doc: draft.doc, timestamp: draft.timestamp, missing: draft.missing })
    }

    /// What has to be added to the mapping before a document with these
    /// fields can be indexed. Nothing, if there is anything wrong with it:
    /// that is for [`build`](Self::build) to say.
    pub fn missing(&self, value: &Value) -> NewFields {
        self.read("", value).map(|draft| draft.missing).unwrap_or_default()
    }

    fn read<'a>(&'a self, id: &'a str, value: &Value) -> Result<Draft<'a>> {
        let Value::Object(object) = value else {
            let reason = "Malformed content, must start with an object";
            return Err(Problem::bad("document_parsing_exception", reason).into());
        };
        let mut draft = Draft {
            id,
            doc: TantivyDocument::new(),
            timestamp: None,
            counts: vec![0; self.fields.len()],
            ignored: BTreeSet::new(),
            missing: NewFields::new(),
            listed_objects: 0,
        };
        if self.tree.exact
            && let Some(name) = object.keys().find(|key| METADATA.contains(&key.as_str()))
        {
            let reason = format!(
                "Field [{name}] is a metadata field and cannot be added inside a document. Use the index API \
                 request parameters."
            );
            return Err(Problem::bad("document_parsing_exception", reason).into());
        }
        if !self.tree.root.disabled {
            self.object(&self.tree.root, &mut String::new(), object, &mut draft)?;
        }
        Ok(draft)
    }

    fn object<'a>(
        &'a self,
        node: &'a Node,
        path: &mut String,
        object: &Map<String, Value>,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        for (key, value) in object {
            if self.tree.exact && key.split('.').any(|part| part.trim().is_empty()) {
                let why = match key.is_empty() {
                    true => "field name cannot be an empty string".to_string(),
                    false => format!("field name cannot contain only whitespace: ['{key}']"),
                };
                return Err(refused(format!("failed to parse: {why}"), why));
            }
            self.entry(node, path, key, value, draft)?;
        }
        Ok(())
    }

    /// The value of `key`, which may name a field further down.
    fn entry<'a>(
        &'a self,
        node: &'a Node,
        path: &mut String,
        key: &str,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        let (name, rest) = key.split_once('.').map_or((key, None), |(name, rest)| (name, Some(rest)));
        let Some(child) = node.children.get(name) else {
            return self.unmapped(node.dynamic, path, key, value, draft);
        };
        if child.disabled {
            return match value {
                Value::Array(items) => self.count_listed(listed(items, false), draft),
                _ => Ok(()),
            };
        }
        let outer = path.len();
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(name);
        let done = match rest {
            Some(rest) if child.children.is_empty() && child.leaf => {
                self.wrong_shape(child, rest, value, draft)
            }
            Some(rest) => self.entry(child, path, rest, value, draft),
            None => self.found(child, path, value, draft),
        };
        path.truncate(outer);
        done
    }

    /// A value for the field or object at `path`.
    fn found<'a>(
        &'a self,
        node: &'a Node,
        path: &mut String,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.count_listed(item.is_object().into(), draft)?;
                    self.found(node, path, item, draft)?;
                }
                Ok(())
            }
            Value::Object(object) if !node.leaf || !node.children.is_empty() => {
                self.object(node, path, object, draft)
            }
            _ if node.leaf => {
                for number in &node.fields {
                    self.add(*number, value, draft)?;
                }
                if !value.is_null() {
                    for target in &node.copy_to {
                        self.copy(target, value, draft)?;
                    }
                }
                Ok(())
            }
            Value::Null => Ok(()),
            _ if self.tree.exact => {
                let reason = format!(
                    "object mapping for [{path}] tried to parse field [{path}] as object, but found a concrete \
                     value"
                );
                Err(Problem::bad("document_parsing_exception", reason).into())
            }
            _ => Ok(()),
        }
    }

    /// Adds to the number of objects in lists, of which a document may only
    /// have so many.
    fn count_listed(&self, more: u64, draft: &mut Draft<'_>) -> Result<()> {
        draft.listed_objects += more;
        let limit = self.tree.max_listed_objects;
        if draft.listed_objects <= limit {
            return Ok(());
        }
        let reason = format!(
            "The total number of objects across all arrays in the document has exceeded the allowed limit of \
             [{limit}]. This limit can be set by changing the [index.mapping.array_objects.limit] index level \
             setting."
        );
        Err(Problem::bad("document_parsing_exception", reason).into())
    }

    /// `a.b` where `a` is a field that holds values.
    fn wrong_shape<'a>(
        &'a self,
        node: &'a Node,
        rest: &str,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        if !self.tree.exact {
            return Ok(());
        }
        let object = Value::Object(Map::from_iter([(rest.to_string(), value.clone())]));
        node.fields.iter().try_for_each(|number| self.add(*number, &object, draft))
    }

    fn copy<'a>(&'a self, target: &str, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        match self.tree.root.find(target) {
            Some(node) => node.fields.iter().try_for_each(|number| self.add(*number, value, draft)),
            None => self.unmapped(self.tree.root.dynamic, "", target, value, draft),
        }
    }

    /// A key the mapping does not have, in the object at `parent`.
    fn unmapped(
        &self,
        dynamic: Dynamic,
        parent: &str,
        key: &str,
        value: &Value,
        draft: &mut Draft<'_>,
    ) -> Result<()> {
        match (dynamic, &self.tree.inference) {
            (Dynamic::Strict, _) => {
                let name = key.split('.').next().unwrap_or(key);
                Err(not_allowed(parent, name).into())
            }
            (Dynamic::True, Some(inference)) => {
                if self.tree.max_listed_objects != u64::MAX {
                    let value = std::slice::from_ref(value);
                    self.count_listed(listed(value, true) - u64::from(value[0].is_object()), draft)?;
                }
                let mut fields = &mut draft.missing;
                for part in parent.split('.').filter(|part| !part.is_empty()) {
                    let object =
                        fields.entry(part.to_string()).or_insert_with(|| FieldMapping::new(Kind::Object));
                    fields = &mut object.properties;
                }
                let ignored = &mut draft.ignored;
                inference.add(fields, parent, key, value, dynamic, &mut |path| {
                    ignored.insert(path.into());
                })
            }
            (Dynamic::Runtime, _) => Err(Error::invalid("[dynamic: runtime] is not supported yet")),
            _ => Ok(()),
        }
    }

    /// Adds one value to one field.
    fn add<'a>(&'a self, number: usize, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        let mapped = &self.fields[number];
        let value = match (value, &mapped.null_value) {
            (Value::Null, None) => return Ok(()),
            (Value::Null, Some(instead)) => instead,
            _ => value,
        };
        let field = mapped.field;
        let words;
        let text = match (mapped.field_type, value) {
            (FieldType::Text | FieldType::Keyword, Value::String(text)) => Some(text.as_str()),
            (FieldType::Text | FieldType::Keyword, Value::Number(_) | Value::Bool(_)) => {
                words = value.to_string();
                Some(words.as_str())
            }
            _ => None,
        };
        if let Some(text) = text {
            // Counted the way Java does.
            if mapped.ignore_above.is_some_and(|max| text.len() > max && text.encode_utf16().count() > max) {
                draft.ignored.insert(Cow::Borrowed(&mapped.name));
                return Ok(());
            }
            match &mapped.normalizer {
                Some(normalizer) => draft.doc.add_text(field, normalizer.normalize(text)),
                None => draft.doc.add_text(field, text),
            }
            draft.counts[number] += 1;
            return Ok(());
        }
        let scalar = match mapped.reading.read(value) {
            Ok(Some(scalar)) => scalar,
            Ok(None) => return Ok(()),
            Err(_) if mapped.ignore_malformed => {
                draft.ignored.insert(Cow::Borrowed(&mapped.name));
                return Ok(());
            }
            Err(why) => {
                let (kind, id) = (mapped.kind.name(), draft.id);
                let reason = format!(
                    "failed to parse field [{}] of type [{kind}] in document with id '{id}'. Preview of field's \
                     value: '{}'",
                    mapped.name,
                    java_text(value)
                );
                return Err(refused(reason, why));
            }
        };
        match scalar {
            Scalar::Text(text) => draft.doc.add_text(field, text),
            Scalar::Long(n) => draft.doc.add_i64(field, n),
            Scalar::UnsignedLong(n) => draft.doc.add_u64(field, n),
            Scalar::Double(n) => draft.doc.add_f64(field, n),
            Scalar::Boolean(b) => draft.doc.add_bool(field, b),
            Scalar::Ip(ip) => draft.doc.add_ip_addr(field, ip),
            Scalar::Date(nanos) => {
                draft.doc.add_date(field, DateTime::from_timestamp_nanos(nanos));
                if Some(field) == self.timestamp {
                    draft.timestamp = Some(nanos.div_euclid(1000));
                }
            }
        }
        draft.counts[number] += 1;
        Ok(())
    }
}
