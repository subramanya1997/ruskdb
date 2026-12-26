//! What kind of data an index is made for: `index.mode`.

use std::borrow::Cow;

use serde_json::Value;

use ruskdb_vector::Element;

use crate::{Error, IndexConfig, Result, java_text};

/// The field that has the mode of its index as the value of every document.
pub const MODE_FIELD: &str = "_index_mode";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IndexMode {
    #[default]
    Standard,
    /// Measurements over time. Documents are known by what they measure and
    /// when.
    TimeSeries,
    /// Lines of logs. What is wrong with one of their fields does not keep
    /// them out.
    LogsDb,
    /// Documents that are found by their vectors.
    VectorDb,
    /// What other indexes are joined with, in one piece.
    Lookup,
}

/// Those there are in Elasticsearch and not here.
const NOT_YET: &[&str] = &["columnar", "logsdb_columnar", "vectordb_columnar"];

impl IndexMode {
    const ALL: [Self; 5] = [Self::Standard, Self::TimeSeries, Self::LogsDb, Self::VectorDb, Self::Lookup];

    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::TimeSeries => "time_series",
            Self::LogsDb => "logsdb",
            Self::VectorDb => "vectordb_document",
            Self::Lookup => "lookup",
        }
    }

    /// Whether each document has to have a time.
    pub fn has_times(self) -> bool {
        matches!(self, Self::TimeSeries | Self::LogsDb)
    }

    /// What the numbers of a vector are stored as where a mapping does not
    /// say.
    pub fn element(self) -> Element {
        match self {
            Self::VectorDb => Element::Bfloat16,
            Self::Standard | Self::TimeSeries | Self::LogsDb | Self::Lookup => Element::Float,
        }
    }

    /// What holds in this mode where the settings of an index say nothing, if
    /// that is not what holds in others.
    pub fn usual(self, setting: &str) -> Option<&'static str> {
        match (self, setting) {
            (Self::TimeSeries, "mapping.synthetic_id") => Some("true"),
            (Self::LogsDb, "mapping.ignore_above") => Some("8191"),
            (Self::LogsDb, "mapping.synthetic_source_keep") => Some("arrays"),
            (
                Self::LogsDb,
                "mapping.ignore_malformed" | "mapping.total_fields.ignore_dynamic_beyond_limit",
            ) => Some("true"),
            _ => None,
        }
    }

    pub fn parse(name: &str) -> Result<Self> {
        if let Some(mode) = Self::ALL.into_iter().find(|mode| mode.name().eq_ignore_ascii_case(name)) {
            return Ok(mode);
        }
        Err(Error::invalid(match NOT_YET.iter().any(|known| known.eq_ignore_ascii_case(name)) {
            true => format!("[index.mode={name}] is not supported yet"),
            false => format!("[index.mode] cannot be [{name}]"),
        }))
    }
}

impl IndexConfig {
    pub fn mode(&self) -> IndexMode {
        let given = self.settings.get("mode").and_then(Value::as_str);
        given.and_then(|name| IndexMode::parse(name).ok()).unwrap_or_default()
    }

    /// What a setting says, or what the mode makes of it. `None` if that is
    /// what is usual.
    pub fn setting(&self, name: &str) -> Option<Cow<'_, Value>> {
        let given = self.settings.get(name).map(Cow::Borrowed);
        given.or_else(|| self.mode().usual(name).map(|value| Cow::Owned(value.into())))
    }

    /// Whether the ids of an index of time series have the longer form, which
    /// says all there is to say about a document.
    pub fn has_long_ids(&self) -> bool {
        self.settings.get("mapping.synthetic_id").is_none_or(|on| java_text(on) != "false")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_known_by_name() {
        assert_eq!(IndexMode::parse("TIME_series").unwrap(), IndexMode::TimeSeries);
        let why = |name| IndexMode::parse(name).unwrap_err().to_string();
        assert!(why("columnar").contains("not supported yet") && why("nope").contains("cannot be [nope]"));
        let mut config = IndexConfig::default();
        assert_eq!(config.mode(), IndexMode::Standard);
        config.settings.insert("mode".into(), "time_series".into());
        assert_eq!(config.mode(), IndexMode::TimeSeries);
    }

    #[test]
    fn modes_have_settings_of_their_own() {
        let name = "mapping.total_fields.ignore_dynamic_beyond_limit";
        let mut config = IndexConfig::default();
        assert!(config.setting(name).is_none() && !config.is_set(name));
        config.settings.insert("mode".into(), "logsdb".into());
        assert!(config.is_set(name));
        config.settings.insert(name.into(), "false".into());
        assert!(!config.is_set(name));
    }
}
