//! JSON documents to what is indexed of them.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ruskdb_common::{
    DOC_COUNT, Dynamic, Error, FieldMapping, FieldType, IndexConfig, KeptSource, Kind, METADATA, Mapping,
    NewFields, Problem, Result, TIMESTAMP, java_text, only_a_name, token,
};
use ruskdb_geo::{Budget, Geometry, NOT_NUMBERS, Point, geohash, points_in};
use serde_json::{Map, Value};
use tantivy::schema::{Field, Value as _};
use tantivy::tokenizer::PreTokenizedString;
use tantivy::{DateTime, TantivyDocument};

use crate::constant::{self, ConstantField};
use crate::features::{self, FeatureField};
use crate::flattened::{Found, Keyed, MOST_WITH_KEYS, each_value};
use crate::infer::{Inference, full_name, not_allowed};
use crate::mapper::{DocMapper, Inspected, MappedField, without_words};
use crate::ranges::ip_at;
use crate::scripted::{Made, Tally};
use crate::series::{Dimensions, Identity};
use crate::shapes;
use crate::synthetic::{Form, Keep, forms};
use crate::values::Scalar;
use crate::vectors::{self, DocVector, Taken, VectorField};
use crate::written::Written;

/// A document ready to be indexed.
pub struct Built {
    pub doc: TantivyDocument,
    /// What it has in fields of vectors.
    pub vectors: Vec<DocVector>,
    /// Its first and its last time in microseconds, if the index has a
    /// timestamp field and the document values for it.
    pub times: Option<(i64, i64)>,
    /// What has to be added to the mapping first. The document is then to be
    /// built again: as it is, it lacks these.
    pub missing: NewFields,
    /// What it is known by, if that follows from what it says.
    pub identity: Option<Identity>,
}

/// The mapped names, by their parts.
pub(crate) struct Tree {
    pub(crate) root: Node,
    inference: Option<Inference>,
    /// Whether fields of documents are held against the mapping the way
    /// Elasticsearch does. An older index takes what it always took.
    exact: bool,
    /// Objects that the lists of a document may hold.
    max_listed_objects: u64,
}

#[derive(Default)]
pub(crate) struct Node {
    pub(crate) children: HashMap<String, Node>,
    /// The fields that index the values found here.
    fields: Vec<usize>,
    /// The field of vectors it is.
    vector: Option<usize>,
    /// The fields of one value for all documents that the values found here
    /// are for.
    constants: Vec<usize>,
    /// The fields that take its values for features.
    features: Vec<usize>,
    /// Paths of the fields that get a copy of the values.
    copy_to: Vec<String>,
    /// Whether it is a field, though maybe one nothing is indexed of.
    pub(crate) leaf: bool,
    /// Whether it only is another name for a field, which takes no values.
    alias: bool,
    /// Whether new fields in it tell time series apart.
    dimensions: bool,
    /// Whether that field takes objects. Its `children` are the keys that
    /// have fields of their own.
    pub(crate) flat: bool,
    /// Whether that field has points, one of which can be a list.
    pub(crate) point: bool,
    /// Whether that field has shapes.
    shape: bool,
    /// Whether that field takes no lists of several, as positions of a series.
    single: bool,
    /// Whether one of its values can be an object.
    pub(crate) takes_objects: bool,
    /// How long the path of the object is that it lies in, if the names of
    /// that object's fields have dots. Such a field can be a leaf and have
    /// `children` as well.
    pub(crate) dotted: Option<usize>,
    /// What becomes of keys that are not among `children`.
    dynamic: Dynamic,
    pub(crate) disabled: bool,
    /// How its values are written in a synthetic source.
    pub(crate) form: Form,
    pub(crate) keep: Keep,
}

impl Node {
    fn at(&mut self, path: &str) -> &mut Node {
        path.split('.').fold(self, |node, part| {
            let (dynamic, dotted, dimensions) = (node.dynamic, node.dotted, node.dimensions);
            let new = || Node { dynamic, dotted, dimensions, ..Node::default() };
            node.children.entry(part.to_string()).or_insert_with(new)
        })
    }

    /// The numbers of the field that has the values, and of its sub-fields.
    pub(crate) fn fields(&self) -> impl Iterator<Item = usize> {
        self.fields.iter().copied()
    }

    pub(crate) fn find(&self, path: &str) -> Option<&Node> {
        path.split('.').try_fold(self, |node, part| node.children.get(part))
    }

    /// Whether an object found here is one of fields, not a value.
    pub(crate) fn holds_fields(&self) -> bool {
        !self.leaf || (if self.dotted.is_some() { !self.takes_objects } else { !self.children.is_empty() })
    }

    /// Takes over what the mapping says about objects and copies.
    /// `keep` holds where the mapping says nothing about it, and `before` is
    /// how long the path of this object is.
    fn describe(&mut self, name: &str, mapping: &FieldMapping, keep: Keep, before: usize) -> Result<()> {
        if mapping.kind == Kind::Nested {
            return Err(Error::invalid(format!("field [{name}]: type [nested] is not supported yet")));
        }
        let node = self.at(name);
        node.leaf = !mapping.kind.is_object();
        node.alias = mapping.is_alias();
        node.dimensions = mapping.has_dimensions();
        node.flat = mapping.kind == Kind::Flattened;
        node.point = matches!(mapping.kind, Kind::GeoPoint | Kind::Point);
        node.shape = matches!(mapping.kind, Kind::GeoShape | Kind::Shape);
        node.single = node.point && mapping.text("time_series_metric").is_some();
        node.takes_objects = node.flat || node.point || node.shape || mapping.kind.ends().is_some();
        let length = before + usize::from(before > 0) + name.len();
        if mapping.is_dotted() {
            node.dotted = Some(length);
        }
        node.disabled = !mapping.flag("enabled", true);
        if let Some(dynamic) = mapping.dynamic() {
            node.dynamic = dynamic;
        }
        node.keep = mapping.text("synthetic_source_keep").and_then(Keep::parse).unwrap_or(keep);
        let targets = mapping.options.get("copy_to").and_then(Value::as_array);
        node.copy_to = targets.into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)).collect();
        // Parents first, so that children inherit from them.
        for (name, field) in &mapping.properties {
            node.describe(name, field, keep, length)?;
        }
        Ok(())
    }
}

