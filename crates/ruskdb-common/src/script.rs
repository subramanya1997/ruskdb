//! Scripts as they are written down.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Problem;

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

impl StoredScripts {
    /// The script or template of this name, for a request that calls it.
    pub fn find(&self, id: &str) -> Result<&ScriptSource, Problem> {
        let missing = || {
            let reason = format!("unable to find script [{id}] in cluster state");
            Problem::new(404, "resource_not_found_exception", reason)
        };
        self.scripts.get(id).ok_or_else(missing)
    }
}
