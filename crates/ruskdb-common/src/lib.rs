//! Shared types: errors, index configuration and mappings.
//!
//! Everything other crates need to agree on lives here, and nothing else.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0} already exists")]
    AlreadyExists(String),
    #[error("{0}")]
    InvalidRequest(String),
    /// No valid credentials were presented.
    #[error("{0}")]
    Unauthorized(String),
    /// The credentials are valid but do not allow the action.
    #[error("{0}")]
    Forbidden(String),
    /// The state of the index does not allow it (any more): a document that
    /// was to be created exists, or a concurrent writer got there first.
    #[error("{0}")]
    Conflict(String),
    /// Nothing is wrong with the request; it may succeed when repeated.
    #[error("{0}")]
    Unavailable(String),
    #[error("storage: {0}")]
    Storage(String),
    #[error("index: {0}")]
    Index(String),
    #[error("internal: {0}")]
    Internal(String),
}

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::InvalidRequest(msg.into())
    }
    pub fn internal(msg: impl std::fmt::Display) -> Self {
        Error::Internal(msg.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    /// Tokenized, scored full text.
    Text,
    /// Exact-match string, usable for sorting and aggregations.
    Keyword,
    #[serde(alias = "integer", alias = "short", alias = "byte")]
    Long,
    #[serde(alias = "float")]
    Double,
    Boolean,
    /// RFC 3339 string or epoch milliseconds.
    Date,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldMapping {
    #[serde(rename = "type")]
    pub field_type: FieldType,
    /// For text: the analyzer documents are indexed with, and queries are
    /// analyzed with unless `search_analyzer` names another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_analyzer: Option<String>,
    /// For keyword: applied to values and to query terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalizer: Option<String>,
    /// The same value indexed in other ways, queried as `field.name`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, FieldMapping>,
}

impl FieldMapping {
    pub fn new(field_type: FieldType) -> Self {
        Self { field_type, analyzer: None, search_analyzer: None, normalizer: None, fields: BTreeMap::new() }
    }
}

/// The `analysis` section of index settings, in Elasticsearch's shape. The
/// definitions are kept as written and built by `ruskdb-analysis`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnalysisConfig {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub analyzer: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub normalizer: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tokenizer: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filter: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub char_filter: BTreeMap<String, serde_json::Value>,
}

impl AnalysisConfig {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Field name to type, in Elasticsearch's `{"properties": {...}}` shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Mapping {
    #[serde(default)]
    pub properties: BTreeMap<String, FieldMapping>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexConfig {
    pub name: String,
    pub mapping: Mapping,
    /// Date field used to prune splits by time range. Optional.
    #[serde(default)]
    pub timestamp_field: Option<String>,
    /// How splits are laid out. An index keeps the format it was created
    /// with, since its splits are merged with each other. 1: the original.
    /// 2: documents compressed with zstd in larger blocks, keywords without
    /// length norms, keyword sub-fields without columns.
    #[serde(default = "original_format")]
    pub format: u32,
    /// Analyzers the mapping may name.
    #[serde(default, skip_serializing_if = "AnalysisConfig::is_empty")]
    pub analysis: AnalysisConfig,
}

/// The format given to new indexes.
pub const CURRENT_FORMAT: u32 = 2;

fn original_format() -> u32 {
    1
}

impl IndexConfig {
    pub fn validate(&self) -> Result<()> {
        if self.format > CURRENT_FORMAT {
            return Err(Error::invalid(format!(
                "index [{}] has format {}, newer than this version understands ({CURRENT_FORMAT})",
                self.name, self.format
            )));
        }
        validate_index_name(&self.name)?;
        for name in self.mapping.properties.keys() {
            if name.is_empty() || name.starts_with('_') {
                return Err(Error::invalid(format!(
                    "invalid field name [{name}]: must be non-empty and not start with '_'"
                )));
            }
        }
        if let Some(ts) = &self.timestamp_field {
            match self.mapping.properties.get(ts) {
                Some(f) if f.field_type == FieldType::Date => {}
                _ => {
                    return Err(Error::invalid(format!(
                        "timestamp_field [{ts}] must be a mapped date field"
                    )));
                }
            }
        }
        Ok(())
    }
}

pub fn validate_index_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && !name.starts_with(['_', '-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "invalid index name [{name}]: use lowercase letters, digits, '-', '_', '.'"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: serde_json::Value) -> IndexConfig {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn index_names() {
        for good in ["logs", "logs-2026.11.30", "a", "my_index1"] {
            assert!(validate_index_name(good).is_ok(), "{good}");
        }
        let too_long = "a".repeat(256);
        for bad in ["", "Logs", "_logs", "-logs", ".logs", "lo gs", "logs/x", "logs*", too_long.as_str()] {
            assert!(matches!(validate_index_name(bad), Err(Error::InvalidRequest(_))), "{bad}");
        }
    }

    #[test]
    fn mapping_uses_elasticsearch_shape_and_aliases() {
        let mapping: Mapping = serde_json::from_value(serde_json::json!({
            "properties": {
                "title": { "type": "text" },
                "tag": { "type": "keyword" },
                "n": { "type": "integer" },
                "score": { "type": "float" },
                "ok": { "type": "boolean" },
                "at": { "type": "date" },
            }
        }))
        .unwrap();
        let ty = |name: &str| mapping.properties[name].field_type;
        assert_eq!(ty("title"), FieldType::Text);
        assert_eq!(ty("tag"), FieldType::Keyword);
        assert_eq!(ty("n"), FieldType::Long);
        assert_eq!(ty("score"), FieldType::Double);
        assert_eq!(ty("ok"), FieldType::Boolean);
        assert_eq!(ty("at"), FieldType::Date);

        // Aliases normalise on the way out.
        let out = serde_json::to_value(&mapping).unwrap();
        assert_eq!(out["properties"]["n"]["type"], "long");
        assert_eq!(serde_json::from_value::<Mapping>(out).unwrap(), mapping);
    }

    #[test]
    fn unknown_field_type_is_rejected() {
        let result: Result<Mapping, _> =
            serde_json::from_value(serde_json::json!({ "properties": { "v": { "type": "dense_vector" } } }));
        assert!(result.is_err());
    }

    #[test]
    fn empty_mapping_defaults() {
        assert!(serde_json::from_str::<Mapping>("{}").unwrap().properties.is_empty());
    }

    #[test]
    fn config_validation() {
        let ok = config(serde_json::json!({
            "name": "logs",
            "mapping": { "properties": { "ts": { "type": "date" } } },
            "timestamp_field": "ts",
        }));
        assert!(ok.validate().is_ok());

        let mut unmapped = ok.clone();
        unmapped.timestamp_field = Some("missing".into());
        assert!(unmapped.validate().is_err());

        let wrong_type = config(serde_json::json!({
            "name": "logs",
            "mapping": { "properties": { "ts": { "type": "long" } } },
            "timestamp_field": "ts",
        }));
        assert!(wrong_type.validate().is_err());

        let reserved = config(serde_json::json!({
            "name": "logs",
            "mapping": { "properties": { "_id": { "type": "keyword" } } },
        }));
        assert!(reserved.validate().is_err());

        let bad_name = config(serde_json::json!({ "name": "LOGS", "mapping": {} }));
        assert!(bad_name.validate().is_err());
    }

    #[test]
    fn error_messages_name_the_subject() {
        assert_eq!(Error::NotFound("index [x]".into()).to_string(), "index [x] not found");
        assert_eq!(Error::AlreadyExists("index [x]".into()).to_string(), "index [x] already exists");
        assert_eq!(Error::invalid("bad").to_string(), "bad");
    }
}
