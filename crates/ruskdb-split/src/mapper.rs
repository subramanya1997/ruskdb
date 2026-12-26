//! Turns an index mapping into a tantivy schema, and says how each field is
//! indexed and queried.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_analysis::{Analyzer, Expansion, Registry, SynonymMap, SynonymSets, TantivyAnalyzer};
use ruskdb_common::{
    DOC_COUNT, Error, FieldMapping, FieldType, IndexConfig, IndexMode, KeptSource, Kind, Leaf, Part, Problem,
    Result, Routing, SourceFilter, TIMESTAMP, glob, java_text, mapping_error, settle_runtime,
};
use ruskdb_dates::{DateError, DateFormat};
use ruskdb_geo::{Rules, turns_left};
use serde_json::{Map, Value};
use tantivy::schema::{
    BytesOptions, DateOptions, DateTimePrecision, FAST, Field, INDEXED, IndexRecordOption, IpAddrOptions,
    NumericOptions, STORED, STRING, Schema, SchemaBuilder, TEXT, TextFieldIndexing, TextOptions, Value as _,
};
use tantivy::store::{Compressor, ZstdCompressor};
use tantivy::tokenizer::TokenizerManager;
use tantivy::{IndexSettings, TantivyDocument};

use crate::completion::CompletionField;
use crate::constant::ConstantField;
use crate::document::{Node, Tree};
use crate::features::FeatureField;
use crate::fielddata::Fielddata;
use crate::flattened::{Flat, with_keys};
use crate::infer::{as_problem, check_templates};
use crate::left_out::{LeftOut, left_out, returns_as_written, vectors_in_objects, with_vectors};
use crate::nested::Level;
use crate::numbers::{IGNORED_FIELD, PLACE_FIELD, ROUTING_FIELD};
use crate::runtime::{Defined, Definition, FieldScript, Lookup, RuntimeField, calculation, define};
use crate::scripted::Calculated;
use crate::series::{self, Series, dimension_keys};
use crate::shapes;
use crate::shingles::Shingled;
use crate::values::{DATE_FORMAT, DATE_NANOS_FORMAT, Reading, Scalar};
use crate::vectors::VectorField;

/// The places between two values of an array.
const VALUE_GAP: usize = 100;

pub const ID_FIELD: &str = "_id";
pub const SOURCE_FIELD: &str = "_source";

/// Documents are compressed together in blocks of this size. Larger blocks
/// compress better, since similar documents share more, and cost more to
/// open for each hit.
const DOCSTORE_BLOCK_BYTES: usize = 16 << 10;

/// A field that can be queried.
#[derive(Clone)]
pub struct MappedField {
    pub name: String,
    /// Whose values it holds: a sub-field (`title.raw`) has its parent's.
    pub source: String,
    pub sub_field: bool,
    /// Whether that parent holds suggestions, of which it has the texts.
    pub of_suggestions: bool,
    pub kind: Kind,
    pub field_type: FieldType,
    /// Where the values are indexed. Text fields that index the same values
    /// the same way share one.
    pub field: Field,
    /// The name of the field that adds the values: another's, if shared.
    pub stored_as: String,
    /// For ranges: the column of the upper ends. `field` has the lower ones.
    /// For shapes, of which `field` has the south-western corners, that of
    /// the north-eastern ones.
    pub(crate) upper: Option<Field>,
    /// For points and shapes: the cells they lie in, by which they are looked
    /// up.
    pub cells: Option<Field>,
    /// The column of shapes, and that of maps of the large ones.
    pub(crate) shapes: Option<Field>,
    pub(crate) maps: Option<Field>,
    /// Whether its values can be looked up.
    pub indexed: bool,
    /// For numbers: whether matches score by how rare a value is, as those of
    /// keywords do. The index is the same either way.
    pub index_terms: bool,
    /// Whether each document's values can be read from a column.
    pub fast: bool,
    /// Whether a document that has any value is to be known by it.
    pub kept: bool,
    /// Whether its values are to be stored, to be returned by themselves.
    pub stored: bool,
    /// Whether they are held apart, as the source may not have them.
    pub(crate) held_apart: bool,
    /// For what a `search_as_you_type` field brings along: what it finds of
    /// that field's words.
    pub part: Option<Part>,
    /// For keywords: whether every word of a query's text is a value.
    pub splits_queries: bool,
    /// For text whose mapping asks for its words to be read document by
    /// document: which they are, or why that cannot be. None if it has a column
    /// all the same.
    fielddata: Option<Result<Fielddata, &'static str>>,
    /// For counts of words: whether those taken out count as well.
    counts_gaps: bool,
    /// For text: whether all words of a value are in the same place, and
    /// places are left out of the index for that reason alone.
    pub placeless: bool,
    /// The places between two values of an array, for text that has places.
    pub(crate) gap: Option<usize>,
    pub(crate) flat: Option<Flat>,
    pub(crate) reading: Reading,
    pub(crate) null_value: Option<Value>,
    pub(crate) ignore_above: Option<usize>,
    pub(crate) ignore_malformed: bool,
    /// For text with an analyzer of its own.
    pub(crate) index_analyzer: Option<Analyzer>,
    /// For text whose words are to be looked at before they are indexed.
    pub(crate) inspected: Option<Inspected>,
    /// For text whose shingles are looked for, in this field or in others that
    /// share its words.
    pub(crate) shingled: Option<Shingled>,
    /// For text whose queries are analyzed differently from its documents.
    search_analyzer: Option<Analyzer>,
    search_quote_analyzer: Option<Analyzer>,
    /// The name of what a query on its words is analyzed by.
    searched_as: Option<Box<str>>,
    /// For keywords.
    pub(crate) normalizer: Option<Analyzer>,
    /// For keywords: whether a synthetic source has the values as they were
    /// given, and not as the normalizer made them.
    pub(crate) keeps_original: bool,
    /// The fields that get a copy of the values.
    copy_to: Vec<String>,
    /// For runtime fields, of which `field` says nothing: they are not in
    /// the index.
    pub runtime: Option<Arc<RuntimeField>>,
    /// Makes the values when a document is indexed.
    pub script: Option<Arc<FieldScript>>,
    /// Whether its values say which series a document belongs to.
    pub dimension: bool,
    /// For flattened fields: the keys of which that is so.
    pub(crate) dimension_keys: Vec<String>,
    /// What kind of measurement it is, in an index of time series.
    pub metric: Option<String>,
}

impl MappedField {
    /// Whether a value is refused even where malformed ones are ignored: an
    /// object says that the field is meant to be something else. Only dates
    /// and points overlook that.
    pub(crate) fn refuses(&self, value: &Value) -> bool {
        value.is_object() && !matches!(self.field_type, FieldType::Date | FieldType::Point)
    }

    /// Whether its values are those of an object's keys.
    pub fn is_flattened(&self) -> bool {
        self.flat.is_some()
    }

    /// Whether its values can be read document by document.
    pub fn has_column(&self) -> bool {
        self.fast || matches!(self.fielddata, Some(Ok(_)))
    }

    /// Why the words of a text cannot be read document by document, although
    /// its mapping asks for that.
    pub fn without_fielddata(&self) -> Option<String> {
        let why = self.fielddata.as_ref()?.as_ref().err()?;
        Some(format!("fielddata of [{}] is not supported yet: {why}", self.name))
    }