/// What is known so far of the document being read.
struct Draft<'a> {
    id: &'a str,
    written: Written<'a>,
    doc: TantivyDocument,
    times: Option<(i64, i64)>,
    /// How many values each field has got.
    counts: Vec<u32>,
    /// The words of keyword fields with several, so that each comes once.
    words: HashSet<(Field, Box<str>)>,
    /// The fields with words among those that are [inspected](Inspected).
    worded: HashSet<Field>,
    vectors: Vec<DocVector>,
    /// By the number of the field.
    features: Vec<(usize, features::Found)>,
    /// The same for all shapes of a field.
    shapes: Vec<(usize, Vec<Geometry>)>,
    /// What may still be spent on looking for edges that cross each other.
    checks: Budget,
    ignored: BTreeSet<Cow<'a, str>>,
    missing: NewFields,
    /// How many fields `missing` counts for.
    brought: usize,
    /// Objects seen in lists.
    listed_objects: u64,
    /// Values to be held apart from the source, by field.
    apart: Map<String, Value>,
    apart_bytes: usize,
    /// Bytes of the values of flattened fields with their keys.
    keyed_bytes: usize,
    /// For an index of time series: what says which one it belongs to, and
    /// when it was, in nanoseconds.
    dimensions: Dimensions<'a>,
    time: Option<i128>,
}

impl Draft<'_> {
    fn hold_apart(&mut self, field: &str, value: Value) -> Result<()> {
        self.apart_bytes += value.as_str().map_or(size_of::<Value>(), str::len);
        if self.apart_bytes > MOST_APART {
            let most = MOST_APART >> 20;
            let reason = format!("the values of stored fields must not exceed {most} MiB in a document");
            return Err(Problem::bad("document_parsing_exception", reason).into());
        }
        if let Value::Array(values) = self.apart.entry(field).or_insert_with(|| Value::Array(Vec::new())) {
            values.push(value);
        }
        Ok(())
    }

    /// Whether the document has this word in a keyword field already, which
    /// has got so many so far. A second time it would not say anything new,
    /// but make the field seem longer.
    fn repeats(&mut self, field: Field, word: &str, had: u32) -> bool {
        if had == 0 {
            return false;
        }
        if had == 1
            && let Some(first) = self.doc.get_first(field).and_then(|value| value.as_str())
        {
            let first = first.into();
            self.words.insert((field, first));
        }
        !self.words.insert((field, word.into()))
    }

    /// Adds a text by its words.
    fn add_words(&mut self, field: Field, text: &str, inspected: &Inspected) {
        let mut tokens = inspected.analyzer.tokens(text);
        if inspected.once {
            tokens.retain(|token| self.words.insert((field, token.text.as_str().into())));
        }
        if !tokens.is_empty() {
            self.worded.insert(field);
        }
        self.doc.add_pre_tokenized_text(field, PreTokenizedString { text: String::new(), tokens });
    }
}

/// Bytes of the values of a document that are held apart. A long text can be
/// copied to many fields.
const MOST_APART: usize = 100 << 20;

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

/// Refuses a key that no field can have for its name.
pub(crate) fn check_key(key: &str) -> Result<()> {
    if !key.split('.').any(|part| part.trim().is_empty()) {
        return Ok(());
    }
    let why = match key.is_empty() {
        true => "field name cannot be an empty string".to_string(),
        false => format!("field name cannot contain only whitespace: ['{key}']"),
    };
    Err(refused(format!("failed to parse: {why}"), why))
}

/// Does something to the fields of the object at `path`. Objects on the way
/// to it are put there, unless nothing comes of it.
fn within(
    fields: &mut BTreeMap<String, FieldMapping>,
    path: &str,
    add: impl FnOnce(&mut BTreeMap<String, FieldMapping>) -> Result<()>,
) -> Result<()> {
    if path.is_empty() {
        return add(fields);
    }
    let (name, rest) = path.split_once('.').unwrap_or((path, ""));
    let object = fields.entry(name.to_string()).or_insert_with(|| FieldMapping::new(Kind::Object));
    within(&mut object.properties, rest, add)?;
    if object.properties.is_empty() {
        fields.remove(name);
    }
    Ok(())
}

impl Tree {
    pub fn new(
        config: &IndexConfig,
        fields: &[MappedField],
        vectors: &[VectorField],
        constants: &[ConstantField],
        features: &[FeatureField],
    ) -> Result<Self> {
        let Mapping { properties, .. } = &config.mapping;
        let said = |keep: Option<&Value>| Keep::parse(&keep?.as_str()?.to_ascii_lowercase());
        let mut root = Node {
            dynamic: config.dynamic(),
            disabled: !config.mapping.flag("enabled", true),
            dotted: config.mapping.is_dotted().then_some(0),
            keep: said(config.mapping.options.get("synthetic_source_keep")).unwrap_or_default(),
            ..Node::default()
        };
        let keep = config.setting("mapping.synthetic_source_keep");
        let keep = said(keep.as_deref()).unwrap_or_default();
        for (name, field) in properties {
            root.describe(name, field, keep, 0)?;
        }
        for (number, form) in forms(fields) {
            root.at(&fields[number].name).form = form;
        }
        let owners = fields.iter().enumerate().filter(|(_, field)| field.stored_as == field.name);
        for (number, field) in owners {
            root.at(&field.source).fields.push(number);
        }
        for (number, field) in vectors.iter().enumerate() {
            root.at(&field.name).vector = Some(number);
        }
        for (number, field) in constants.iter().enumerate() {
            root.at(&field.source).constants.push(number);
        }
        for (number, field) in features.iter().enumerate() {
            root.at(&field.source).features.push(number);
        }
        let exact = config.can_grow();
        let inference = exact.then(|| Inference::new(config)).transpose()?;
        Ok(Self { root, inference, exact, max_listed_objects: config.max_listed_objects() })
    }
}

