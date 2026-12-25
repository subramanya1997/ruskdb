//! Scripts as they are written down.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a script says, and in what language.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptSource {
    pub lang: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
}

/// The scripts of the cluster, by the names that requests call them by.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredScripts {
    #[serde(default)]
    pub scripts: BTreeMap<String, ScriptSource>,
}