    /// The name to open its column by, see [`column_and_key`](crate::column_and_key).
    pub fn column(&self) -> Cow<'_, str> {
        match &self.fielddata {
            Some(Ok(fielddata)) => fielddata.column(&self.stored_as).into(),
            _ => self.name.as_str().into(),
        }
    }

    fn computed(name: &str, (reading, runtime): Definition, nowhere: Field) -> Self {
        Self {
            name: name.to_string(),
            source: name.to_string(),
            sub_field: false,
            of_suggestions: false,
            kind: reading.kind,
            field_type: reading.field_type,
            field: nowhere,
            upper: None,
            cells: None,
            shapes: None,
            maps: None,
            stored_as: name.to_string(),
            indexed: false,
            index_terms: false,
            fast: true,
            fielddata: None,
            kept: false,
            stored: false,
            held_apart: false,
            part: None,
            splits_queries: false,
            counts_gaps: false,
            placeless: false,
            gap: None,
            flat: None,
            reading,
            null_value: None,
            ignore_above: None,
            ignore_malformed: true,
            index_analyzer: None,
            inspected: None,
            shingled: None,
            search_analyzer: None,
            search_quote_analyzer: None,
            searched_as: None,
            normalizer: None,
            keeps_original: false,
            copy_to: Vec::new(),
            dimension: false,
            dimension_keys: Vec::new(),
            metric: None,
            runtime: Some(Arc::new(runtime)),
            script: None,
        }
    }

    /// A column of words that no mapping mentions.
    pub(crate) fn of_words(config: &IndexConfig, name: &str, field: Field) -> Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            source: name.to_owned(),
            sub_field: false,
            of_suggestions: false,
            kind: Kind::Keyword,
            field_type: FieldType::Keyword,
            field,
            stored_as: name.to_owned(),
            upper: None,
            cells: None,
            shapes: None,
            maps: None,
            indexed: false,
            index_terms: false,
            fast: true,
            kept: false,
            stored: false,
            held_apart: false,
            part: None,
            splits_queries: false,
            fielddata: None,
            counts_gaps: false,
            placeless: false,
            gap: None,
            flat: None,
            reading: reading(config, name, &FieldMapping::new(Kind::Keyword))?,
            null_value: None,
            ignore_above: None,
            ignore_malformed: false,
            index_analyzer: None,
            inspected: None,
            shingled: None,
            search_analyzer: None,
            search_quote_analyzer: None,
            searched_as: None,
            normalizer: None,
            keeps_original: false,
            copy_to: Vec::new(),
            dimension: false,
            dimension_keys: Vec::new(),
            metric: None,
            runtime: None,
            script: None,
        })
    }

    /// A field with the same value in every document, as one that has it as a
    /// word. There is nothing of it in the index, so `nowhere` stands for
    /// any field whose words are not looked for.
    pub fn of_constant(config: &IndexConfig, constant: &ConstantField, nowhere: Field) -> Result<Self> {
        Ok(Self {
            kind: Kind::ConstantKeyword,
            fast: false,
            ..Self::of_words(config, &constant.name, nowhere)?
        })
    }

    /// `value` as something to look for in this field. `None` if no document
    /// can have it.
    pub fn wanted(&self, value: &Value) -> Result<Option<Scalar>, String> {
        self.reading.wanted(value)
    }

    /// What this field makes of a value in a document: nothing of `null`,
    /// and an error of one that is left out.
    pub fn taken(&self, value: &Value) -> Result<Option<Scalar>, String> {
        let taken = match (value, &self.null_value, self.kind) {
            (Value::Null, None, _) => return Ok(None),
            (Value::Null, Some(instead), _) => self.reading.read(instead)?,
            (_, _, Kind::Binary) if value.is_string() => return Ok(Some(Scalar::Text(java_text(value)))),
            (_, _, Kind::TokenCount) if !value.is_object() => {
                return self.count(&java_text(value)).map(|count| Some(Scalar::Long(count)));
            }
            _ => self.reading.read(value)?,
        };
        let text = match taken {
            Some(Scalar::Text(text)) => text,
            Some(Scalar::Shape(given)) => {
                return shapes::shown(&self.reading, *given)
                    .map(|shape| Some(Scalar::Shape(Box::new(shape))));
            }
            taken => return Ok(taken),
        };
        if self.is_too_long(&text) {
            return Err("longer than [ignore_above]".into());
        }
        Ok(Some(Scalar::Text(match &self.normalizer {
            Some(normalizer) => normalizer.normalize(&text),
            None => text,
        })))
    }

    /// Whether a word is left out for its length, which is counted the way
    /// Java does.
    pub(crate) fn is_too_long(&self, text: &str) -> bool {
        self.ignore_above.is_some_and(|max| text.len() > max && text.encode_utf16().count() > max)
    }

    /// How many words a text has, for a field that holds only that.
    pub(crate) fn count(&self, text: &str) -> Result<i64, String> {
        let Some(analyzer) = &self.index_analyzer else { return Ok(0) };
        let count = analyzer.count(text, self.counts_gaps).map_err(|why| why.to_string())?;
        i32::try_from(count).map(i64::from).map_err(|_| "too many words to count".into())
    }

    pub(crate) fn copies(&self) -> impl Iterator<Item = &str> {
        self.copy_to.iter().map(String::as_str)
    }

    /// What the analyzer adds to each indexed word, which the index leaves out
    /// and queries make up for.
    fn index_expansion(&self) -> Option<Expansion> {
        match self.part {
            Some(Part::Shingles(words)) => {
                Some(Expansion::Shingle { min: words, max: words, unigrams: false })
            }
            _ => self.index_analyzer.as_ref().and_then(Analyzer::expansion),
        }
    }

    /// Whether a text has words here that are not in the index.
    pub fn leaves_out_words(&self) -> bool {
        self.part.is_some() || self.index_analyzer.as_ref().is_some_and(Analyzer::leaves_out_words)
    }

    /// How the values are read.
    pub fn reading(&self) -> &Reading {
        &self.reading
    }

    /// See [`Reading::bound`].
    pub fn bound(
        &self,
        value: &Value,
        inclusive: bool,
        upper: bool,
    ) -> Result<Option<Bound<Scalar>>, String> {
        self.reading.bound(value, inclusive, upper)
    }
}

/// Has the values of stored fields held apart if the source may lack them.
/// Those of several that share a tantivy field are held once.
pub(crate) fn hold_apart(fields: &mut [MappedField], kept: &KeptSource) {
    if *kept == KeptSource::Whole {
        return;
    }
    let owners: HashSet<String> =
        fields.iter().filter(|field| field.stored).map(|field| field.stored_as.clone()).collect();
    let owners = fields.iter_mut().filter(|field| owners.contains(&field.name));
    owners.for_each(|field| field.held_apart = true);
}

