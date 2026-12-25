//! Other names of indexes.
//!
//! They are kept in the registry and not with each index, because moving an
//! alias from one index to another has to be one change. An index is known
//! here by its uuid as well: what is said about one that has been deleted
//! does not apply to the next of that name.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Problem, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::Section;

/// What an alias is for one of its indexes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Alias {
    /// Searches through the alias find only documents that match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_routing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_routing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_write_index: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_hidden: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OfIndex {
    uuid: String,
    aliases: BTreeMap<String, Alias>,
}

/// An index an alias stands for.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub index: String,
    pub uuid: String,
    pub alias: Alias,
}

/// All aliases there are.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "BTreeMap<String, OfIndex>", into = "BTreeMap<String, OfIndex>")]
pub struct Aliases {
    by_index: BTreeMap<String, OfIndex>,
    /// The same the other way round, by alias. Never empty lists.
    by_name: BTreeMap<String, Vec<Member>>,
}

impl Section for Aliases {
    const NAME: &'static str = "aliases";
}

impl From<BTreeMap<String, OfIndex>> for Aliases {
    fn from(by_index: BTreeMap<String, OfIndex>) -> Self {
        let mut out = Self { by_index, by_name: BTreeMap::new() };
        out.turn_round();
        out
    }
}

impl From<Aliases> for BTreeMap<String, OfIndex> {
    fn from(aliases: Aliases) -> Self {
        aliases.by_index
    }
}

impl Aliases {
    fn turn_round(&mut self) {
        self.by_name.clear();
        for (index, of_index) in &self.by_index {
            for (name, alias) in &of_index.aliases {
                let (index, uuid) = (index.clone(), of_index.uuid.clone());
                let member = Member { index, uuid, alias: alias.clone() };
                self.by_name.entry(name.clone()).or_default().push(member);
            }
        }
    }

