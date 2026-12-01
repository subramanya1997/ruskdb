//! Turns an index mapping into a tantivy schema, and JSON into documents.

use std::collections::{BTreeSet, HashMap};

use ruskdb_analysis::{Analyzer, Expansion, Registry, TantivyAnalyzer};
use ruskdb_common::{Error, FieldMapping, FieldType, IndexConfig, Result};
use serde_json::Value;
use tantivy::IndexSettings;
use tantivy::schema::{
    DateOptions, DateTimePrecision, FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TEXT,
    TextFieldIndexing, TextOptions,
};
use tantivy::store::{Compressor, ZstdCompressor};
use tantivy::tokenizer::TokenizerManager;
use tantivy::{DateTime, TantivyDocument};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const ID_FIELD: &str = "_id";
pub const SOURCE_FIELD: &str = "_source";

/// Documents are compressed together in blocks of this size. Larger blocks
/// compress better, since similar documents share more, and cost more to
/// open for each hit.
const DOCSTORE_BLOCK_BYTES: usize = 32 << 10;

struct MappedField {
    name: String,
    /// The key of the document this field reads. A sub-field (`title.raw`)
    /// reads its parent's.
    source: String,
    sub_field: bool,
    field_type: FieldType,
    /// Where the values are indexed. Fields that read the same key and
    /// index it the same way share one.
    field: Field,
    /// False for a field that shares another's storage: the other one adds
    /// the values.
    owner: bool,
    /// For text with an analyzer of its own.
    index_analyzer: Option<Analyzer>,
    /// For text whose queries are analyzed differently from its documents.
    search_analyzer: Option<Analyzer>,
    /// For keywords.
    normalizer: Option<Analyzer>,
}

pub struct DocMapper {
    schema: Schema,
    id: Field,
    source: Field,
    fields: Vec<MappedField>,
    timestamp: Option<Field>,
    tokenizers: TokenizerManager,
    format: u32,
}

/// The name an analyzer is registered under with tantivy.
fn tokenizer_name(field: &str) -> String {
    format!("ruskdb:{field}")
}