/// Fields every document has besides its id and source.
#[derive(Debug, Clone, Copy)]
pub struct SystemFields {
    /// Names of the fields that have a value but no column.
    pub field_names: Field,
    /// Names of the fields with values that were left out.
    pub ignored: Field,
    pub routing: Field,
    /// See [`PLACE_FIELD`].
    pub place: Field,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct DocMapper {
    schema: Schema,
    id: Field,
    source: Field,
    system: Option<SystemFields>,
    doc_count: Option<Field>,
    /// What documents are indexed as.
    pub(crate) fields: Arc<Vec<MappedField>>,
    names: Arc<HashMap<String, usize>>,
    pub(crate) vectors: Arc<Vec<VectorField>>,
    pub(crate) features: Arc<Vec<FeatureField>>,
    pub(crate) completions: Arc<Vec<CompletionField>>,
    pub(crate) constants: Arc<Vec<ConstantField>>,
    /// For each flattened field what holds its values with their keys.
    pub(crate) with_keys: Arc<HashMap<String, MappedField>>,
    /// Names that fields go by besides their own, each with that.
    pub(crate) others: Arc<HashMap<String, String>>,
    /// The fields that scripts make of the others, if there are any.
    pub(crate) calculated: Option<Arc<Calculated>>,
    /// Fields for searches alone, which hide others of the same name.
    pub(crate) runtime: Arc<BTreeMap<String, MappedField>>,
    /// The runtime fields that have their values from other indexes.
    lookups: Arc<BTreeMap<String, Arc<Lookup>>>,
    pub(crate) timestamp: Option<Field>,
    /// The number of the field that each document has to have one value for.
    pub(crate) required_time: Option<usize>,
    tokenizers: TokenizerManager,
    registry: Arc<Registry>,
    routing: Routing,
    kept_source: KeptSource,
    pub(crate) left_out: Vec<LeftOut>,
    /// See [`keep_for_update`](Self::keep_for_update).
    pub(crate) with_vectors: Option<SourceFilter>,
    format: u32,
    mode: IndexMode,
    /// Whether the sequence numbers of documents are for its own use only.
    hides_numbers: bool,
    pub(crate) tree: Arc<Tree>,
    pub(crate) levels: Arc<Vec<Level>>,
    pub(crate) series: Option<Arc<Series>>,
}

/// The name an analyzer is registered under with tantivy.
fn tokenizer_name(field: &str) -> String {
    format!("ruskdb:{field}")
}

/// Words that are looked up whole, without lengths to weigh.
fn whole() -> TextOptions {
    let indexing = TextFieldIndexing::default()
        .set_tokenizer("raw")
        .set_index_option(IndexRecordOption::Basic)
        .set_fieldnorms(false);
    TextOptions::default().set_indexing_options(indexing)
}

/// A setting of the index that fields may override.
pub(crate) fn setting(config: &IndexConfig, name: &str) -> Option<Value> {
    let value = config.setting(&format!("mapping.{name}"))?;
    // Settings are often given as text.
    let read = value.as_str().and_then(|text| serde_json::from_str(text).ok());
    Some(read.unwrap_or_else(|| value.into_owned()))
}

/// What a field says about itself, or else its index.
fn flag(config: &IndexConfig, mapping: &FieldMapping, option: &str, default: bool) -> bool {
    let given = mapping.options.get(option).cloned().or_else(|| setting(config, option));
    given.and_then(|v| v.as_bool()).unwrap_or(default)
}

/// Whether values that cannot be read are left out.
pub(crate) fn ignores_malformed(config: &IndexConfig, mapping: &FieldMapping) -> bool {
    let anything =
        matches!(mapping.kind.field_type(), Some(FieldType::Text | FieldType::Keyword | FieldType::Binary));
    !anything && mapping.kind != Kind::TokenCount && flag(config, mapping, "ignore_malformed", false)
}

/// Whether a field takes whatever a document has for it, except objects.
pub(crate) fn takes_anything(mapping: &FieldMapping) -> bool {
    match mapping.kind {
        Kind::Binary => !mapping.flag("doc_values", false) && !mapping.flag("store", false),
        Kind::Flattened => false,
        kind => {
            matches!(kind.field_type(), Some(FieldType::Text | FieldType::Keyword))
                || kind == Kind::TokenCount
        }
    }
}

/// How the values of the field `name` are read.
pub(crate) fn reading(config: &IndexConfig, name: &str, mapping: &FieldMapping) -> Result<Reading> {
    let Some(field_type) = mapping.kind.field_type() else {
        return Err(not_yet(name, format!("type [{}]", mapping.kind.name())));
    };
    let grows = config.can_grow();
    let illegal = |why: String| Problem::bad("illegal_argument_exception", why);
    let invalid = |e: DateError| {
        let reason = format!("Error parsing [format] on field [{name}]: {e}");
        Error::from(illegal(reason).because(illegal(e.to_string())))
    };
    let usual = if grows && mapping.kind == Kind::DateNanos { DATE_NANOS_FORMAT } else { DATE_FORMAT };
    let format = match DateFormat::parse_pattern(mapping.text("format").unwrap_or(usual)) {
        // Older indexes were made without a look at their formats.
        Err(_) if !grows => DateFormat::parse_pattern(DATE_FORMAT).map_err(invalid)?,
        format => format.map_err(invalid)?,
    };
    let scaling_factor = match (mapping.kind, mapping.options.get("scaling_factor").and_then(Value::as_f64)) {
        (Kind::ScaledFloat, Some(factor)) if factor > 0.0 => factor,
        (Kind::ScaledFloat, Some(factor)) => {
            return Err(Error::invalid(format!(
                "[scaling_factor] must be a positive number, got [{factor:?}]"
            )));
        }
        (Kind::ScaledFloat, None) => return Err(Error::invalid("Field [scaling_factor] is required")),
        _ => 1.0,
    };
    let coerce = flag(config, mapping, "coerce", field_type != FieldType::Shape);
    let ends = mapping.kind.ends().and_then(|kind| {
        let (field_type, format) = (kind.field_type()?, format.clone());
        Some(Box::new(Reading {
            kind,
            field_type,
            coerce,
            scaling_factor,
            lenient: false,
            date_unit: None,
            nanos_per_count: 1,
            format,
            ends: None,
            points: Rules::default(),
            turns_left: false,
        }))
    });
    let points = Rules {
        takes_height: mapping.flag("ignore_z_value", true),
        wraps: ignores_malformed(config, mapping),
    };
    Ok(Reading {
        kind: mapping.kind,
        nanos_per_count: if grows && mapping.kind == Kind::Date { 1_000_000 } else { 1 },
        field_type,
        coerce,
        ends,
        points,
        turns_left: mapping.text("orientation").is_some_and(|name| turns_left(name) == Ok(true)),
        scaling_factor,
        lenient: !grows,
        date_unit: (!grows).then(|| {
            let seconds = format.pattern().split("||").any(|one| one == "epoch_second");
            if seconds { 1_000_000_000 } else { 1_000_000 }
        }),
        format,
    })
}

fn not_yet(name: &str, what: String) -> Error {
    Error::invalid(format!("field [{name}]: {what} is not supported yet"))
}

fn in_field(name: &str, error: Error) -> Error {
    Error::invalid(format!("field [{name}]: {error}"))
}

/// The analyzer that the field `name` asks for.
fn known(registry: &Registry, name: &str, analyzer: &str) -> Result<Analyzer> {
    let unknown = || {
        let why = format!("analyzer [{analyzer}] has not been configured in mappings");
        Error::from(Problem::bad("illegal_argument_exception", why))
    };
    registry.find_analyzer(analyzer).map_err(|error| in_field(name, error))?.ok_or_else(unknown)
}

/// Builds the fields of a schema.
struct Fields<'a> {
    config: &'a IndexConfig,
    registry: Arc<Registry>,
    tokenizers: TokenizerManager,
    builder: SchemaBuilder,
    fields: Vec<MappedField>,
    with_keys: HashMap<String, MappedField>,
    /// (source, how it is indexed) to the field that holds it.
    shared: HashMap<(String, String), usize>,
}