/// An error of a document, with what is behind it.
pub(crate) fn refused(reason: String, why: String) -> Error {
    let cause = Problem::bad("illegal_argument_exception", why);
    Problem::bad("document_parsing_exception", reason).because(cause).into()
}

/// How errors speak of a document. One of a time series has no id before all
/// of it is read.
fn document(id: &str) -> String {
    match id {
        "" => "a time series document".into(),
        id => format!("document with id '{id}'"),
    }
}

/// The error of the document `id` with a value that a field cannot have.
pub(crate) fn unreadable(field: &str, kind: Kind, id: &str, value: &Value, why: String) -> Error {
    let reason = format!(
        "failed to parse field [{field}] of type [{}] in {}. Preview of field's value: '{}'",
        kind.name(),
        document(id),
        java_text(value)
    );
    refused(reason, why)
}

/// The error of a document with a point, a vector or an object that is to be
/// copied.
fn not_copied(field: &str, targets: &[String]) -> Error {
    let targets = targets.join(", ");
    let reason = format!(
        "Cannot copy field [{field}] to fields [{targets}]. Copy-to currently only works for value-type \
         fields, not objects."
    );
    Problem::bad("document_parsing_exception", reason).into()
}

/// The error of a document with a mere value where there is an object.
pub(crate) fn not_an_object(path: &str) -> Error {
    let reason = format!(
        "object mapping for [{path}] tried to parse field [{path}] as object, but found a concrete value"
    );
    Problem::bad("document_parsing_exception", reason).into()
}

/// Why there cannot be a value for a field.
pub(crate) const NOT_GIVEN: &str = "Cannot index data directly into a field with a [script] parameter";

/// The error of a document with a mere value for a flattened field.
pub(crate) fn no_object(field: &str, id: &str, value: &Value) -> Error {
    let token = match value {
        Value::String(_) => "VALUE_STRING",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Array(_) => "START_ARRAY",
        _ => "VALUE_NUMBER",
    };
    let why = format!("Failed to parse object: expecting token of type [START_OBJECT] but found [{token}]");
    let cause = Problem::bad("parsing_exception", why);
    let reason = format!(
        "failed to parse field [{field}] of type [flattened] in {}. Preview of field's value: '{}'",
        document(id),
        java_text(value)
    );
    Problem::bad("document_parsing_exception", reason).because(cause).into()
}

/// Whether a text has more than `most` characters, counted the way Java
/// does.
pub(crate) fn is_longer(text: &str, most: usize) -> bool {
    text.len() > most && text.encode_utf16().count() > most
}

/// Bytes a word may have to be indexed whole, as in Lucene.
pub(crate) const MAX_WORD: usize = 32_766;

/// Why a word is too long, the way Elasticsearch tells it.
pub(crate) fn too_long(field: &str, word: &str) -> String {
    let start: Vec<String> = word.bytes().take(30).map(|byte| (byte as i8).to_string()).collect();
    format!(
        "Document contains at least one immense term in field=\"{field}\" (whose UTF8 encoding is longer than \
         the max length {MAX_WORD}), all of which were skipped. Please correct the analyzer to not produce such \
         terms. The prefix of the first immense term is: '[{}]...'",
        start.join(", ")
    )
}

