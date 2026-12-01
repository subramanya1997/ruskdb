//! Turns an index mapping into a tantivy schema, and JSON into documents.

use std::collections::BTreeSet;

use ruskdb_common::{Error, FieldType, IndexConfig, Result};
use serde_json::Value;
use tantivy::schema::{
    DateOptions, DateTimePrecision, FAST, Field, INDEXED, STORED, STRING, Schema, TEXT, TextOptions,
};
use tantivy::{DateTime, TantivyDocument};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const ID_FIELD: &str = "_id";
pub const SOURCE_FIELD: &str = "_source";

struct MappedField {
    name: String,
    field_type: FieldType,
    field: Field,
}

pub struct DocMapper {
    schema: Schema,
    id: Field,
    source: Field,
    fields: Vec<MappedField>,
    timestamp: Option<Field>,
}

impl DocMapper {
    pub fn new(config: &IndexConfig) -> Result<Self> {
        config.validate()?;
        let mut builder = Schema::builder();
        let id = builder.add_text_field(ID_FIELD, STRING | STORED);
        // The original JSON, returned verbatim in hits. Stored, not indexed.
        let source = builder.add_text_field(SOURCE_FIELD, TextOptions::default().set_stored());
        let mut fields = Vec::new();
        for (name, mapping) in &config.mapping.properties {
            let field = match mapping.field_type {
                FieldType::Text => builder.add_text_field(name, TEXT),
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
            fields.push(MappedField { name: name.clone(), field_type: mapping.field_type, field });
        }
        let timestamp = config
            .timestamp_field
            .as_ref()
            .and_then(|ts| fields.iter().find(|f| &f.name == ts))
            .map(|f| f.field);
        Ok(Self { schema: builder.build(), id, source, fields, timestamp })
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

    /// Every mapped field with its type, in name order.
    pub fn fields(&self) -> impl Iterator<Item = (&str, FieldType)> {
        self.fields.iter().map(|f| (f.name.as_str(), f.field_type))
    }

    /// Every `text` field, the default targets of a `query_string`.
    pub fn text_fields(&self) -> Vec<Field> {
        self.fields.iter().filter(|f| f.field_type == FieldType::Text).map(|f| f.field).collect()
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
        for mapped in &self.fields {
            // A literal key wins over a dotted path into nested objects.
            let found = object
                .get(&mapped.name)
                .or_else(|| mapped.name.contains('.').then(|| lookup_path(value, &mapped.name)).flatten());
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
            FieldType::Text | FieldType::Keyword => match v {
                Value::String(s) => doc.add_text(mapped.field, s),
                Value::Number(n) => doc.add_text(mapped.field, n.to_string()),
                Value::Bool(b) => doc.add_text(mapped.field, b.to_string()),
                _ => return Err(bad("text")),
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
        let properties = [("active".to_string(), FieldMapping { field_type: FieldType::Boolean })].into();
        let config =
            IndexConfig { name: "products".into(), mapping: Mapping { properties }, timestamp_field: None };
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