    /// The indexes an alias stands for, by name; none if there is no such
    /// alias. Some may have been deleted.
    pub fn members(&self, name: &str) -> &[Member] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[Member])> {
        self.by_name.iter().map(|(name, members)| (name.as_str(), members.as_slice()))
    }

    /// The aliases of the index with this name and uuid.
    pub fn of(&self, index: &str, uuid: &str) -> impl Iterator<Item = (&str, &Alias)> {
        let of_index = self.by_index.get(index).filter(|of_index| of_index.uuid == uuid);
        of_index.into_iter().flat_map(|found| &found.aliases).map(|(name, alias)| (name.as_str(), alias))
    }

    /// Makes several changes. What they lead to is checked as a whole: an
    /// alias may have two write indexes on the way from one to the other.
    pub fn change(&mut self, changes: impl IntoIterator<Item = Change>) -> Result<()> {
        let mut touched = std::collections::BTreeSet::new();
        for change in changes {
            match change {
                Change::Add { index, uuid, name, alias } => {
                    let fresh = || OfIndex { uuid: uuid.clone(), aliases: BTreeMap::new() };
                    let of_index = self.by_index.entry(index).or_insert_with(fresh);
                    if of_index.uuid != uuid {
                        *of_index = fresh();
                    }
                    of_index.aliases.insert(name.clone(), alias);
                    touched.insert(name);
                }
                Change::Remove { index, name } => {
                    if let Some(of_index) = self.by_index.get_mut(&index) {
                        of_index.aliases.remove(&name);
                    }
                }
                Change::Forget { index } => {
                    self.by_index.remove(&index);
                }
            }
        }
        self.by_index.retain(|_, of_index| !of_index.aliases.is_empty());
        self.turn_round();
        touched.iter().try_for_each(|name| self.check(name))
    }

    fn check(&self, name: &str) -> Result<()> {
        let members = self.members(name);
        let those = |wanted: &dyn Fn(&Alias) -> bool| -> Vec<&str> {
            members.iter().filter(|m| wanted(&m.alias)).map(|m| m.index.as_str()).collect()
        };
        let state = |reason: String| Err(Error::from(Problem::new(500, "illegal_state_exception", reason)));
        let write = those(&|alias| alias.is_write_index == Some(true));
        if write.len() > 1 {
            return state(format!("alias [{name}] has more than one write index [{}]", write.join(",")));
        }
        let hidden = those(&|alias| alias.is_hidden == Some(true));
        let visible = those(&|alias| alias.is_hidden != Some(true));
        if !hidden.is_empty() && !visible.is_empty() {
            return state(format!(
                "alias [{name}] has is_hidden set to true on indices [{}] but does not have is_hidden set to \
                 true on indices [{}]; alias must have the same is_hidden setting on all indices",
                hidden.join(","),
                visible.join(",")
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum Change {
    Add {
        index: String,
        uuid: String,
        name: String,
        alias: Alias,
    },
    Remove {
        index: String,
        name: String,
    },
    /// Removes all aliases of an index.
    Forget {
        index: String,
    },
}

pub fn validate_alias_name(name: &str) -> Result<()> {
    const REFUSED: [char; 11] = [' ', '"', '*', ',', '/', '<', '>', '?', '\\', '|', '\0'];
    let must = if name.is_empty() {
        "must not be empty".to_string()
    } else if name.chars().any(|c| REFUSED.contains(&c) || c.is_control()) {
        r#"must not contain the following characters [' ','"','*',',','/','<','>','?','\','|']"#.into()
    } else if name.contains('#') {
        "must not contain '#'".into()
    } else if name.contains(':') {
        "must not contain ':'".into()
    } else if name.starts_with(['_', '-', '+']) {
        "must not start with '_', '-', or '+'".into()
    } else if name.len() > 255 {
        format!("index name is too long, ({} > 255)", name.len())
    } else if matches!(name, "." | "..") {
        "must not be '.' or '..'".into()
    } else {
        return Ok(());
    };
    Err(invalid_alias(name, &must))
}

pub fn invalid_alias(name: &str, why: &str) -> Error {
    Problem::bad("invalid_alias_name_exception", format!("Invalid alias name [{name}]: {why}")).into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn add(index: &str, name: &str, options: Value) -> Change {
        let alias = serde_json::from_value(options).unwrap();
        Change::Add { index: index.into(), uuid: format!("{index}-1"), name: name.into(), alias }
    }

    fn members(aliases: &Aliases, name: &str) -> Vec<String> {
        aliases.members(name).iter().map(|member| member.index.clone()).collect()
    }

    #[test]
    fn changes_apply_together_or_not_at_all() {
        let mut aliases = Aliases::default();
        let write = json!({ "is_write_index": true });
        aliases.change([add("a", "logs", write.clone()), add("a", "x", json!({}))]).unwrap();
        // The write index moves: only the outcome has to be right.
        let demote = add("a", "logs", json!({ "is_write_index": false }));
        aliases.change([add("b", "logs", write.clone()), demote]).unwrap();
        assert_eq!(members(&aliases, "logs"), ["a", "b"]);
        let two = aliases.clone().change([add("a", "logs", write)]).unwrap_err();
        assert!(two.to_string().contains("more than one write index [a,b]"), "{two}");
        let mixed = aliases.clone().change([add("b", "x", json!({ "is_hidden": true }))]).unwrap_err();
        assert!(mixed.to_string().contains("same is_hidden setting"), "{mixed}");

        // What is stored is by index, and reads back the same.
        let stored = serde_json::to_value(&aliases).unwrap();
        assert_eq!(stored["a"]["aliases"]["x"], json!({}));
        assert_eq!(serde_json::from_value::<Aliases>(stored).unwrap(), aliases);

        let remove = Change::Remove { index: "a".into(), name: "logs".into() };
        aliases.change([remove, Change::Forget { index: "b".into() }]).unwrap();
        assert!(aliases.members("logs").is_empty());
        assert_eq!(aliases.iter().map(|(name, _)| name).collect::<Vec<_>>(), ["x"]);
    }

    #[test]
    fn a_new_index_of_the_same_name_does_not_inherit_aliases() {
        let mut aliases = Aliases::default();
        aliases.change([add("a", "old", json!({}))]).unwrap();
        assert_eq!(aliases.of("a", "a-1").count(), 1);
        assert_eq!(aliases.of("a", "a-2").count(), 0);
        let next = Change::Add {
            index: "a".into(),
            uuid: "a-2".into(),
            name: "new".into(),
            alias: Alias::default(),
        };
        aliases.change([next]).unwrap();
        assert_eq!(aliases.of("a", "a-2").map(|(name, _)| name).collect::<Vec<_>>(), ["new"]);
        assert!(aliases.members("old").is_empty());
    }

    #[test]
    fn alias_names() {
        for good in ["logs", "Logs", ".hidden", "größe", "a.b-c_d"] {
            assert!(validate_alias_name(good).is_ok(), "{good}");
        }
        for bad in
            ["", "a b", "a*", "_a", "-a", "+a", "a,b", "a/b", "a#b", "a:b", "..", "a\nb", &"a".repeat(256)]
        {
            assert!(validate_alias_name(bad).is_err(), "{bad}");
        }
    }
}
