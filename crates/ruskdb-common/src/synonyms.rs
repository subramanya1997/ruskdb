//! Sets of synonyms, which belong to the cluster and are used by indexes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The rules of a set by their ids, and in the order of these.
pub type SynonymRules = BTreeMap<String, String>;

/// One version of a set. Its rules never change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynonymVersion {
    /// Counted for all sets together, so that one that has been deleted and
    /// made again is newer than it was.
    pub version: u64,
    /// The object that has the rules.
    pub object: String,
    /// How many rules there are.
    pub rules: u64,
    /// How long the rules and their ids are together.
    pub bytes: u64,
}