impl Fields<'_> {
    fn add(&mut self, leaf: &Leaf<'_>) -> Result<()> {
        let (name, mapping) = (&leaf.path, leaf.field);
        let not_yet = |what: String| not_yet(name, what);
        let Some(field_type) = mapping.kind.field_type() else {
            return Err(not_yet(format!("type [{}]", mapping.kind.name())));
        };
        match mapping.text("similarity") {
            None | Some("BM25") => {}
            Some(other) => {
                let defined = |key: &String| key.starts_with(&format!("similarity.{other}."));
                return Err(match other == "boolean" || self.config.settings.keys().any(defined) {
                    true => not_yet(format!("similarity [{other}]")),
                    false => mapping_error(format!("Unknown Similarity type [{other}] for field [{name}]")),
                });
            }
        }
        let in_field = |e: Error| in_field(name, e);
        let grows = self.config.can_grow();
        let (mut index_analyzer, mut search_analyzer, mut normalizer) = (None, None, None);
        let (mut search_quote_analyzer, mut searched_as) = (None, None);
        if field_type == FieldType::Text || mapping.kind == Kind::TokenCount {
            let custom =
                |name: &'static str| self.config.analysis.analyzer.contains_key(name).then_some(name);
            // Indexes of the older formats use tantivy's own default.
            let default = || grows.then(|| custom("default").unwrap_or("standard"));
            let given = mapping.text("analyzer");
            let analyzer = |a: &str| known(&self.registry, name, a);
            index_analyzer = given.or_else(default).map(analyzer).transpose()?;
            let for_queries = mapping.text("search_analyzer");
            let for_queries =
                for_queries.or_else(|| given.is_none().then(|| custom("default_search")).flatten());
            searched_as = for_queries.or(given).map(Box::from);
            search_analyzer = for_queries.map(analyzer).transpose()?;
            search_quote_analyzer = mapping.text("search_quote_analyzer").map(analyzer).transpose()?;
        }
        if field_type == FieldType::Keyword {
            let given = mapping.text("normalizer");
            searched_as = given.map(Box::from);
            let find = |n: &str| {
                let unknown = || mapping_error(format!("normalizer [{n}] not found for field [{name}]"));
                self.registry.find_normalizer(n).map_err(in_field)?.ok_or_else(unknown)
            };
            normalizer = given.map(find).transpose()?;
        }
        let indexed = mapping.flag("index", true) && field_type != FieldType::Binary;
        let fast = match field_type {
            // Sub-fields used to be for searching only.
            FieldType::Keyword if leaf.sub_field && self.config.format == 2 => false,
            _ => mapping.flag("doc_values", mapping.kind.has_column()),
        };
        // Text sub-fields that differ only in how queries are analyzed, or
        // only by a final shingle or prefix filter, index the same words:
        // one copy serves them all.
        let shared_as = (field_type == FieldType::Text && indexed).then(|| {
            let words = index_analyzer.as_ref().map_or("", Analyzer::identity);
            let gap = value_gap(mapping);
            let gap = if gap == VALUE_GAP { String::new() } else { gap.to_string() };
            let norms = if norms(mapping) { "" } else { "bare" };
            format!("{}{norms}{gap}:{words}", mapping.text("index_options").unwrap_or(""))
        });
        let key = shared_as.map(|how| (leaf.source.clone(), how));
        // A column is known by the name of its field.
        let shared = key.as_ref().filter(|_| !fast).and_then(|key| self.shared.get(key)).copied();
        let existing = shared.map(|n| &self.fields[n]);
        let (field, stored_as) = match existing {
            Some(other) => (other.field, other.name.clone()),
            None => {
                let field =
                    self.declare(name, mapping, field_type, index_analyzer.as_ref(), indexed, fast)?;
                (field, name.clone())
            }
        };
        if let Some(key) = key {
            self.shared.entry(key).or_insert(self.fields.len());
        }
        let is_series = self.config.mode() == IndexMode::TimeSeries;
        let upper = match field_type {
            FieldType::Range => {
                let column = upper_ends(name);
                Some(self.column_of_ends(self.free(&column, leaf)?, mapping))
            }
            FieldType::Shape => {
                let (column, options) = (upper_ends(name), places(indexed || fast));
                Some(self.builder.add_i64_field(self.free(&column, leaf)?, options))
            }
            _ => None,
        };
        let shapes = match field_type {
            FieldType::Shape if indexed || fast => {
                let (column, options) = (shapes_of(name), BytesOptions::default().set_fast());
                Some(self.builder.add_bytes_field(self.free(&column, leaf)?, options))
            }
            _ => None,
        };
        let maps = match field_type {
            FieldType::Shape if indexed || fast => {
                let (column, options) = (maps_of(name), NumericOptions::default().set_fast());
                Some(self.builder.add_u64_field(self.free(&column, leaf)?, options))
            }
            _ => None,
        };
        let cells = match field_type.is_geometry() && indexed {
            true => {
                let (column, options) = (cells(name), NumericOptions::default().set_indexed());
                Some(self.builder.add_u64_field(self.free(&column, leaf)?, options))
            }
            false => None,
        };
        let above = || setting(self.config, "ignore_above");
        let limit = mapping.options.get("ignore_above").cloned().or_else(above);
        // The normalizer that is built in only changes the case.
        let skips_original = |normalizer: &Analyzer| {
            mapping.flag("normalizer_skip_store_original_value", !normalizer.is_custom())
        };
        let targets = mapping.options.get("copy_to").and_then(Value::as_array);
        let inspected = match (&index_analyzer, field_type) {
            (Some(analyzer), FieldType::Text) if indexed && !fast && self.config.can_grow() => {
                Inspected::of(mapping, analyzer)
            }
            _ => None,
        };
        let in_one_place = index_analyzer.as_ref().is_some_and(Analyzer::single_position);
        // As far as the mapping goes.
        let has_places = field_type == FieldType::Text
            && self.config.can_grow()
            && !matches!(mapping.text("index_options"), Some("docs" | "freqs"));
        let field = MappedField {
            name: name.clone(),
            source: leaf.source.clone(),
            sub_field: leaf.sub_field,
            of_suggestions: false,
            kind: mapping.kind,
            field_type,
            field,
            stored_as,
            upper,
            cells,
            shapes,
            maps,
            indexed,
            index_terms: mapping.flag("index_terms", false),
            fast,
            kept: !fast && (indexed || mapping.flag("store", false) && !counts_words(mapping)),
            stored: mapping.flag("store", false),
            held_apart: false,
            part: None,
            splits_queries: mapping.flag("split_queries_on_whitespace", false),
            fielddata: Fielddata::of(
                mapping,
                index_analyzer.as_ref(),
                value_gap(mapping),
                !self.config.can_grow(),
            )
            .filter(|_| indexed && !fast),
            counts_gaps: mapping.flag("enable_position_increments", true),
            placeless: has_places && in_one_place,
            gap: (has_places && !in_one_place && indexed && !fast).then(|| value_gap(mapping)),
            flat: Flat::of(mapping),
            reading: reading(self.config, name, mapping)?,
            null_value: mapping.options.get("null_value").cloned(),
            ignore_above: limit
                .filter(|_| field_type == FieldType::Keyword)
                .and_then(|v| v.as_u64())
                .map(|limit| limit as usize),
            ignore_malformed: ignores_malformed(self.config, mapping),
            index_analyzer,
            inspected,
            shingled: None,
            search_analyzer,
            search_quote_analyzer,
            searched_as,
            keeps_original: normalizer.as_ref().is_some_and(|normalizer| !skips_original(normalizer)),
            copy_to: targets.into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)).collect(),
            normalizer,
            runtime: None,
            script: calculation(mapping)?.map(Arc::new),
            dimension: is_series && mapping.flag("time_series_dimension", false),
            dimension_keys: match is_series {
                true => dimension_keys(mapping).map(str::to_owned).collect(),
                false => Vec::new(),
            },
            metric: mapping.text("time_series_metric").filter(|_| is_series).map(str::to_owned),
        };
        if field.flat.is_some() {
            let hidden = with_keys(name);
            let holder = MappedField {
                field: self.declare(self.free(&hidden, leaf)?, mapping, field_type, None, indexed, fast)?,
                name: format!("{name}._keyed"),
                stored_as: hidden,
                ..field.clone()
            };
            self.with_keys.insert(name.clone(), holder);
        }
        let parts = mapping.parts().map(|(part, what)| MappedField {
            name: format!("{name}.{part}"),
            sub_field: true,
            stored: false,
            part: Some(what),
            ..field.clone()
        });
        let parts: Vec<MappedField> = parts.collect();
        let own = self.fields.len();
        self.fields.push(field);
        self.fields.extend(parts);
        self.count_shingles(own, shared.unwrap_or(own), mapping);
        Ok(())
    }

    /// Refuses a second column for a field if another has its name. That can
    /// only be where names have dots, and with nothing between two of them.
    fn free<'c>(&self, column: &'c str, leaf: &Leaf<'_>) -> Result<&'c str> {
        match self.config.mapping.get(column) {
            Some(other) if !other.is_alias() => Err(not_yet(
                &leaf.path,
                format!("type [{}] beside a field [{column}]", leaf.field.kind.name()),
            )),
            _ => Ok(column),
        }
    }

    /// Has the field that adds the words count the shingles which fields from
    /// `new` on make of them.
    fn count_shingles(&mut self, new: usize, adding: usize, mapping: &FieldMapping) {
        let positions = !matches!(mapping.text("index_options"), Some("docs" | "freqs"));
        let (older, newer) = self.fields.split_at_mut(new);
        let sizes = newer.iter().filter_map(|field| match field.index_expansion() {
            Some(Expansion::Shingle { min, max, .. }) => Some(min..=max),
            _ => None,
        });
        let sizes: Vec<usize> = sizes.flatten().collect();
        let adding = older.get_mut(adding).unwrap_or(&mut newer[0]);
        let (Some(analyzer), true) = (&adding.index_analyzer, positions && self.config.can_grow()) else {
            return;
        };
        if !adding.indexed || sizes.is_empty() {
            return;
        }
        let shingled = adding.shingled.get_or_insert_with(|| Shingled {
            analyzer: analyzer.clone(),
            sizes: Vec::new(),
            lengths: has_lengths(mapping, analyzer),
        });
        shingled.sizes.extend(sizes);
        shingled.sizes.sort_unstable();
        shingled.sizes.dedup();
    }

    /// Adds a field to the schema.
    fn declare(
        &mut self,
        name: &str,
        mapping: &FieldMapping,
        field_type: FieldType,
        analyzer: Option<&Analyzer>,
        indexed: bool,
        fast: bool,
    ) -> Result<Field> {
        // Nobody asks how many numbers a field has.
        let counted = self.config.format < 3;
        let numeric = || {
            let options = NumericOptions::default();
            let options = match indexed {
                true if counted => options | INDEXED,
                true => options.set_indexed(),
                false => options,
            };
            if fast { options | FAST } else { options }
        };
        Ok(match field_type {
            FieldType::Text if !indexed => {
                let options = TextOptions::default();
                self.builder.add_text_field(name, if fast { options | FAST } else { options })
            }
            FieldType::Text => {
                let Some(analyzer) = analyzer else { return Ok(self.builder.add_text_field(name, TEXT)) };
                let registered = tokenizer_name(name);
                self.tokenizers.register(
                    &registered,
                    TantivyAnalyzer {
                        analyzer: analyzer.clone(),
                        gap: self.config.can_grow().then(|| value_gap(mapping)),
                    },
                );
                // A value analyzed whole (a part number and its pieces) has
                // no word order.
                let whole = self.config.format >= 2 && analyzer.single_position();
                let record = match mapping.text("index_options") {
                    Some("docs") => IndexRecordOption::Basic,
                    Some("freqs") => IndexRecordOption::WithFreqs,
                    _ if whole => IndexRecordOption::WithFreqs,
                    _ => IndexRecordOption::WithFreqsAndPositions,
                };
                let indexing = TextFieldIndexing::default()
                    .set_tokenizer(&registered)
                    .set_fieldnorms(match self.config.can_grow() {
                        true => has_lengths(mapping, analyzer),
                        false => !whole && norms(mapping),
                    })
                    .set_index_option(record);
                let options = TextOptions::default().set_indexing_options(indexing);
                // Its column holds the texts whole.
                self.builder.add_text_field(name, if fast { options | FAST } else { options })
            }
            FieldType::Keyword if self.config.format < 2 => self.builder.add_text_field(name, STRING | FAST),
            // Keywords are matched whole: their length is always one, so
            // recording it per document is waste.
            FieldType::Keyword => {
                let options = if indexed { whole() } else { TextOptions::default() };
                self.builder.add_text_field(name, if fast { options | FAST } else { options })
            }
            FieldType::Long => self.builder.add_i64_field(name, numeric()),
            FieldType::UnsignedLong => self.builder.add_u64_field(name, numeric()),
            FieldType::Double => self.builder.add_f64_field(name, numeric()),
            FieldType::Boolean => self.builder.add_bool_field(name, numeric()),
            FieldType::Date => {
                // Looked up as terms, dates are cut to seconds. So they are
                // looked up in the column, which then has to be there.
                let fast = fast || indexed;
                // Newer formats have a `date` as a number of milliseconds,
                // of which nothing is to be cut off.
                let precision = match mapping.kind {
                    Kind::Date if !self.config.can_grow() => DateTimePrecision::Milliseconds,
                    _ => DateTimePrecision::Nanoseconds,
                };
                let mut options = DateOptions::default().set_precision(precision);
                if indexed && !self.config.can_grow() {
                    options = options.set_indexed();
                }
                if fast {
                    options = options.set_fast();
                }
                self.builder.add_date_field(name, options)
            }
            FieldType::Ip => {
                let mut options = IpAddrOptions::default();
                if indexed {
                    options = options.set_indexed();
                }
                if fast {
                    options = options.set_fast();
                }
                self.builder.add_ip_addr_field(name, options)
            }
            FieldType::Binary => {
                let options = BytesOptions::default();
                self.builder.add_bytes_field(name, if fast { options.set_fast() } else { options })
            }
            FieldType::Range => self.column_of_ends(name, mapping),
            // The cells only tell which of them to look at.
            FieldType::Point | FieldType::Place | FieldType::Shape => {
                self.builder.add_i64_field(name, places(indexed || fast))
            }
        })
    }

    /// The column that has one of the ends of each range. Ranges are looked
    /// up there too, so it is there for either.
    fn column_of_ends(&mut self, name: &str, mapping: &FieldMapping) -> Field {
        let used = mapping.flag("index", true) || mapping.flag("doc_values", true);
        match mapping.kind {
            Kind::IpRange => {
                let options = IpAddrOptions::default();
                self.builder.add_ip_addr_field(name, if used { options.set_fast() } else { options })
            }
            _ => {
                let options = NumericOptions::default();
                self.builder.add_i64_field(name, if used { options | FAST } else { options })
            }
        }
    }
}

