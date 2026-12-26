//! Shared types: errors, index configuration and mappings.
//!
//! Everything other crates need to agree on lives here, and nothing else.

mod completion;
mod constant;
mod error;
mod features;
mod fields;
mod glob;
mod kind;
mod mapping;
mod mode;
pub mod murmur3;
mod names;
mod nested;
mod routing;
mod runtime;
mod script;
mod shape;
mod source;
mod synonyms;
mod vectors;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use completion::{CompletionOptions, Context, ContextKind, letters_of};
pub use constant::MOST_CONSTANT_BYTES;
pub use error::{Cause, Detail, Error, FailedShard, Problem, Result};
pub use features::{FeatureOptions, Pruning};
pub use fields::Fields;
pub use glob::glob;
pub use kind::{FieldType, Kind, mapping_error};
pub use mapping::{
    DOC_COUNT, Dynamic, FieldMapping, Leaf, METADATA, Mapping, NewFields, Part, TIMESTAMP, arrange, java_text,
};
pub use mode::{IndexMode, MODE_FIELD};
pub use names::{is_blank, is_whitespace, only_a_name, path_of};
pub use nested::NestedPath;
pub use routing::Routing;
pub use runtime::{is_runtime_type, settle_runtime};
pub use script::{MetricScripts, ScriptSource, StoredScripts};
pub use shape::{flag, flag_text, names, parsing, token, unknown_key};
pub use source::{KeptSource, SourceFilter, check_mode};
pub use synonyms::{SynonymRules, SynonymVersion};
pub use vectors::DenseVector;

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
    /// length norms, keyword sub-fields without columns. 3: mappings that
    /// grow, with fields kept in `field_order`; columns for keyword
    /// sub-fields; fields for what is known about a document besides its
    /// source.
    #[serde(default = "original_format")]
    pub format: u32,
    /// Analyzers the mapping may name.
    #[serde(default, skip_serializing_if = "AnalysisConfig::is_empty")]
    pub analysis: AnalysisConfig,
    /// Every field that holds values in the order they came to the mapping,
    /// which is their order in a split. New ones go to the end, so an older
    /// split differs from a newer one only in having fewer. Unused before
    /// format 3, where they are ordered by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_order: Vec<String>,
    /// Settings as they were given, by their full name without `index.`.
    /// `analysis` is not among them.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
    #[serde(default)]
    pub created_at_ms: u64,
    /// Neither read nor written until it is opened again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
    /// The sets of synonyms that its analyzers name, in the version that
    /// searches use. One that is not here did not exist when it was looked
    /// for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub synonym_sets: BTreeMap<String, SynonymVersion>,
    /// Why the index cannot be used, although it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unusable: Option<String>,
}

/// The format given to new indexes.
pub const CURRENT_FORMAT: u32 = 3;

/// Fields an index may have unless its settings say otherwise.
const MAX_FIELDS: u64 = 1000;

/// Objects within objects, unless the index says otherwise.
const MAX_DEPTH: u64 = 20;

/// Fields of type `nested`, and objects in those of a document, unless the
/// index says otherwise.
const MAX_NESTED_PATHS: u64 = 100;
const MAX_NESTED_OBJECTS: u64 = 10_000;

