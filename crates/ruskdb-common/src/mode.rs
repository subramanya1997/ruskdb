//! What kind of data an index is made for: `index.mode`.

use serde_json::Value;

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
}

/// Those there are in Elasticsearch and not here.
const NOT_YET: &[&str] = &["columnar", "logsdb", "logsdb_columnar", "lookup"];

impl IndexMode {
    const ALL: [Self; 2] = [Self::Standard, Self::TimeSeries];

    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::TimeSeries => "time_series",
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
        assert!(why("logsdb").contains("not supported yet") && why("nope").contains("cannot be [nope]"));
        let mut config = IndexConfig::default();
        assert_eq!(config.mode(), IndexMode::Standard);
        config.settings.insert("mode".into(), "time_series".into());
        assert_eq!(config.mode(), IndexMode::TimeSeries);
    }
}
