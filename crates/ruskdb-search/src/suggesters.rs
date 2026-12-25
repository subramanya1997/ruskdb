//! The `suggest` section of a search.

use ruskdb_common::Result;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct SuggestRequest {
    pub sections: Value,
}

impl SuggestRequest {
    pub fn from_json(value: &Value) -> Result<Self> {
        Ok(Self { sections: value.clone() })
    }
}