/// The column of the upper ends of the ranges in the field `name`.
pub fn upper_ends(name: &str) -> String {
    format!("{name}..to")
}

/// The column of the shapes in the field `name`. Those that are no more than
/// a place are not in it.
pub fn shapes_of(name: &str) -> String {
    format!("{name}..shape")
}

/// The column of the maps of large shapes in the field `name`, which tell of
/// most places at a glance whether they are in one.
pub fn maps_of(name: &str) -> String {
    format!("{name}..map")
}

/// How places are held.
fn places(in_column: bool) -> NumericOptions {
    let options = NumericOptions::default();
    if in_column { options | FAST } else { options }
}

/// The field with the cells that the points in the field `name` lie in.
fn cells(name: &str) -> String {
    format!("{name}..cells")
}

fn norms(mapping: &FieldMapping) -> bool {
    mapping.flag("norms", mapping.kind != Kind::MatchOnlyText)
}

/// Whether documents would be known to have the field by the length of its
/// text, which there is only if it is indexed.
fn counts_words(mapping: &FieldMapping) -> bool {
    mapping.kind.field_type() == Some(FieldType::Text) && norms(mapping) || mapping.flag("norms", false)
}

/// Whether the length of a text is recorded. A value of which there are
/// pieces, all in one place, is one word long. Its pieces would be counted.
fn has_lengths(mapping: &FieldMapping, analyzer: &Analyzer) -> bool {
    norms(mapping) && (!analyzer.single_position() || analyzer.single_word())
}

/// How a text is looked at before it is indexed.
#[derive(Debug, Clone)]
pub(crate) struct Inspected {
    pub analyzer: TantivyAnalyzer,
    /// Whether each word counts once. Without its frequency nobody can tell
    /// how often a word is there.
    pub once: bool,
}

impl Inspected {
    /// Of text without lengths it has to be known whether there is any word.
    fn of(mapping: &FieldMapping, analyzer: &Analyzer) -> Option<Self> {
        let once = mapping.text("index_options") == Some("docs");
        let analyzer_for_index =
            || TantivyAnalyzer { analyzer: analyzer.clone(), gap: Some(value_gap(mapping)) };
        (once || !has_lengths(mapping, analyzer)).then(|| Self { analyzer: analyzer_for_index(), once })
    }
}

/// What a document is listed by, next to the names of its fields, if it has a
/// text in the field `name` but no word. Nobody gives a field such a name, or
/// `exists` would find these documents by it.
pub fn without_words(name: &str) -> String {
    format!("{name}\u{1}")
}

/// The places between two values of an array, for text.
fn value_gap(mapping: &FieldMapping) -> usize {
    let given = mapping.options.get("position_increment_gap").and_then(Value::as_u64);
    given.map_or(VALUE_GAP, |gap| gap as usize)
}

impl DocMapper {
    /// For documents. Queries do without what is in sets of synonyms.
    pub fn new(config: &IndexConfig) -> Result<Self> {
        Self::made(config, None)
    }

    /// For queries, with the sets of synonyms that the index uses.
    pub fn with_synonyms(config: &IndexConfig, sets: SynonymSets) -> Result<Self> {
        Self::made(config, Some(sets))
    }

    fn made(config: &IndexConfig, sets: Option<SynonymSets>) -> Result<Self> {
        config.validate()?;
        let registry = Arc::new(Registry::for_index(&config.analysis, !config.can_grow(), sets)?);
        let levels = Level::all(config, &registry)?;
        let mut mapper = match config.mapping.of_documents() {
            Cow::Borrowed(_) => Self::of_level(config, registry)?,
            Cow::Owned(mapping) => {
                let documents = Self::of_level(&IndexConfig { mapping, ..config.clone() }, registry)?;
                let leaves = config.mapping.leaves();
                let constants = leaves.iter().filter_map(|leaf| ConstantField::new(leaf).transpose());
                let others = Arc::new(config.mapping.other_names().into_iter().collect());
                Self { constants: Arc::new(constants.collect::<Result<_>>()?), others, ..documents }
            }
        };
        mapper.tree = Arc::new(Tree::new(config, &mapper, &levels)?);
        if !returns_as_written(config) {
            let kept = match &mut mapper.kept_source {
                KeptSource::Part(filter) => Some(filter),
                _ => None,
            };
            let filters = kept.into_iter().chain(&mut mapper.with_vectors);
            filters.for_each(|filter| filter.always.extend(vectors_in_objects(&levels)));
        }
        mapper.levels = Arc::new(levels.iter().map(|level| level.known_to(&mapper)).collect());
        Ok(mapper)
    }