/// Largest the full names of all fields may be together.
const MAX_NAMES_BYTES: usize = 4 << 20;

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
        if let Some(ts) = &self.timestamp_field {
            match self.mapping.get(ts) {
                Some(f) if f.kind.field_type() == Some(FieldType::Date) => {}
                _ => {
                    return Err(Error::invalid(format!(
                        "timestamp_field [{ts}] must be a mapped date field"
                    )));
                }
            }
        }
        // What templates say has only been looked at by itself.
        self.mapping.check_names()
    }

    /// Whether fields can be added to the mapping.
    pub fn can_grow(&self) -> bool {
        self.format >= 3
    }

    /// What becomes of unmapped fields where the mapping does not say.
    pub fn dynamic(&self) -> Dynamic {
        let default = if self.can_grow() { Dynamic::True } else { Dynamic::False };
        self.mapping.dynamic().unwrap_or(default)
    }

    /// Gives fields that have no place in the order yet one at its end. To be
    /// called whenever the mapping has changed.
    pub fn settle(&mut self) {
        if !self.can_grow() {
            return;
        }
        let known: HashSet<&str> = self.field_order.iter().map(String::as_str).collect();
        let new: Vec<String> = self.mapping.leaves().into_iter().map(|leaf| leaf.path).collect();
        let new: Vec<String> = new.into_iter().filter(|path| !known.contains(path.as_str())).collect();
        self.field_order.extend(new);
    }

    /// A setting that is a number, however it was written.
    pub fn number(&self, name: &str) -> Option<u64> {
        let value = self.settings.get(name)?;
        value.as_u64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    }

    /// Whether a setting that is on or off is on.
    pub fn is_set(&self, setting: &str) -> bool {
        match self.setting(setting).as_deref() {
            Some(Value::String(value)) => value == "true",
            Some(value) => value == &Value::Bool(true),
            None => false,
        }
    }

    /// Whether the index keeps the sequence numbers of its documents to
    /// itself. It has them all the same.
    pub fn hides_numbers(&self) -> bool {
        self.is_set("disable_sequence_numbers")
    }

    /// Whether patterns pass it over.
    pub fn is_hidden(&self) -> bool {
        self.is_set("hidden")
    }

    pub fn max_fields(&self) -> u64 {
        self.number("mapping.total_fields.limit").unwrap_or(MAX_FIELDS)
    }

    /// Objects that may be in the lists of one document.
    pub fn max_listed_objects(&self) -> u64 {
        // Indexes from before there was a limit keep taking what they took.
        let usual = if self.format >= 3 { 50_000 } else { u64::MAX };
        self.number("mapping.array_objects.limit").unwrap_or(usual)
    }

    /// Fields of type `nested` that a mapping may have.
    pub fn max_nested_paths(&self) -> u64 {
        self.number("mapping.nested_fields.limit").unwrap_or(MAX_NESTED_PATHS)
    }

    /// Objects in fields of type `nested` that a document may have.
    pub fn max_nested_objects(&self) -> u64 {
        self.number("mapping.nested_objects.limit").unwrap_or(MAX_NESTED_OBJECTS)
    }

    /// Characters that the name of a field may have, if that is limited.
    pub fn max_name(&self) -> Option<u64> {
        self.number("mapping.field_name_length.limit")
    }

    /// Objects within objects that a mapping may have, with the field in the
    /// innermost.
    pub fn max_depth(&self) -> u64 {
        self.number("mapping.depth.limit").unwrap_or(MAX_DEPTH).min(mapping::DEEPEST as u64)
    }

    /// Refuses a mapping that is too deep or has names that are too long. To
    /// be called for what is given, not for what there is already: the limits
    /// may have been others then.
    pub fn check_shape(&self, mapping: &Mapping) -> Result<()> {
        fn check(fields: &BTreeMap<String, FieldMapping>, max: u64) -> Result<()> {
            for (name, field) in fields {
                if name_length(name) > max {
                    let problem = name_too_long(name, max);
                    let reason = format!("Failed to parse mapping: {}", problem.reason);
                    return Err(Problem::bad("mapper_parsing_exception", reason).because(problem).into());
                }
                check(&field.properties, max)?;
                check(&field.fields, max)?;
            }
            Ok(())
        }
        if mapping.depth() as u64 > self.max_depth() {
            return Err(mapping::in_mapping(mapping::too_deep(self.max_depth())));
        }
        mapping.check_nested(self.max_nested_paths()).map_err(mapping::in_mapping)?;
        self.max_name().map_or(Ok(()), |max| check(&mapping.properties, max))
    }

    /// Whether fields with longer names are left out where they are not
    /// mapped, rather than refused.
    pub fn ignores_long_names(&self) -> bool {
        self.is_set("mapping.field_name_length.ignore_dynamic_beyond_limit")
    }

    /// How many more fields documents can bring, if those beyond the limit are
    /// left out rather than refused.
    pub fn room(&self) -> Option<usize> {
        let leaves_out = self.is_set("mapping.total_fields.ignore_dynamic_beyond_limit");
        leaves_out.then(|| (self.max_fields() as usize).saturating_sub(self.mapping.num_fields()))
    }

    /// Adds `new` to the mapping. Returns whether that changed anything.
    pub fn grow(&mut self, new: &Mapping) -> Result<bool> {
        self.check_shape(new)?;
        routing::check_change(&self.mapping, new)?;
        let mut new = new.clone();
        new.settle_elements(self.mode().element());
        let mut mapping = self.mapping.clone();
        mapping.merge(&new)?;
        if mapping == self.mapping {
            return Ok(false);
        }
        self.replace_mapping(mapping).map(|()| true)
    }

    /// Adds fields found in documents, unless they have been added in the
    /// meantime. Returns whether that changed anything. It is a conflict if
    /// there is less room for them than when they were found.
    pub fn discover(&mut self, fields: &NewFields) -> Result<bool> {
        if fields.properties.contains_key(DOC_COUNT) {
            // A column that no mapping shows.
            let mut others = fields.clone();
            others.properties.remove(DOC_COUNT);
            let grown = self.discover(&others)?;
            let is_new = !self.field_order.iter().any(|name| name == DOC_COUNT);
            if is_new {
                self.field_order.push(DOC_COUNT.to_string());
            }
            return Ok(grown || is_new);
        }
        if !self.mapping.lacks(fields) {
            return Ok(false);
        }
        let mut mapping = self.mapping.clone();
        mapping.add_missing(fields);
        if self.room().is_some() && mapping.num_fields() as u64 > self.max_fields() {
            return Err(Error::Conflict("other fields were added first".into()));
        }
        self.replace_mapping(mapping).map(|()| true)
    }

    /// Has times that cannot be read refused where every document needs one,
    /// also if other fields leave out what they cannot read.
    pub fn settle_time(&mut self) {
        if self.mapping.wants_timestamp() && self.is_set("mapping.ignore_malformed") {
            let time = self.mapping.properties.get_mut(TIMESTAMP);
            if let Some(time) = time.filter(|time| matches!(time.kind, Kind::Date | Kind::DateNanos)) {
                time.options.entry("ignore_malformed").or_insert(Value::Bool(false));
            }
        }
    }

    fn replace_mapping(&mut self, mapping: Mapping) -> Result<()> {
        if !self.can_grow() {
            return Err(Error::invalid(format!(
                "index [{}] was created by a version of RuskDB whose mappings cannot change; load its documents \
                 into a new index",
                self.name
            )));
        }
        let limit = self.max_fields();
        if mapping.num_fields() > self.mapping.num_fields() && mapping.num_fields() as u64 > limit {
            let reason = format!("Limit of total fields [{limit}] has been exceeded");
            return Err(Problem::bad("illegal_argument_exception", reason).into());
        }
        if mapping.nested().len() > self.mapping.nested().len() {
            mapping.check_nested(self.max_nested_paths())?;
        }
        // The mapping is written anew with each commit, and every node holds
        // it. Elasticsearch has no such limit.
        let names = |mapping: &Mapping| {
            let own = mapping.leaves().iter().map(|leaf| leaf.path.len()).sum::<usize>();
            own + mapping.other_names().iter().map(|(name, path)| name.len() + path.len()).sum::<usize>()
        };
        let now = names(&mapping);
        if now > MAX_NAMES_BYTES && now > names(&self.mapping) {
            let most = MAX_NAMES_BYTES >> 20;
            let reason = format!("The names of all fields together are longer than {most} MiB");
            return Err(Problem::bad("illegal_argument_exception", reason).into());
        }
        mapping.check_names()?;
        self.mapping = mapping;
        self.settle_time();
        self.settle();
        Ok(())
    }
}

