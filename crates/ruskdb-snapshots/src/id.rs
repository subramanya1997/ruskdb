//! Names that become part of the keys of objects.

use serde::{Deserialize, Serialize};

const LONGEST: usize = 64;

/// What an attempt to make a snapshot is called, or an index, or a file of
/// one. What a repository says about itself may have been written by anybody,
/// so nothing but letters, digits, `-` and `_` becomes part of a key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);

impl Id {
    /// One that nobody has had yet, and that comes after those made before.
    pub fn new() -> Self {
        Self(ulid::Ulid::new().to_string().to_lowercase())
    }

    pub fn read(text: &str) -> Option<Self> {
        let fine = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_';
        ((1..=LONGEST).contains(&text.len()) && text.bytes().all(fine)).then(|| Self(text.to_string()))
    }

    /// Under which the rules of synonyms are found, in place of an index. No
    /// index is called like this.
    pub(crate) fn of_synonyms() -> Self {
        Self("synonyms".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Id {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Id {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::read(&text).ok_or_else(|| "not an id of RuskDB".to_string())
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_leads_out_of_a_folder() {
        for wrong in ["", ".", "..", "a/b", "a.b", "a b", "ä", "a\0", &"a".repeat(LONGEST + 1)] {
            assert!(Id::read(wrong).is_none(), "{wrong}");
            assert!(serde_json::from_value::<Id>(wrong.into()).is_err(), "{wrong}");
        }
        assert!(Id::read(Id::new().as_str()).is_some());
        assert!(Id::read("0a-Z_").is_some());
    }
}