    /// For the documents, or the objects of a nested field, that have just
    /// what the mapping in `config` says.
    pub(crate) fn of_level(config: &IndexConfig, registry: Arc<Registry>) -> Result<Self> {
        let mut builder = Schema::builder();
        let grows = config.can_grow();
        let id = builder.add_text_field(ID_FIELD, if grows { whole() | STORED } else { STRING | STORED });
        // The JSON that hits return. Stored, not indexed. An index that does
        // not keep it has the field all the same, without values.
        let source = builder.add_text_field(SOURCE_FIELD, TextOptions::default().set_stored());
        let system = grows.then(|| SystemFields {
            field_names: builder.add_text_field("_field_names", whole()),
            ignored: builder.add_text_field(IGNORED_FIELD, whole() | FAST),
            routing: builder.add_text_field(ROUTING_FIELD, whole() | FAST),
            place: builder.add_u64_field(PLACE_FIELD, FAST),
        });
        let Defined { fields: runtime, lookups } = define(config.mapping.runtime())?;
        let runtime = runtime
            .into_iter()
            .map(|(name, field)| (name.clone(), MappedField::computed(&name, field, source)));
        let series = match grows {
            true => Series::new(config, |name| builder.add_text_field(name, TextOptions::default() | FAST))?,
            false => None,
        };
        let series = series.map(Arc::new);
        let mut leaves = config.mapping.leaves();
        // The fields that were there before documents came to be counted.
        let mut older = None;
        if grows {
            let order: HashMap<&str, usize> =
                config.field_order.iter().enumerate().map(|(n, path)| (path.as_str(), n)).collect();
            let place = |path: &str| order.get(path).copied().unwrap_or(usize::MAX);
            leaves.sort_by_key(|leaf| place(&leaf.path));
            let counted = order.get(DOC_COUNT);
            older = counted.map(|counted| leaves.partition_point(|leaf| place(&leaf.path) < *counted));
        }
        let mut fields = Fields {
            config,
            registry,
            tokenizers: TokenizerManager::default(),
            builder,
            fields: Vec::with_capacity(leaves.len()),
            with_keys: HashMap::new(),
            shared: HashMap::new(),
        };
        let (mut vectors, mut features, mut constants) = (Vec::new(), Vec::new(), Vec::new());
        let mut completions = Vec::new();
        let mut add = |fields: &mut Fields<'_>, leaf: &Leaf<'_>| {
            if grows && let Some(field) = VectorField::new(&leaf.path, leaf.field) {
                vectors.push(field);
            } else if grows && leaf.field.kind.has_features() {
                features.extend(FeatureField::new(leaf, &mut fields.builder));
            } else if grows && let Some(field) = ConstantField::new(leaf)? {
                constants.push(field);
            } else if grows && leaf.field.kind == Kind::Completion {
                let Fields { registry, builder, .. } = fields;
                completions
                    .extend(CompletionField::new(leaf, builder, |name| known(registry, &leaf.path, name))?);
            } else {
                fields.add(leaf)?;
            }
            Ok::<_, Error>(())
        };
        let (before, after) = leaves.split_at(older.unwrap_or(leaves.len()));
        before.iter().try_for_each(|leaf| add(&mut fields, leaf))?;
        let doc_count = older.map(|_| fields.builder.add_u64_field(DOC_COUNT, FAST));
        after.iter().try_for_each(|leaf| add(&mut fields, leaf))?;
        let Fields { tokenizers, registry, builder, mut fields, with_keys, .. } = fields;
        let names: HashMap<String, usize> =
            fields.iter().enumerate().map(|(n, field)| (field.name.clone(), n)).collect();
        for field in fields.iter_mut().filter(|field| field.sub_field) {
            field.of_suggestions = completions.iter().any(|other| *other.name == *field.source);
        }
        let kept_source = KeptSource::of(config);
        hold_apart(&mut fields, &kept_source);
        let left_out = left_out(config, &kept_source, &vectors, &features);
        // No source has them.
        let calculated = fields.iter_mut().filter(|field| field.script.is_some());
        calculated.for_each(|field| field.held_apart = field.stored);
        let timestamp =
            config.timestamp_field.as_ref().and_then(|ts| names.get(ts)).map(|n| fields[*n].field);
        let required_time = config.mapping.wants_timestamp().then(|| names.get(TIMESTAMP).copied()).flatten();
        Ok(Self {
            schema: builder.build(),
            id,
            source,
            system,
            doc_count,
            tree: Arc::default(),
            levels: Arc::default(),
            calculated: Calculated::new(&config.name, &fields).map(Arc::new),
            fields: Arc::new(fields),
            names: Arc::new(names),
            vectors: Arc::new(vectors),
            features: Arc::new(features),
            completions: Arc::new(completions),
            constants: Arc::new(constants),
            with_keys: Arc::new(with_keys),
            others: Arc::new(config.mapping.other_names().into_iter().collect()),
            runtime: Arc::new(runtime.collect()),
            lookups: Arc::new(lookups),
            timestamp,
            required_time,
            tokenizers,
            registry,
            format: config.format,
            mode: config.mode(),
            hides_numbers: config.hides_numbers(),
            routing: Routing::of(config),
            with_vectors: with_vectors(&kept_source, &left_out),
            kept_source,
            left_out,
            series,
        })
    }

    /// Refuses a mapping that has just been given if it cannot work. Goes
    /// further than [`new`](Self::new), which has to take what there is.
    pub fn check(config: &IndexConfig) -> Result<()> {
        config.validate()?;
        config.mapping.check_other_names()?;
        series::check(config)?;
        let source = config.mapping.options.get("_source");
        let filters = |name: &str| source.is_some_and(|options| options.get(name).is_some());
        if KeptSource::of(config) == KeptSource::Synthetic && (filters("includes") || filters("excludes")) {
            let reason = "filtering the stored _source is incompatible with synthetic source";
            return Err(mapping_error(format!("Failed to parse mapping: {reason}")));
        }
        config.mapping.check_timestamp()?;
        config.mapping.check_scopes()?;
        let mapper = Self::new(config).and_then(|mapper| check_templates(config).map(|()| mapper));
        let mapper = mapper.map_err(|cause| {
            let cause = as_problem(cause);
            let reason = format!("Failed to parse mapping: {}", cause.reason);
            Error::from(Problem::bad("mapper_parsing_exception", reason).because(cause))
        })?;
        mapper.check_contexts()
    }

    /// Refuses a mapping in which documents are indexed by an analyzer that is
    /// for searches only: what it does may change while there are documents.
    pub fn check_analyzers(config: &IndexConfig) -> Result<()> {
        let for_searches = ruskdb_analysis::for_searches_only(&config.analysis);
        if for_searches.is_empty() {
            return Ok(());
        }
        let refused = |name: &str, mode: &str| {
            let filters = for_searches.get(name)?.join(", ");
            Some(format!(
                "analyzer [{name}] contains filters [{filters}] that are not allowed to run in {mode} mode."
            ))
        };
        if let Some(reason) = refused("default", "all") {
            return Err(Problem::bad("mapper_exception", reason).into());
        }
        // Of a count of words nothing is looked for in the words.
        let is_text = |leaf: &Leaf<'_>| leaf.field.kind != Kind::TokenCount;
        let leaves = config.mapping.leaves().into_iter().filter(is_text);
        let mut named = leaves.filter_map(|leaf| leaf.field.text("analyzer"));
        match named.find_map(|name| refused(name, "index time")) {
            Some(reason) => {
                let cause = Problem::bad("mapper_exception", reason);
                let reason = format!("Failed to parse mapping: {}", cause.reason);
                Err(Problem::bad("mapper_parsing_exception", reason).because(cause).into())
            }
            None => Ok(()),
        }
    }

    /// The synonyms that the analyzers of the index know.
    pub fn synonyms(&self) -> impl Iterator<Item = &Arc<SynonymMap>> {
        self.registry.defined().filter_map(|analyzer| analyzer.synonyms())
    }

    /// The nested objects, each level after the one around it.
    pub fn levels(&self) -> &[Level] {
        &self.levels
    }

    /// The objects at a nested path.
    pub fn level(&self, path: &str) -> Option<&Level> {
        self.levels.iter().find(|level| &*level.path == path)
    }

    /// The innermost nested objects that what is at `path` is in, or that are
    /// there.
    pub fn level_around(&self, path: &str) -> Option<&Level> {
        self.levels.iter().filter(|level| level.has(path)).max_by_key(|level| level.path.len())
    }

    /// Fields of the schema and of those of nested objects. More of them tell
    /// a later mapper of an index from an earlier one.
    pub fn num_fields(&self) -> usize {
        let nested = self.levels.iter().map(|level| level.mapper.schema.num_fields());
        self.schema.num_fields() + nested.sum::<usize>() + self.levels.len()
    }

    /// The same with the runtime fields that a request brings along.
    pub fn with_runtime(&self, definitions: &Map<String, Value>) -> Result<Self> {
        let settled = definitions.iter().map(|(name, one)| Ok((name, settle_runtime(name, one)?.into())));
        let settled = settled.collect::<Result<Vec<(&String, Value)>>>()?;
        let defined = define(settled.iter().map(|(name, field)| (*name, field)))?;
        let mut runtime = BTreeMap::clone(&self.runtime);
        let mut lookups = BTreeMap::clone(&self.lookups);
        for (name, field) in defined.fields {
            self.check_shadow(&name)?;
            lookups.remove(&name);
            runtime.insert(name.clone(), MappedField::computed(&name, field, self.source));
        }
        for (name, lookup) in defined.lookups {
            self.check_shadow(&name)?;
            runtime.remove(&name);
            lookups.insert(name, lookup);
        }
        let mut new = Self { runtime: Arc::new(runtime), lookups: Arc::new(lookups), ..self.clone() };
        new.levels = Arc::new(self.levels.iter().map(|level| level.known_to(&new)).collect());
        Ok(new)
    }

    /// The same for nested objects of these documents. What documents are asked
    /// by has no level: the names that fields go by, runtime fields, and values
    /// that the mapping has.
    pub(crate) fn known_to(&self, documents: &Self) -> Self {
        Self {
            runtime: documents.runtime.clone(),
            lookups: documents.lookups.clone(),
            others: documents.others.clone(),
            constants: documents.constants.clone(),
            levels: Arc::default(),
            ..self.clone()
        }
    }