/// The length of a name, counted the way Java does.
pub fn name_length(name: &str) -> u64 {
    name.encode_utf16().count() as u64
}

pub fn name_too_long(name: &str, max: u64) -> Problem {
    let reason = format!("Field name [{name}] is longer than the limit of [{max}] characters");
    Problem::bad("mapper_parsing_exception", reason)
}

/// As much as file systems let a folder have.
const LONGEST_FOLDER: usize = 255;

/// The folder that holds the files of an index, in the bucket and on disk.
/// Letters, digits, `-`, `_` and `.` stand for themselves and every other
/// byte is written as `=` and two hexadecimal digits. So is a dot at the
/// start, since many programs pass over files whose names begin with one.
/// Two names never get the same folder, not even where case or Unicode
/// normalization make no difference.
pub fn index_folder(name: &str) -> Cow<'_, str> {
    let is_plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.');
    if name.bytes().all(is_plain) && !name.starts_with('.') {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len() * 3);
    for (i, b) in name.bytes().enumerate() {
        match is_plain(b) && (i > 0 || b != b'.') {
            true => out.push(b.into()),
            false => {
                let _ = write!(out, "={b:02x}");
            }
        }
    }
    Cow::Owned(out)
}

/// The index whose files are in a folder, if it is one of an index.
pub fn index_in_folder(folder: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(folder.len());
    let mut parts = folder.split('=');
    bytes.extend_from_slice(parts.next()?.as_bytes());
    for part in parts {
        let digits = part.get(..2)?;
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        bytes.extend_from_slice(&part.as_bytes()[2..]);
    }
    let name = String::from_utf8(bytes).ok()?;
    // Only as it would have been written.
    (index_folder(&name) == folder && validate_index_name(&name).is_ok()).then_some(name)
}