impl DocMapper {
    /// What is kept of a document as its source. `value` is what `raw` was
    /// parsed to, if it has been.
    pub fn keep<'a>(&self, raw: Cow<'a, str>, value: Option<&Value>) -> Result<Option<Cow<'a, str>>> {
        if *self.kept_source() != KeptSource::Synthetic {
            return self.kept_source().apply(raw);
        }
        let parsed;
        let value = match value {
            Some(value) => value,
            None => {
                parsed = serde_json::from_str(&raw).map_err(Error::internal)?;
                &parsed
            }
        };
        Ok(Some(self.synthetic(&raw, value).to_string().into()))
    }

    /// Builds a document. `raw` is the JSON text `value` was parsed from, of
    /// which is stored what the index keeps.
    pub fn build(&self, id: &str, raw: &str, value: &Value) -> Result<Built> {
        self.build_tracking(id, raw, value, &mut Tally::default())
    }

    /// Like [`build`](Self::build), and also records in the `tally` of a
    /// batch the name of every field this document gives more than one value.
    /// A split that knows which fields are single-valued can count term
    /// matches from the term dictionary alone.
    pub fn build_tracking(&self, id: &str, raw: &str, value: &Value, tally: &mut Tally) -> Result<Built> {
        let hash = self.series.as_ref().map(|series| series.hash(raw, value)).transpose()?;
        let mut draft = self.read(if hash.is_some() { "" } else { id }, raw, value)?;
        if let Some(calculated) = &self.calculated {
            for (number, made) in calculated.values(self, id, raw, &mut draft.doc, tally)? {
                self.add_made(number, &made, &mut draft)?;
            }
        }
        for (number, shapes) in std::mem::take(&mut draft.shapes) {
            let field = &self.fields[number];
            let is_there = shapes::add(field, shapes, &mut draft.doc).map_err(|why| {
                let kind = field.kind.name();
                refused(
                    format!("failed to parse field [{}] of type [{kind}] in {}", field.name, document(id)),
                    why,
                )
            })?;
            draft.counts[number] = is_there.into();
        }
        if let Some(number) = self.required_time {
            let times = draft.counts[number];
            if times != 1 {
                let what = if times == 0 { "is missing" } else { "encountered multiple values" };
                let why = format!("data stream timestamp field [{TIMESTAMP}] {what}");
                return Err(refused(format!("failed to parse: {why}"), why));
            }
        }
        let identity = match (&self.series, hash) {
            (Some(series), Some(hash)) => {
                let kind = self.required_time.map_or(Kind::Date, |number| self.fields[number].kind);
                let (time, dimensions) =
                    (draft.time.unwrap_or_default(), std::mem::take(&mut draft.dimensions));
                let parsed = |why: String| refused(format!("failed to parse: {why}"), why);
                series.check_time(time).map_err(parsed)?;
                let own = series.identify(hash, dimensions, time, kind);
                if !id.is_empty() {
                    series.check_id(id, &own.id).map_err(parsed)?;
                }
                draft.doc.add_text(series.series.field, &own.series);
                draft.doc.add_text(series.routing_hash.field, &own.routing_hash);
                Some(own)
            }
            _ => None,
        };
        draft.doc.add_text(self.id_field(), identity.as_ref().map_or(id, |own| &own.id));
        let source = self.keep(raw.into(), Some(value))?;
        for field in self.left_out().iter().filter(|field| field.is_sparse) {
            let found = draft.features.iter().find(|(number, _)| self.features[*number].name == field.name);
            if let Some(vector) = found.and_then(|(_, found)| found.as_object()) {
                draft.apart.insert(field.name.to_string(), vec![Value::Object(vector)].into());
            }
        }
        if !draft.apart.is_empty() {
            draft.doc.add_text(self.source_field(), source.unwrap_or_default());
            draft.doc.add_text(self.source_field(), Value::Object(draft.apart).to_string());
        } else if let Some(source) = source {
            draft.doc.add_text(self.source_field(), source);
        }
        for (field, count) in self.fields.iter().zip(&draft.counts) {
            if *count > 1 && !tally.multi_valued.contains(&field.name) {
                tally.multi_valued.insert(field.name.clone());
            }
            if let (Some(system), true, true) = (self.system_fields(), field.kept, *count > 0) {
                draft.doc.add_text(system.field_names, &field.name);
                if field.inspected.is_some() && !draft.worded.contains(&field.field) {
                    draft.doc.add_text(system.field_names, without_words(&field.name));
                }
            }
        }
        if let Some(system) = self.system_fields() {
            for name in &draft.ignored {
                draft.doc.add_text(system.ignored, name.as_ref());
            }
            for vector in &draft.vectors {
                draft.doc.add_text(system.field_names, &vector.field);
            }
            for (number, _) in draft.features.iter().filter(|(_, found)| found.is_there()) {
                draft.doc.add_text(system.field_names, &self.features[*number].name);
            }
        }
        for (number, found) in draft.features {
            if let Some(text) = found.into_text() {
                draft.doc.add_pre_tokenized_text(self.features[number].field, text);
            }
        }
        Ok(Built {
            doc: draft.doc,
            vectors: draft.vectors,
            times: draft.times,
            missing: draft.missing,
            identity,
        })
    }

    fn read<'a>(&'a self, id: &'a str, raw: &'a str, value: &'a Value) -> Result<Draft<'a>> {
        let Value::Object(object) = value else {
            let reason = "Malformed content, must start with an object";
            return Err(Problem::bad("document_parsing_exception", reason).into());
        };
        let mut draft = Draft {
            id,
            written: Written::new(raw, value),
            doc: TantivyDocument::new(),
            times: None,
            counts: vec![0; self.fields.len()],
            words: HashSet::new(),
            worded: HashSet::new(),
            vectors: Vec::new(),
            features: Vec::new(),
            shapes: Vec::new(),
            checks: Budget(shapes::MOST_CHECKS),
            ignored: BTreeSet::new(),
            missing: NewFields::default(),
            brought: 0,
            listed_objects: 0,
            apart: Map::new(),
            apart_bytes: 0,
            keyed_bytes: 0,
            dimensions: Dimensions::default(),
            time: None,
        };
        if self.tree.exact
            && let Some(name) = object.keys().find(|key| {
                let key = String::as_str(key);
                key != DOC_COUNT && METADATA.contains(&key)
            })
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
            if self.tree.exact {
                check_key(key)?;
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
            return self.unknown(node, path, key, value, draft);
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
            _ if child.alias => Err(only_a_name("write", path)),
            Some(rest) if child.flat => self.flatten(child, path, Some(rest), value, draft),
            Some(rest) if !child.features.is_empty() && child.dotted.is_none() => {
                let object = Value::Object(Map::from_iter([(rest.to_string(), value.clone())]));
                self.found(child, path, &object, draft)
            }
            Some(rest) if child.children.is_empty() && child.leaf && child.dotted.is_none() => {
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
        if let Some(number) = node.vector {
            return self.found_vector(number, node, value, draft);
        }
        if !node.features.is_empty() {
            return self.found_features(node, value, draft);
        }
        match value {
            Value::Array(items)
                if (node.point || node.shape) && !node.copy_to.is_empty() && !items.is_empty() =>
            {
                Err(not_copied(path, &node.copy_to))
            }
            Value::Array(_) if node.point => points_in(value).enumerate().try_for_each(|(at, point)| {
                if node.single && at > 0 {
                    let why = format!("field type for [{path}] does not accept more than single value");
                    return Err(refused(format!("failed to parse: {why}"), why));
                }
                match point {
                    Ok(point) => {
                        self.count_listed(point.is_object().into(), draft)?;
                        self.give_and_copy(node, path, point, draft)
                    }
                    Err(list) => self.refuse_list(node, list, draft),
                }
            }),
            Value::Array(items) => {
                for item in items {
                    self.count_listed(item.is_object().into(), draft)?;
                    self.found(node, path, item, draft)?;
                }
                Ok(())
            }
            Value::Object(_) if node.flat => self.flatten(node, path, None, value, draft),
            Value::Object(object) if node.holds_fields() => self.object(node, path, object, draft),
            _ if node.leaf => self.give_and_copy(node, path, value, draft),
            _ if node.dotted.is_some_and(|before| before < path.len()) => {
                self.unknown(node, path, "", value, draft)
            }
            Value::Null => Ok(()),
            _ if self.tree.exact => Err(not_an_object(path)),
            _ => Ok(()),
        }
    }

    /// Adds one value to the field at `path`, and where that is copied to.
    fn give_and_copy<'a>(
        &'a self,
        node: &'a Node,
        path: &str,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        self.give(node, value, draft)?;
        if value.is_null() {
            return Ok(());
        }
        for target in &node.copy_to {
            if (node.point || node.shape) && !value.is_string() {
                return Err(not_copied(path, &node.copy_to));
            }
            self.copy(target, value, draft)?;
        }
        Ok(())
    }

    /// A list among the values for points that is none.
    fn refuse_list<'a>(&'a self, node: &'a Node, list: &Value, draft: &mut Draft<'a>) -> Result<()> {
        let own = node.fields.iter().map(|number| &self.fields[*number]).find(|field| !field.sub_field);
        let Some(field) = own else { return Ok(()) };
        if !field.ignore_malformed {
            return Err(unreadable(&field.name, field.kind, draft.id, list, NOT_NUMBERS.into()));
        }
        draft.ignored.insert(Cow::Borrowed(&field.name));
        Ok(())
    }

    /// Adds one value to the field that has it and to its sub-fields. Those of
    /// a point get the geohash of what it was read as, if it was, and those of
    /// shapes and places on a flat map nothing.
    fn give<'a>(&'a self, node: &'a Node, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        self.compare(node, value, draft)?;
        if !(node.point || node.shape) || node.fields.len() < 2 {
            return node.fields.iter().try_for_each(|number| self.add(*number, value, draft));
        }
        let mut hash = None;
        for number in node.fields.iter().filter(|number| !self.fields[**number].sub_field) {
            self.add(*number, value, draft)?;
            let is_known = self.fields[*number].field_type == FieldType::Point;
            if is_known && let Ok(Some(Scalar::Point(point))) = self.fields[*number].taken(value) {
                hash = Some(Value::String(geohash(point, usize::MAX)));
            }
        }
        let Some(hash) = hash else { return Ok(()) };
        let mut others = node.fields.iter().filter(|number| self.fields[**number].sub_field);
        others.try_for_each(|number| self.add(*number, &hash, draft))
    }

    /// Compares a value with that of the constant fields it is for. The first
    /// value there is becomes the one of the index.
    fn compare(&self, node: &Node, value: &Value, draft: &mut Draft<'_>) -> Result<()> {
        for number in &node.constants {
            let field = &self.constants[*number];
            if field.is_sub_field() && value.is_null() {
                continue;
            }
            let Some(told) = field.take(draft.id, value)? else { continue };
            let (parent, key) = field.name.rsplit_once('.').unwrap_or(("", &field.name));
            within(&mut draft.missing.properties, parent, |fields| {
                if let Some(first) = fields.get(key) {
                    return constant::take(&field.name, first, draft.id, value).map(drop);
                }
                fields.insert(key.to_string(), told);
                Ok(())
            })?;
        }
        Ok(())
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

    /// Adds an object, or what there is at the key `before`, to the flattened
    /// fields at `path`.
    fn flatten<'a>(
        &'a self,
        node: &'a Node,
        path: &mut String,
        before: Option<&str>,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        node.fields.iter().try_for_each(|number| self.flatten_into(*number, node, path, before, value, draft))
    }

    /// Adds the values in an object to a flattened field, but those of keys
    /// with fields of their own to these.
    fn flatten_into<'a>(
        &'a self,
        number: usize,
        node: &'a Node,
        path: &mut String,
        before: Option<&str>,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        let field = &self.fields[number];
        let (Some(flat), Some(with_keys)) = (field.flat, self.with_keys.get(&field.name)) else {
            return Ok(());
        };
        let (exact, used) = (self.tree.exact, field.indexed || field.fast);
        each_value(Some(node), before, value, flat.depth_limit, &mut |key, found, value| {
            let refuse = |why| Err(unreadable(&field.name, field.kind, draft.id, value, why));
            if let Found::Mapped(inner) = found {
                let outer = path.len();
                path.push('.');
                path.push_str(key);
                let done = self.found(inner, path, value, draft);
                path.truncate(outer);
                return done;
            }
            if let Some(why) = found.refused(&field.name, flat, key) {
                return refuse(why);
            }
            let Some(value) = (if value.is_null() { field.null_value.as_ref() } else { Some(value) }) else {
                return Ok(());
            };
            let Some(word) = draft.written.word(value, exact) else { return Ok(()) };
            if !used || field.ignore_above.is_some_and(|max| is_longer(&word, max)) {
                return Ok(());
            }
            let keyed = Keyed { field: with_keys, key }.word(&word);
            if keyed.len() > MAX_WORD {
                return refuse(too_long(&with_keys.name, &keyed));
            }
            for (field, word) in [(field.field, &word[..]), (with_keys.field, &keyed)] {
                if !draft.repeats(field, word, draft.counts[number]) {
                    draft.doc.add_text(field, word);
                }
            }
            if field.dimension_keys.iter().any(|dimension| dimension == key) {
                draft.dimensions.add_word(format!("{}.{key}", field.name).into(), &word);
            }
            draft.counts[number] += 1;
            draft.keyed_bytes += keyed.len();
            if draft.keyed_bytes > MOST_WITH_KEYS {
                let most = MOST_WITH_KEYS >> 20;
                return refuse(format!(
                    "the values of flattened fields with their keys must not exceed {most} MiB in a document"
                ));
            }
            Ok(())
        })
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
        node.vector.map_or(Ok(()), |number| self.add_vector(number, &object, draft))?;
        self.compare(node, &object, draft)?;
        node.fields.iter().try_for_each(|number| self.add(*number, &object, draft))
    }

    fn copy<'a>(&'a self, target: &str, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        let root = &self.tree.root;
        match root.find(target) {
            Some(Node { alias: true, .. }) => Err(only_a_name("copy", target)),
            Some(Node { vector: Some(number), .. }) => self.add_vector(*number, value, draft),
            Some(node) => {
                self.add_features(node, value, draft)?;
                self.give(node, value, draft)
            }
            None => self.entry(root, &mut String::new(), target, value, draft),
        }
    }

    /// What is at `key`, or at `path` itself if that is empty, where the
    /// mapping has nothing.
    fn unknown(
        &self,
        node: &Node,
        path: &str,
        key: &str,
        value: &Value,
        draft: &mut Draft<'_>,
    ) -> Result<()> {
        let Some(before) = node.dotted else { return self.unmapped(node.dynamic, path, key, value, draft) };
        // The object that it lies in, and the rest of its path.
        let (parent, inside) = path.split_at(before);
        let inside = [inside.trim_start_matches('.'), key];
        let name = inside.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(".");
        let full = if parent.is_empty() { name.clone() } else { format!("{parent}.{name}") };
        let is_sub_field = self.number(&full).is_some_and(|number| self.fields[number].sub_field);
        if is_sub_field || self.is_other_name(&full) {
            return Ok(());
        }
        match (node.dynamic, &self.tree.inference) {
            (Dynamic::Strict, Some(rules)) if !value.is_object() && rules.is_runtime(&full) => Ok(()),
            (Dynamic::Strict, _) => Err(not_allowed(parent, &name).into()),
            (dynamic @ (Dynamic::True | Dynamic::Runtime), Some(inference)) => {
                self.count_new(value, draft)?;
                let NewFields { properties, runtime } = &mut draft.missing;
                let (taken, brought) = (&self.others, &mut draft.brought);
                let mut finder =
                    inference.finder(draft.id, taken, node.dimensions, runtime, brought, &mut draft.ignored);
                within(properties, parent, |fields| finder.add_dotted(fields, dynamic, parent, &name, value))
            }
            _ => self.unmapped(node.dynamic, parent, &name, value, draft),
        }
    }

    /// Counts the objects in lists of something that is not mapped yet.
    fn count_new(&self, value: &Value, draft: &mut Draft<'_>) -> Result<()> {
        if self.tree.max_listed_objects == u64::MAX {
            return Ok(());
        }
        let value = std::slice::from_ref(value);
        self.count_listed(listed(value, true) - u64::from(value[0].is_object()), draft)
    }

    /// How many documents this one stands for.
    fn stands_for(&self, value: &Value, draft: &mut Draft<'_>) -> Result<()> {
        let refuse = |value: &Value, kind: &'static str, why: String| {
            let reason = format!(
                "failed to parse field [{DOC_COUNT}] of type [{DOC_COUNT}] in document with id '{}'. Preview of \
                 field's value: '{}'",
                draft.id,
                java_text(value)
            );
            Err(Problem::bad("document_parsing_exception", reason).because(Problem::bad(kind, why)).into())
        };
        let illegal = "illegal_argument_exception";
        let value = match value.as_array().map(Vec::as_slice) {
            None => value,
            Some([]) => return Ok(()),
            Some([value]) => value,
            Some([_, second, ..]) => {
                return refuse(second, illegal, format!("Arrays are not allowed for field [{DOC_COUNT}]."));
            }
        };
        let Value::Number(number) = value else {
            let found = token(value);
            let why =
                format!("Failed to parse object: expecting token of type [VALUE_NUMBER] but found [{found}]");
            return refuse(value, "parsing_exception", why);
        };
        let whole = |number: f64| (number.fract() == 0.0).then_some(number as i64);
        let Some(count) = number.as_i64().or_else(|| number.as_f64().and_then(whole)) else {
            return refuse(
                value,
                illegal,
                format!("{number} cannot be converted to Integer without data loss"),
            );
        };
        if i32::try_from(count).is_err() {
            let why = format!("Numeric value ({number}) out of range of int ({} - {})", i32::MIN, i32::MAX);
            return refuse(value, "x_content_parse_exception", why);
        }
        if count < 1 {
            let why =
                format!("Field [{DOC_COUNT}] must be a positive integer. Value [{count}] is not allowed.");
            return refuse(value, illegal, why);
        }
        match self.doc_count() {
            Some(field) => draft.doc.add_u64(field, count as u64),
            None => {
                drop(draft.missing.properties.insert(DOC_COUNT.to_string(), FieldMapping::new(Kind::Integer)))
            }
        }
        Ok(())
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
        if self.tree.exact && parent.is_empty() && key == DOC_COUNT {
            return self.stands_for(value, draft);
        }
        // The field of that name lies in a `passthrough` object.
        if !self.others.is_empty() {
            let name = if parent.is_empty() { key.to_owned() } else { format!("{parent}.{key}") };
            if self.is_other_name(&name) {
                return Ok(());
            }
        }
        match (dynamic, &self.tree.inference) {
            (Dynamic::Strict, Some(rules))
                if !value.is_object() && !key.contains('.') && rules.is_runtime(&full_name(parent, key)) =>
            {
                Ok(())
            }
            (Dynamic::Strict, _) => {
                let name = key.split('.').next().unwrap_or(key);
                let path = if parent.is_empty() { key.to_string() } else { format!("{parent}.{key}") };
                let mut why = not_allowed(parent, name);
                why.reason.insert_str(0, &draft.written.place(&path));
                Err(why.into())
            }
            (Dynamic::True | Dynamic::Runtime, Some(inference)) => {
                self.count_new(value, draft)?;
                let NewFields { properties, runtime } = &mut draft.missing;
                let (taken, brought) = (&self.others, &mut draft.brought);
                let mut finder =
                    inference.finder(draft.id, taken, false, runtime, brought, &mut draft.ignored);
                within(properties, parent, |fields| finder.add(fields, dynamic, parent, key, value))
            }
            _ => match &self.series {
                Some(series) => series.check_left_out(parent, key, value),
                None => Ok(()),
            },
        }
    }

    /// The value of a field of vectors, which arrays are a single one of.
    fn found_vector<'a>(
        &'a self,
        number: usize,
        node: &Node,
        value: &Value,
        draft: &mut Draft<'a>,
    ) -> Result<()> {
        self.add_vector(number, value, draft)?;
        if value.is_array() && !node.copy_to.is_empty() {
            return Err(not_copied(&self.vectors[number].name, &node.copy_to));
        }
        match value {
            Value::Null => Ok(()),
            _ => node.copy_to.iter().try_for_each(|target| self.copy(target, value, draft)),
        }
    }

    /// A value of a field that has features, or has a sub-field with them.
    fn found_features<'a>(&'a self, node: &'a Node, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        if let Value::Array(items) = value {
            return items.iter().try_for_each(|item| {
                self.count_listed(item.is_object().into(), draft)?;
                self.found_features(node, item, draft)
            });
        }
        self.add_features(node, value, draft)?;
        self.give(node, value, draft)?;
        match (value, node.features.first()) {
            (Value::Null, _) => Ok(()),
            (Value::Object(_), Some(number)) if !node.copy_to.is_empty() => {
                Err(not_copied(&self.features[*number].name, &node.copy_to))
            }
            _ => node.copy_to.iter().try_for_each(|target| self.copy(target, value, draft)),
        }
    }

    fn add_features(&self, node: &Node, value: &Value, draft: &mut Draft<'_>) -> Result<()> {
        for number in &node.features {
            let known = draft.features.iter().position(|(other, _)| other == number);
            let at = known.unwrap_or_else(|| {
                draft.features.push((*number, features::Found::default()));
                draft.features.len() - 1
            });
            draft.features[at].1.take(&self.features[*number], draft.id, value)?;
        }
        Ok(())
    }

    fn add_vector(&self, number: usize, value: &Value, draft: &mut Draft<'_>) -> Result<()> {
        let field = &self.vectors[number];
        if draft.vectors.iter().any(|vector| vector.field == field.name) {
            let why = format!(
                "Field [{}] of type [dense_vector] doesn't support indexing multiple values for the same field in \
                 the same document",
                field.name
            );
            return Err(refused(format!("failed to parse: {why}"), why));
        }
        if value.is_null() {
            return Ok(());
        }
        match vectors::take(field, draft.id, value)? {
            Taken::Vector(vector) => {
                draft.vectors.push(vector);
                Ok(())
            }
            // The first vector there is says how long they are.
            Taken::Completed(completed) => {
                let name = &field.name;
                let (parent, key) = name.rsplit_once('.').unwrap_or(("", name));
                within(&mut draft.missing.properties, parent, |fields| {
                    fields.insert(key.to_string(), completed);
                    Ok(())
                })
            }
        }
    }

    /// Adds one value to one field.
    fn add<'a>(&'a self, number: usize, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        let before = draft.counts[number];
        self.index(number, value, draft)?;
        let field = &self.fields[number];
        if !field.held_apart || draft.counts[number] == before {
            return Ok(());
        }
        draft.hold_apart(&field.name, value.clone())
    }

    /// Adds what a script has made of the document to its field.
    fn add_made<'a>(&'a self, number: usize, made: &Made, draft: &mut Draft<'a>) -> Result<()> {
        let field = &self.fields[number];
        if made.is_ignored {
            draft.ignored.insert(Cow::Borrowed(&field.name));
        }
        for value in &made.values {
            if let Scalar::Text(word) = value
                && word.len() > MAX_WORD
            {
                let why = too_long(&field.name, word);
                return Err(unreadable(&field.name, field.kind, draft.id, &word.as_str().into(), why));
            }
            if field.held_apart {
                draft.hold_apart(&field.name, value.show(&field.reading.format))?;
            }
            if field.dimension {
                draft.dimensions.add(field.name.as_str().into(), value);
            }
            // A word that is there twice would only make the field longer.
            if let Scalar::Text(word) = value
                && draft.repeats(field.field, word, draft.counts[number])
            {
                draft.counts[number] += 1;
                continue;
            }
            self.put(number, value.clone(), draft);
        }
        Ok(())
    }

    fn index<'a>(&'a self, number: usize, value: &Value, draft: &mut Draft<'a>) -> Result<()> {
        let mapped = &self.fields[number];
        if mapped.script.is_some() {
            return Err(unreadable(&mapped.name, mapped.kind, draft.id, value, NOT_GIVEN.into()));
        }
        let is_null = value.is_null();
        let value = match (value, &mapped.null_value) {
            (Value::Null, None) => return Ok(()),
            (Value::Null, Some(instead)) => instead,
            _ => value,
        };
        let field = mapped.field;
        let is_text = match mapped.kind {
            Kind::TokenCount => !is_null,
            Kind::Flattened if is_null => return Ok(()),
            Kind::Flattened => return Err(no_object(&mapped.name, draft.id, value)),
            _ => matches!(mapped.field_type, FieldType::Text | FieldType::Keyword),
        };
        let word = if is_text { draft.written.word(value, self.tree.exact) } else { None };
        let text = word.as_deref();
        if let (Some(text), Kind::TokenCount) = (text, mapped.kind) {
            let count = mapped.count(text);
            let count = count.map_err(|why| unreadable(&mapped.name, mapped.kind, draft.id, value, why))?;
            draft.doc.add_i64(field, count);
            draft.counts[number] += 1;
            return Ok(());
        }
        // Bytes nobody can ask for.
        if mapped.kind == Kind::Binary && !mapped.fast && !mapped.kept && !value.is_object() {
            return Ok(());
        }
        if let Some(text) = text {
            if mapped.is_too_long(text) {
                draft.ignored.insert(Cow::Borrowed(&mapped.name));
                return Ok(());
            }
            let normalized = mapped.normalizer.as_ref().map(|normalizer| normalizer.normalize(text));
            let word = normalized.as_deref().unwrap_or(text);
            if self.tree.exact
                && word.len() > MAX_WORD
                && mapped.field_type == FieldType::Keyword
                && (mapped.indexed || mapped.fast)
            {
                let why = too_long(&mapped.name, word);
                return Err(unreadable(&mapped.name, mapped.kind, draft.id, value, why));
            }
            let is_word = self.tree.exact && mapped.field_type == FieldType::Keyword;
            if let Some(inspected) = &mapped.inspected {
                draft.add_words(field, word, inspected);
            } else if !(is_word && draft.repeats(field, word, draft.counts[number])) {
                draft.doc.add_text(field, word);
            }
            draft.counts[number] += 1;
            if mapped.dimension {
                draft.dimensions.add_word(mapped.name.as_str().into(), word);
            }
            return Ok(());
        }
        let read = match (mapped.reading.read(value), &mapped.null_value) {
            // An empty string, where a number should be.
            (Ok(None), Some(instead)) if self.tree.exact => mapped.reading.read(instead),
            (read, _) => read,
        };
        let read = match read {
            Ok(Some(Scalar::Shape(given))) => {
                let shape = shapes::settled(&mapped.reading, *given, &mut draft.checks);
                shape.map(|shape| Some(Scalar::Shape(Box::new(shape))))
            }
            read => read,
        };
        let scalar = match read {
            Ok(Some(scalar)) => scalar,
            Ok(None) => return Ok(()),
            Err(_) if mapped.ignore_malformed => {
                draft.ignored.insert(Cow::Borrowed(&mapped.name));
                return Ok(());
            }
            Err(why) => return Err(unreadable(&mapped.name, mapped.kind, draft.id, value, why)),
        };
        if mapped.dimension {
            draft.dimensions.add(mapped.name.as_str().into(), &scalar);
        }
        self.put(number, scalar, draft);
        Ok(())
    }

    /// Adds a value as it is to a field.
    fn put(&self, number: usize, scalar: Scalar, draft: &mut Draft<'_>) {
        let mapped = &self.fields[number];
        let field = mapped.field;
        match scalar {
            Scalar::Text(text) => draft.doc.add_text(field, text),
            Scalar::Long(n) => draft.doc.add_i64(field, n),
            Scalar::UnsignedLong(n) => draft.doc.add_u64(field, n),
            Scalar::Double(n) => draft.doc.add_f64(field, n),
            Scalar::Boolean(b) => draft.doc.add_bool(field, b),
            Scalar::Ip(ip) => draft.doc.add_ip_addr(field, ip),
            Scalar::Binary(bytes) => draft.doc.add_bytes(field, &bytes),
            // The two columns have as many values for each document, in the
            // same order.
            Scalar::Range(span) => {
                let ends = [(Some(field), span.from), (mapped.upper, span.to)];
                for (field, place) in ends.into_iter().filter_map(|(field, place)| Some((field?, place))) {
                    match mapped.kind {
                        Kind::IpRange => draft.doc.add_ip_addr(field, ip_at(place)),
                        _ => draft.doc.add_i64(field, place as i64),
                    }
                }
            }
            Scalar::Point(point) => {
                let held = point.held();
                draft.doc.add_i64(field, held);
                if let Some(cells) = mapped.cells {
                    draft.doc.add_u64(cells, Point::cell(held));
                }
            }
            Scalar::Place(place) => {
                let held = mapped.reading.plane().hold(place);
                draft.doc.add_i64(field, held);
                if let Some(cells) = mapped.cells {
                    draft.doc.add_u64(cells, Point::cell(held));
                }
            }
            // All of a document are held together.
            Scalar::Shape(shape) => match draft.shapes.iter_mut().find(|(other, _)| *other == number) {
                Some((_, shapes)) => shapes.push(*shape),
                None => draft.shapes.push((number, vec![*shape])),
            },
            Scalar::Date(nanos) => {
                let count = mapped.reading.date_count(nanos);
                draft.doc.add_date(field, DateTime::from_timestamp_nanos(count));
                if self.required_time == Some(number) {
                    draft.time = Some(nanos);
                }
                if Some(field) == self.timestamp {
                    let time = nanos.div_euclid(1000).clamp(i64::MIN.into(), i64::MAX.into()) as i64;
                    let (first, last) = draft.times.unwrap_or((time, time));
                    draft.times = Some((first.min(time), last.max(time)));
                }
            }
        }
        draft.counts[number] += 1;
    }
}