    /// Refuses a mapping that does not go with the index being one of time
    /// series.
    pub fn check_series(config: &IndexConfig) -> Result<()> {
        series::check(config).map(|_| ())
    }

    /// Refuses a mapping that documents have made grow if it cannot work.
    pub fn check_grown(config: &IndexConfig) -> Result<()> {
        series::check(config)?;
        Self::new(config).map(|_| ())
    }

    /// How new splits of this index are written. Documents are most of an
    /// index's size; the newer format packs them tighter.
    pub fn index_settings(&self) -> IndexSettings {
        match self.format {
            0 | 1 => IndexSettings::default(),
            _ => IndexSettings {
                docstore_compression: Compressor::Zstd(ZstdCompressor { compression_level: Some(3) }),
                docstore_blocksize: DOCSTORE_BLOCK_BYTES,
                ..IndexSettings::default()
            },
        }
    }

    /// Tantivy's tokenizers plus this index's analyzers. An index must be
    /// given these before documents are added to it.
    pub fn tokenizers(&self) -> &TokenizerManager {
        &self.tokenizers
    }

    /// The place among `fields` of what documents are indexed as.
    pub(crate) fn number(&self, name: &str) -> Option<usize> {
        self.names.get(name).copied()
    }

    /// Whether a runtime field has this name, also one with values of another
    /// index, whatever else does.
    pub(crate) fn is_hidden(&self, name: &str) -> bool {
        self.runtime.contains_key(name) || self.lookups.contains_key(name)
    }

    /// What the field that goes by `name` is called in documents. If a
    /// runtime field has that name for itself, this gives the wrong one to
    /// searches: they need [`own_name`](Self::own_name).
    pub(crate) fn given_name<'a>(&'a self, name: &'a str) -> &'a str {
        if self.others.is_empty() { name } else { self.others.get(name).map_or(name, String::as_str) }
    }

    /// The name of its own of the field that goes by `name`, unless a runtime
    /// field has taken it: then it is found by this one only.
    pub fn own_name<'a>(&'a self, name: &'a str) -> &'a str {
        let own = self.given_name(name);
        if self.is_hidden(name) || self.is_hidden(own) { name } else { own }
    }

    /// The names that fields go by besides their own, each with that.
    pub fn other_names(&self) -> impl Iterator<Item = (&str, &str)> {
        let names = self.others.iter().map(|(name, own)| (name.as_str(), own.as_str()));
        names.filter(|(name, _)| !self.is_hidden(name))
    }

    /// Whether `name` is not a field of documents itself, but goes for one.
    pub(crate) fn is_other_name(&self, name: &str) -> bool {
        !self.others.is_empty() && self.others.contains_key(name)
    }

    /// All there is to know about a field.
    pub fn mapped(&self, name: &str) -> Option<&MappedField> {
        let given = || self.indexed(name).filter(|_| !self.lookups.contains_key(name));
        self.runtime.get(name).or_else(given)
    }

    /// The same without regard to runtime fields.
    pub fn indexed(&self, name: &str) -> Option<&MappedField> {
        self.names.get(self.given_name(name)).map(|n| &self.fields[*n])
    }

    /// A field that has its values from another index.
    pub fn lookup(&self, name: &str) -> Option<&Arc<Lookup>> {
        self.lookups.get(name)
    }

    /// All of those.
    pub fn lookups(&self) -> impl Iterator<Item = (&String, &Arc<Lookup>)> {
        self.lookups.iter()
    }

    /// The fields of the schema that the values of a field go to.
    pub(crate) fn columns_of(&self, field: &MappedField) -> impl Iterator<Item = Field> + use<> {
        let with_keys = self.with_keys.get(&field.name).map(|holder| holder.field);
        [Some(field.field), field.upper, with_keys].into_iter().flatten()
    }

    /// A field of vectors.
    pub fn vector(&self, name: &str) -> Option<&VectorField> {
        let own = self.given_name(name);
        self.vectors.iter().find(|field| *field.name == *own).filter(|_| !self.is_hidden(name))
    }

    /// The fields of vectors, without those that runtime fields hide.
    pub fn vectors(&self) -> impl Iterator<Item = &VectorField> {
        self.vectors.iter().filter(|field| !self.is_hidden(&field.name))
    }