impl DocMapper {
    pub fn new(config: &IndexConfig) -> Result<Self> {
        config.validate()?;
        let lean = config.format >= 2;
        let registry = Registry::new(&config.analysis)?;
        let tokenizers = TokenizerManager::default();
        let mut builder = Schema::builder();
        let id = builder.add_text_field(ID_FIELD, STRING | STORED);
        // The original JSON, returned verbatim in hits. Stored, not indexed.
        let source = builder.add_text_field(SOURCE_FIELD, TextOptions::default().set_stored());
        let mut fields: Vec<MappedField> = Vec::new();
        // (document key, how it is indexed) to the field that holds it.
        let mut stored: HashMap<(String, String), Field> = HashMap::new();
        let mut add = |name: &str, source: &str, sub_field: bool, mapping: &FieldMapping| -> Result<()> {
            let misplaced = |option: &str, wanted: &str| {
                Error::invalid(format!("field [{name}]: [{option}] is only for {wanted} fields"))
            };
            let text = mapping.field_type == FieldType::Text;
            if !text && (mapping.analyzer.is_some() || mapping.search_analyzer.is_some()) {
                return Err(misplaced("analyzer", "text"));
            }
            if mapping.normalizer.is_some() && mapping.field_type != FieldType::Keyword {
                return Err(misplaced("normalizer", "keyword"));
            }
            let in_field = |e: Error| Error::invalid(format!("field [{name}]: {e}"));
            let index_analyzer =
                mapping.analyzer.as_deref().map(|a| registry.analyzer(a)).transpose().map_err(in_field)?;
            let search_analyzer = mapping
                .search_analyzer
                .as_deref()
                .map(|a| registry.analyzer(a))
                .transpose()
                .map_err(in_field)?;
            let normalizer = mapping
                .normalizer
                .as_deref()
                .map(|n| registry.normalizer(n))
                .transpose()
                .map_err(in_field)?;
            // Text sub-fields that differ only in how queries are analyzed,
            // or only by a final shingle or prefix filter, index the same
            // words: one copy serves them all.
            let shared_as = match (mapping.field_type, &index_analyzer) {
                (FieldType::Text, Some(analyzer)) => Some(format!("text:{}", analyzer.identity())),
                (FieldType::Text, None) => Some("text".to_string()),
                _ => None,
            };
            let existing = shared_as.as_ref().and_then(|how| stored.get(&(source.to_string(), how.clone())));
            let (field, owner) = match existing {
                Some(field) => (*field, false),
                None => {
                    let field = match mapping.field_type {
                        FieldType::Text => match &index_analyzer {
                            Some(analyzer) => {
                                let registered = tokenizer_name(name);
                                tokenizers.register(&registered, TantivyAnalyzer(analyzer.clone()));
                                // A value analyzed whole (a part number
                                // and its pieces) has no word order and
                                // no length to weigh.
                                let whole = lean && analyzer.single_position();
                                let indexing = TextFieldIndexing::default()
                                    .set_tokenizer(&registered)
                                    .set_fieldnorms(!whole)
                                    .set_index_option(match whole {
                                        true => IndexRecordOption::WithFreqs,
                                        false => IndexRecordOption::WithFreqsAndPositions,
                                    });
                                builder.add_text_field(
                                    name,
                                    TextOptions::default().set_indexing_options(indexing),
                                )
                            }
                            None => builder.add_text_field(name, TEXT),
                        },
                        // Keywords are matched whole: their length is
                        // always one, so recording it per document is
                        // waste. Sub-fields are for searching; sorting and
                        // aggregating use the field itself.
                        FieldType::Keyword if lean => {
                            let indexing = TextFieldIndexing::default()
                                .set_tokenizer("raw")
                                .set_index_option(IndexRecordOption::Basic)
                                .set_fieldnorms(false);
                            let options = TextOptions::default().set_indexing_options(indexing);
                            builder.add_text_field(name, if sub_field { options } else { options | FAST })
                        }
                        FieldType::Keyword => builder.add_text_field(name, STRING | FAST),
                        FieldType::Long => builder.add_i64_field(name, INDEXED | FAST),
                        FieldType::Double => builder.add_f64_field(name, INDEXED | FAST),
                        FieldType::Boolean => builder.add_bool_field(name, INDEXED | FAST),
                        FieldType::Date => builder.add_date_field(
                            name,
                            DateOptions::default()
                                .set_indexed()
                                .set_fast()
                                .set_precision(DateTimePrecision::Milliseconds),
                        ),
                    };
                    if let Some(how) = shared_as {
                        stored.insert((source.to_string(), how), field);
                    }
                    (field, true)
                }
            };
            fields.push(MappedField {
                name: name.to_string(),
                source: source.to_string(),
                sub_field,
                field_type: mapping.field_type,
                field,
                owner,
                index_analyzer,
                search_analyzer,
                normalizer,
            });
            Ok(())
        };
        for (name, mapping) in &config.mapping.properties {
            add(name, name, false, mapping)?;
            for (sub, sub_mapping) in &mapping.fields {
                if sub.is_empty() || sub.contains('.') || !sub_mapping.fields.is_empty() {
                    return Err(Error::invalid(format!(
                        "field [{name}]: sub-field [{sub}] must have a plain name and no sub-fields of its own"
                    )));
                }
                add(&format!("{name}.{sub}"), name, true, sub_mapping)?;
            }
        }
        let timestamp = config
            .timestamp_field
            .as_ref()
            .and_then(|ts| fields.iter().find(|f| &f.name == ts))
            .map(|f| f.field);
        Ok(Self { schema: builder.build(), id, source, fields, timestamp, tokenizers, format: config.format })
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

    fn mapped(&self, name: &str) -> Option<&MappedField> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// The analyzer for queries on a text field, if it does not use the
    /// default one.
    pub fn search_analyzer(&self, name: &str) -> Option<&Analyzer> {
        self.mapped(name).and_then(|f| f.search_analyzer.as_ref().or(f.index_analyzer.as_ref()))
    }

    /// What the field's analyzer adds to each indexed word, which the index
    /// leaves out and queries make up for.
    pub fn index_expansion(&self, name: &str) -> Option<Expansion> {
        self.index_analyzer(name).and_then(Analyzer::expansion)
    }

    /// The same for the analyzer its queries go through.
    pub fn search_expansion(&self, name: &str) -> Option<Expansion> {
        self.search_analyzer(name).and_then(Analyzer::expansion)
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

    /// The tantivy field and mapped type for a field name.
    pub fn field(&self, name: &str) -> Option<(Field, FieldType)> {
        if name == ID_FIELD {
            return Some((self.id, FieldType::Keyword));
        }
        self.fields.iter().find(|f| f.name == name).map(|f| (f.field, f.field_type))
    }

    /// Every mapped field, sub-fields included, with its type and whether
    /// it is a sub-field.
    pub fn fields(&self) -> impl Iterator<Item = (&str, FieldType, bool)> {
        self.fields.iter().map(|f| (f.name.as_str(), f.field_type, f.sub_field))
    }

    /// Every top-level `text` field, the default targets of a `query_string`.
    pub fn text_fields(&self) -> Vec<Field> {
        self.fields
            .iter()
            .filter(|f| f.field_type == FieldType::Text && !f.sub_field)
            .map(|f| f.field)
            .collect()
    }

    /// Builds a document. `raw` is the JSON text `value` was parsed from; it
    /// is stored as `_source`. Also returns the timestamp in microseconds if
    /// the index has a timestamp field and the document carries it.
    pub fn build(&self, id: &str, raw: &str, value: &Value) -> Result<(TantivyDocument, Option<i64>)> {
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
    ) -> Result<(TantivyDocument, Option<i64>)> {
        let Value::Object(object) = value else {
            return Err(Error::invalid("document must be a JSON object"));
        };
        let mut doc = TantivyDocument::new();
        doc.add_text(self.id, id);
        doc.add_text(self.source, raw);
        let mut timestamp = None;
        for mapped in self.fields.iter().filter(|f| f.owner) {
            // A literal key wins over a dotted path into nested objects.
            let found = object.get(&mapped.source).or_else(|| {
                mapped.source.contains('.').then(|| lookup_path(value, &mapped.source)).flatten()
            });
            let Some(found) = found else { continue };
            let mut add = |v: &Value| -> Result<()> {
                if let Some(ts) = self.add_value(&mut doc, mapped, v)?
                    && Some(mapped.field) == self.timestamp
                {
                    timestamp = Some(ts);
                }
                Ok(())
            };
            match found {
                Value::Null => {}
                Value::Array(items) => {
                    let mut count = 0;
                    for item in items.iter().filter(|v| !v.is_null()) {
                        add(item)?;
                        count += 1;
                    }
                    if count > 1 && !multi_valued.contains(&mapped.name) {
                        multi_valued.insert(mapped.name.clone());
                    }
                }
                other => add(other)?,
            }
        }
        Ok((doc, timestamp))
    }

    /// Adds one value. Returns the microsecond timestamp for date fields.
    fn add_value(&self, doc: &mut TantivyDocument, mapped: &MappedField, v: &Value) -> Result<Option<i64>> {
        let bad = |expected: &str| {
            Error::invalid(format!("failed to parse field [{}] of type [{expected}]: value {v}", mapped.name))
        };
        match mapped.field_type {
            FieldType::Text | FieldType::Keyword => match (v, &mapped.normalizer) {
                (Value::String(s), Some(normalizer)) => doc.add_text(mapped.field, normalizer.normalize(s)),
                _ => match v {
                    Value::String(s) => doc.add_text(mapped.field, s),
                    Value::Number(n) => doc.add_text(mapped.field, n.to_string()),
                    Value::Bool(b) => doc.add_text(mapped.field, b.to_string()),
                    _ => return Err(bad("text")),
                },
            },
            FieldType::Long => {
                let n = match v {
                    Value::Number(n) => {
                        n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
                    }
                    Value::String(s) => s.parse().ok(),
                    _ => None,
                };
                doc.add_i64(mapped.field, n.ok_or_else(|| bad("long"))?);
            }
            FieldType::Double => {
                let n = match v {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.parse().ok(),
                    _ => None,
                };
                doc.add_f64(mapped.field, n.ok_or_else(|| bad("double"))?);
            }
            FieldType::Boolean => {
                let b = match v {
                    Value::Bool(b) => Some(*b),
                    Value::String(s) if s == "true" => Some(true),
                    // An empty string is false, as in Elasticsearch.
                    Value::String(s) if s == "false" || s.is_empty() => Some(false),
                    _ => None,
                };
                doc.add_bool(mapped.field, b.ok_or_else(|| bad("boolean"))?);
            }
            FieldType::Date => {
                let micros = parse_date_micros(v).ok_or_else(|| bad("date"))?;
                doc.add_date(mapped.field, DateTime::from_timestamp_micros(micros));
                return Ok(Some(micros));
            }
        }
        Ok(None)
    }
}

/// An RFC 3339 string, or a number of epoch milliseconds, as microseconds.
pub fn parse_date_micros(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => match OffsetDateTime::parse(s, &Rfc3339) {
            Ok(t) => i64::try_from(t.unix_timestamp_nanos() / 1000).ok(),
            Err(_) => s.parse::<i64>().ok()?.checked_mul(1000),
        },
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?.checked_mul(1000),
        _ => None,
    }
}

fn lookup_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, key| v.get(key))
}

#[cfg(test)]
mod tests {
    use ruskdb_common::{FieldMapping, Mapping};
    use serde_json::json;

    use super::*;

    #[test]
    fn booleans_accept_what_elasticsearch_accepts() {
        let properties = [("active".to_string(), FieldMapping::new(FieldType::Boolean))].into();
        let config = IndexConfig {
            name: "products".into(),
            mapping: Mapping { properties },
            ..IndexConfig::default()
        };
        let mapper = DocMapper::new(&config).unwrap();
        for value in [json!(true), json!(false), json!("true"), json!("false"), json!(""), json!(null)] {
            let doc = json!({ "active": value });
            assert!(mapper.build("1", &doc.to_string(), &doc).is_ok(), "{value}");
        }
        for value in [json!("yes"), json!(1)] {
            let doc = json!({ "active": value });
            assert!(mapper.build("1", &doc.to_string(), &doc).is_err(), "{value}");
        }
    }
}