pub fn validate_index_name(name: &str) -> Result<()> {
    const REFUSED: &str = r#" "*,/<>?\|"#;
    let must = if name.is_empty() {
        "must not be empty".to_string()
    } else if name.chars().any(|c| REFUSED.contains(c)) {
        let refused = REFUSED.chars().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(",");
        format!("must not contain the following characters [{refused}]")
    } else if let Some(c) = name.chars().find(|c| matches!(c, '#' | ':')) {
        format!("must not contain '{c}'")
    } else if name.starts_with(['_', '-', '+']) {
        "must not start with '_', '-', or '+'".into()
    } else if name.len() > 255 {
        format!("index name is too long, ({} > 255)", name.len())
    } else if matches!(name, "." | "..") {
        "must not be '.' or '..'".into()
    } else if name.chars().any(char::is_uppercase) {
        "must be lowercase".into()
    } else if name.chars().any(char::is_control) {
        // Stricter than Elasticsearch.
        "must not contain control characters".into()
    } else if index_folder(name).len() > LONGEST_FOLDER {
        format!("index name is too long, it takes more than {LONGEST_FOLDER} bytes to write in ASCII")
    } else {
        return Ok(());
    };
    Err(Problem::bad("invalid_index_name_exception", format!("Invalid index name [{name}], {must}"))
        .with("index_uuid", "_na_")
        .with("index", name)
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: serde_json::Value) -> IndexConfig {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn index_names() {
        for (good, folder) in [
            ("logs", "logs"),
            ("logs-2026.11.30", "logs-2026.11.30"),
            ("my_index1", "my_index1"),
            ("test-中", "test-=e4=b8=ad"),
            // The same to a reader and to some file systems.
            ("\u{e9}", "=c3=a9"),
            ("e\u{301}", "e=cc=81"),
            ("a=2fb", "a=3d2fb"),
            ("%2e%2e", "=252e=252e"),
            (".logs", "=2elogs"),
            ("...", "=2e.."),
        ] {
            assert!(validate_index_name(good).is_ok(), "{good}");
            assert_eq!(index_folder(good), folder);
            assert_eq!(index_in_folder(folder).as_deref(), Some(good));
        }
        for other in [
            "", "..", "a=2Fb", "a=2fb", "a=61", "a=", "a=e4", "é", "Logs", "a=2", "a=+f", "=2e=2e", "=2e.",
            "=2e", ".logs",
        ] {
            assert_eq!(index_in_folder(other), None, "{other}");
        }
        let too_long = "a".repeat(256);
        let too_long_in_ascii = "中".repeat(29);
        for bad in [
            "",
            "Logs",
            "É",
            "_logs",
            "-logs",
            ".",
            "..",
            "lo gs",
            "logs/x",
            "logs*",
            "lo\0gs",
            "a:b",
            &too_long,
            &too_long_in_ascii,
        ] {
            assert!(
                validate_index_name(bad).unwrap_err().to_string().starts_with("Invalid index name"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_growing_mapping_keeps_the_order_of_its_fields() {
        let mut index = config(serde_json::json!({
            "name": "parts", "format": 3,
            "mapping": { "properties": { "b": { "type": "keyword" }, "d": { "type": "long" } } },
        }));
        index.settle();
        assert_eq!(index.field_order, ["b", "d"]);
        let more = |json| Mapping::from_request(&serde_json::json!({ "properties": json })).unwrap();
        assert!(index.grow(&more(serde_json::json!({ "a": { "type": "date" } }))).unwrap());
        assert!(
            index
                .grow(&more(serde_json::json!({ "c.x": { "type": "ip" }, "b": { "type": "keyword" } })))
                .unwrap()
        );
        assert!(!index.grow(&more(serde_json::json!({ "a": { "type": "date" } }))).unwrap());
        assert_eq!(index.field_order, ["b", "d", "a", "c.x"]);
        index.settings.insert("mapping.total_fields.limit".into(), "6".into());
        assert!(index.grow(&more(serde_json::json!({ "z": { "type": "date" } }))).unwrap());
        let error = index.grow(&more(serde_json::json!({ "y": { "type": "date" } }))).unwrap_err();
        assert!(error.to_string().contains("Limit of total fields [6]"), "{error}");

        let mut old = config(serde_json::json!({ "name": "old", "mapping": {}, "format": 2 }));
        assert_eq!(old.dynamic(), Dynamic::False);
        assert!(old.grow(&more(serde_json::json!({ "a": { "type": "date" } }))).is_err());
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