    /// Those that a name with `*` in it stands for, by every name they have.
    pub fn vectors_called<'a>(
        &'a self,
        pattern: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a VectorField)> {
        let own = self.vectors().map(|field| (&*field.name, field));
        self.by_every_name(pattern, own, |name| self.vector(name))
    }

    /// The fields of vectors in documents.
    pub fn given_vectors(&self) -> &[VectorField] {
        &self.vectors
    }

    /// A field with the same value in all documents.
    pub fn constant(&self, name: &str) -> Option<&ConstantField> {
        if self.constants.is_empty() || self.is_hidden(name) {
            return None;
        }
        let name = self.given_name(name);
        self.constants.iter().find(|field| field.name == name)
    }

    /// Those that `name` stands for when asking whether there is any value,
    /// as in [`within`](Self::within).
    pub fn constants_within<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a ConstantField> {
        let field = self.constant(name);
        let is_object = field.is_none() && !self.constants.is_empty() && self.mapped(name).is_none();
        let is_inside = move |other: &str| other.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'));
        let all = is_object.then(|| self.constants_called("*")).into_iter().flatten();
        let inside = all.filter(move |(other, field)| is_inside(other) && !field.is_sub_field());
        field.into_iter().chain(inside.map(|(_, field)| field))
    }

    /// Those that a name with `*` in it stands for, by every name they have.
    pub fn constants_called<'a>(
        &'a self,
        pattern: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a ConstantField)> {
        let own = self.constants.iter().map(|field| (field.name.as_str(), field));
        let own = own.filter(|(name, _)| !self.is_hidden(name));
        self.by_every_name(pattern, own, |name| self.constant(name))
    }

    /// Those of some fields that a name with `*` in it stands for, by every
    /// name they have. `own` are all of them by their own.
    fn by_every_name<'a, F: 'a>(
        &'a self,
        pattern: &'a str,
        own: impl Iterator<Item = (&'a str, &'a F)>,
        find: impl Fn(&'a str) -> Option<&'a F>,
    ) -> impl Iterator<Item = (&'a str, &'a F)> {
        let fits = move |name: &str| name == pattern || glob(pattern, name);
        let others = self.other_names().filter(move |(name, _)| fits(name));
        let others = others.filter_map(move |(name, _)| Some((name, find(name)?)));
        own.filter(move |(name, _)| fits(name)).chain(others)
    }

    /// A field of features.
    pub fn feature_field(&self, name: &str) -> Option<&FeatureField> {
        let own = self.given_name(name);
        self.features.iter().find(|field| *field.name == *own).filter(|_| !self.is_hidden(name))
    }

    /// The fields of features, without those that runtime fields hide.
    pub fn feature_fields(&self) -> impl Iterator<Item = &FeatureField> {
        self.features.iter().filter(|field| !self.is_hidden(&field.name))
    }

    /// Those that a name with `*` in it stands for, by every name they have.
    pub fn features_called<'a>(
        &'a self,
        pattern: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a FeatureField)> {
        let own = self.feature_fields().map(|field| (&*field.name, field));
        self.by_every_name(pattern, own, |name| self.feature_field(name))
    }

    /// The fields of features in documents.
    pub fn given_features(&self) -> &[FeatureField] {
        &self.features
    }

    /// A field of suggestions.
    pub fn completion(&self, name: &str) -> Option<&CompletionField> {
        let own = self.given_name(name);
        self.completions.iter().find(|field| *field.name == *own).filter(|_| !self.is_hidden(name))
    }

    /// Those that a name with `*` in it stands for, by every name they have.
    pub fn completions_called<'a>(
        &'a self,
        pattern: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a CompletionField)> {
        let own = self.completions().map(|field| (&*field.name, field));
        self.by_every_name(pattern, own, |name| self.completion(name))
    }

    /// The fields of suggestions, without those that runtime fields hide.
    pub fn completions(&self) -> impl Iterator<Item = &CompletionField> {
        self.completions.iter().filter(|field| !self.runtime.contains_key(&*field.name))
    }

    /// The type of a field that is held in a way of its own, and has neither
    /// a column nor values that can be looked up like those of others.
    pub fn special(&self, name: &str) -> Option<Kind> {
        let vector = || self.vector(name).map(|_| Kind::DenseVector);
        let feature = || Some(self.feature_field(name)?.options.kind);
        let completion = || self.completion(name).map(|_| Kind::Completion);
        self.lookup(name).map(|_| Kind::Lookup).or_else(vector).or_else(feature).or_else(completion)
    }

    /// The analyzer for queries on a text field, if it does not use the
    /// default one.
    pub fn search_analyzer(&self, name: &str) -> Option<&Analyzer> {
        self.mapped(name).and_then(|f| f.search_analyzer.as_ref().or(f.index_analyzer.as_ref()))
    }

    /// The name of what a query on the words of a field is analyzed by.
    /// Fields that share it have the same words.
    pub fn searched_as(&self, name: &str) -> &str {
        match self.mapped(name) {
            Some(field) if field.field_type != FieldType::Text && field.splits_queries => "whitespace",
            Some(field) if field.field_type != FieldType::Text => {
                field.searched_as.as_deref().unwrap_or("keyword")
            }
            Some(field) => field.searched_as.as_deref().unwrap_or("default"),
            None => "keyword",
        }
    }

    /// The same for phrases.
    pub fn quote_analyzer(&self, name: &str) -> Option<&Analyzer> {
        self.mapped(name).and_then(|f| f.search_quote_analyzer.as_ref()).or(self.search_analyzer(name))
    }

    /// An analyzer of this index, or a built-in one, for a query that names
    /// it.
    pub fn analyzer(&self, name: &str) -> Result<Analyzer> {
        self.registry.analyzer(name)
    }

    /// What the field's analyzer adds to each indexed word, which the index
    /// leaves out and queries make up for.
    pub fn index_expansion(&self, name: &str) -> Option<Expansion> {
        self.mapped(name)?.index_expansion()
    }

    /// The same for the analyzer its queries go through.
    pub fn search_expansion(&self, name: &str) -> Option<Expansion> {
        match self.mapped(name)?.part {
            Some(Part::Shingles(_)) => self.index_expansion(name),
            _ => self.search_analyzer(name).and_then(Analyzer::expansion),
        }
    }

    /// The analyzer a text field's documents were indexed with, if not the
    /// default one.
    pub fn index_analyzer(&self, name: &str) -> Option<&Analyzer> {
        self.mapped(name).and_then(|f| f.index_analyzer.as_ref())
    }

    pub fn normalizer(&self, name: &str) -> Option<&Analyzer> {
        self.mapped(name).and_then(|f| f.normalizer.as_ref())
    }

    /// The document key a field reads: its own name, or its parent's.
    pub fn source_key(&self, name: &str) -> Option<&str> {
        self.mapped(name).map(|f| f.source.as_str())
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn id_field(&self) -> Field {
        self.id
    }

    pub fn source_field(&self) -> Field {
        self.source
    }

    /// What is stored of the JSON of a document, to be returned as
    /// `_source`.
    pub fn kept_source(&self) -> &KeptSource {
        &self.kept_source
    }

    pub(crate) fn root(&self) -> &Node {
        &self.tree.root
    }

    /// The source of a document, if it is kept.
    pub fn source_of<'a>(&self, doc: &'a TantivyDocument) -> Option<&'a str> {
        doc.get_first(self.source).and_then(|value| value.as_str()).filter(|source| !source.is_empty())
    }

    /// The values that are held apart from the source: an object with a list
    /// for each field, by the name it is [stored as](MappedField::stored_as).
    pub fn held_apart<'a>(&self, doc: &'a TantivyDocument) -> Option<&'a str> {
        doc.get_all(self.source).nth(1).and_then(|value| value.as_str())
    }

    /// Whether there are fields whose values are [held apart](Self::held_apart).
    pub fn holds_apart(&self) -> bool {
        self.fields.iter().any(|field| field.held_apart)
    }

    /// The fields that a document has values for of which nothing is indexed.
    pub fn ignored(&self, doc: &TantivyDocument) -> Vec<String> {
        let Some(system) = &self.system else { return Vec::new() };
        doc.get_all(system.ignored).filter_map(|name| name.as_str().map(str::to_string)).collect()
    }

    /// `None` for an index from before they were kept.
    pub fn system_fields(&self) -> Option<SystemFields> {
        self.system
    }

    /// Whether, and where, documents may say that they stand for several.
    pub fn doc_count(&self) -> Option<Field> {
        self.doc_count
    }

    /// Records the place of a document among the operations of its commit.
    pub fn set_place(&self, doc: &mut TantivyDocument, place: u64) {
        if let Some(system) = &self.system {
            doc.add_u64(system.place, place);
        }
    }

    pub fn mode(&self) -> IndexMode {
        self.mode
    }

    pub fn hides_numbers(&self) -> bool {
        self.hides_numbers
    }

    /// Refuses to go by sequence numbers where they are not told.
    pub fn check_seq_no(&self) -> Result<(), Problem> {
        match self.hides_numbers {
            false => Ok(()),
            true => Err(Problem::bad(
                "illegal_argument_exception",
                "Cannot query field [_seq_no]: _seq_no cannot be queried when [index.disable_sequence_numbers] \
                 is [true]",
            )),
        }
    }

    /// What the index makes of the routing values of documents.
    pub fn routing(&self) -> &Routing {
        &self.routing
    }

    /// Records what a document is to be routed by.
    pub fn set_routing(&self, doc: &mut TantivyDocument, routing: &str) {
        if let Some(system) = &self.system {
            doc.add_text(system.routing, routing);
        }
    }

    /// The tantivy field and type for a field name.
    pub fn field(&self, name: &str) -> Option<(Field, FieldType)> {
        let system = |field: fn(&SystemFields) -> Field| self.system.as_ref().map(field);
        let field = match self.own_name(name) {
            ID_FIELD => Some(self.id),
            "_routing" => system(|s| s.routing),
            "_ignored" => system(|s| s.ignored),
            name => return self.mapped(name).map(|f| (f.field, f.field_type)),
        };
        field.map(|field| (field, FieldType::Keyword))
    }

    /// The fields that `name` stands for when asking whether there is any
    /// value: itself, or everything in the object of that name.
    pub fn within<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a MappedField> {
        let is_inside = move |other: &str| other.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'));
        let others = self.other_names().filter(move |(other, _)| is_inside(other));
        let others = others.filter_map(|(other, _)| self.indexed(other));
        let object = self.mapped(name).is_none().then(|| self.inside(name).chain(others));
        self.mapped(name).into_iter().chain(object.into_iter().flatten())
    }

    fn inside<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a MappedField> {
        let inside = move |field: &&MappedField| {
            !field.sub_field && field.name.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'))
        };
        self.all().filter(inside)
    }

    /// Whether there are fields whose names go on after `name`.
    pub fn has_within(&self, name: &str) -> bool {
        self.inside(name).next().is_some()
    }

    /// The mapped fields that a name with `*` in it stands for. They are not
    /// found by other names than their own.
    pub fn matching<'a>(&'a self, pattern: &'a str) -> impl Iterator<Item = &'a MappedField> {
        let own = || self.names.get(pattern).map(|n| &self.fields[*n]);
        let named = self.runtime.get(pattern).or_else(own);
        let matching = move |field: &&MappedField| ruskdb_common::glob(pattern, &field.name);
        let others = pattern.contains('*').then(|| self.all().filter(matching));
        named.into_iter().chain(others.into_iter().flatten())
    }

    /// The same by any name, each field once, with the name it has as in
    /// [`own_name`](Self::own_name). Where its own name fits, that is the one
    /// that counts, also if a runtime field has taken it.
    pub fn called<'a>(&'a self, pattern: &'a str) -> impl Iterator<Item = (&'a MappedField, &'a str)> {
        let others = self.other_names().filter(|(name, own)| glob(pattern, name) && !glob(pattern, own));
        let others: BTreeMap<&str, &str> = others.map(|(name, own)| (own, self.own_name(name))).collect();
        let others = others.into_iter().filter_map(|(own, name)| Some((self.indexed(own)?, name)));
        self.matching(pattern).map(|field| (field, field.name.as_str())).chain(others)
    }

    /// Every field there is, sub-fields included, by its own name.
    pub fn all(&self) -> impl Iterator<Item = &MappedField> {
        let hidden = |field: &&MappedField| self.is_hidden(&field.name);
        self.fields.iter().filter(move |field| !hidden(field)).chain(self.runtime.values())
    }

    /// Those that are made when they are asked for.
    pub fn runtime_fields(&self) -> impl Iterator<Item = &MappedField> {
        self.runtime.values()
    }

    /// Every `text` field that is not a sub-field, the default targets of a
    /// `query_string`.
    pub fn text_fields(&self) -> Vec<Field> {
        let text = self.all().filter(|f| f.field_type == FieldType::Text && !f.sub_field);
        text.filter(|f| f.indexed).map(|f| f.field).collect()
    }
}
