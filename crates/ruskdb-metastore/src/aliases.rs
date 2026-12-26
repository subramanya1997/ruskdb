//! Other names of indexes.
//!
//! They are kept in the registry and not with each index, because moving an
//! alias from one index to another has to be one change. An index is known
//! here by its uuid as well: what is said about one that has been deleted
//! does not apply to the next of that name.

use std::collections::{BTreeMap, BTreeSet};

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
        let mut touched = BTreeSet::new();
        let mut writers = BTreeMap::new();
        for change in changes {
            match change {
                Change::AddToStream { stream, id, name, mut alias } => {
                    if alias.is_write_index == Some(true) {
                        writers.insert(name.clone(), stream.clone());
                    }
                    if let Some(known) = self.get(&stream, &id, &name) {
                        alias.filter = alias.filter.or_else(|| known.filter.clone());
                        alias.is_write_index = alias.is_write_index.or(known.is_write_index);
                    }
                    self.insert(stream, id, name.clone(), alias);
                    touched.insert(name);
                }
                Change::Add { index, uuid, name, alias } => {
                    self.insert(index, uuid, name.clone(), alias);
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
        if self.release(&writers) {
            self.turn_round();
        }
        touched.iter().try_for_each(|name| self.check(name))
    }

    fn insert(&mut self, index: String, uuid: String, name: String, alias: Alias) {
        let fresh = || OfIndex { uuid: uuid.clone(), aliases: BTreeMap::new() };
        let of_index = self.by_index.entry(index).or_insert_with(fresh);
        if of_index.uuid != uuid {
            *of_index = fresh();
        }
        of_index.aliases.insert(name, alias);
    }

    fn get(&self, index: &str, uuid: &str, name: &str) -> Option<&Alias> {
        self.by_index.get(index).filter(|of_index| of_index.uuid == uuid)?.aliases.get(name)
    }

    /// Takes what is written to these aliases from all but the one that is to
    /// have it now. They are marked as not to have it: left alone one day,
    /// such a stream should not get documents that were meant for another.
    /// Says whether there were any.
    fn release(&mut self, writers: &BTreeMap<String, String>) -> bool {
        let mut any = false;
        for (name, writer) in writers {
            for member in self.by_name.get(name).into_iter().flatten().filter(|m| m.index != *writer) {
                let of_index = self.by_index.get_mut(&member.index);
                let alias = of_index.and_then(|of_index| of_index.aliases.get_mut(name));
                if let Some(alias) = alias.filter(|alias| alias.is_write_index == Some(true)) {
                    alias.is_write_index = Some(false);
                    any = true;
                }
            }
        }
        any
    }

    /// The streams or indexes that are marked to have what is written to these
    /// aliases.
    pub fn writers<'a>(&self, names: impl IntoIterator<Item = &'a String>) -> Vec<(String, Member)> {
        let writer = |name: &String| {
            let found = self.members(name).iter().find(|m| m.alias.is_write_index == Some(true))?;
            Some((name.clone(), found.clone()))
        };
        names.into_iter().filter_map(writer).collect()
    }

    /// Marks these again after a change that has been taken back, unless
    /// something else has been said since.
    pub fn restore_writers(&mut self, writers: &[(String, Member)]) -> Result<()> {
        let is_left = |(name, member): &&(String, Member)| {
            let nobody = self.members(name).iter().all(|m| m.alias.is_write_index != Some(true));
            nobody && self.get(&member.index, &member.uuid, name).is_some()
        };
        let again = |(name, Member { index, uuid, .. }): &(String, Member)| Change::AddToStream {
            stream: index.clone(),
            id: uuid.clone(),
            name: name.clone(),
            alias: Alias { is_write_index: Some(true), ..Alias::default() },
        };
        let changes: Vec<Change> = writers.iter().filter(is_left).map(again).collect();
        self.change(changes)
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
    /// Gives a data stream an alias. If it has it already, what is not said
    /// stays as it was, or documents that a filter hides would turn up. And
    /// where one stream is to have what is written to the alias, no other has
    /// it from then on. Elasticsearch does the same.
    AddToStream {
        stream: String,
        id: String,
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

    /// What happens step by step was seen on Elasticsearch 9.6.
    #[test]
    fn streams_share_an_alias() {
        let add = |stream: &str, options: Value| {
            let alias = serde_json::from_value(options).unwrap();
            Change::AddToStream {
                stream: stream.into(),
                id: format!("{stream}-1"),
                name: "all".into(),
                alias,
            }
        };
        let now = |aliases: &Aliases| {
            let of = |m: &Member| {
                let filter = m.alias.filter.as_ref().map_or(String::new(), |filter| format!(" {filter}"));
                format!("{}{}{filter}", m.index, if m.alias.is_write_index == Some(true) { "!" } else { "" })
            };
            aliases.members("all").iter().map(of).collect::<Vec<_>>().join(", ")
        };
        let write = |is_it: bool| json!({ "is_write_index": is_it });
        let mut aliases = Aliases::default();
        for (changes, expected) in [
            (vec![add("a", json!({ "is_write_index": true, "filter": 1 }))], "a! 1"),
            (vec![add("a", json!({})), add("b", json!({}))], "a! 1, b"),
            (vec![add("b", write(true))], "a 1, b!"),
            (vec![add("a", write(true)), add("b", json!({ "filter": 2 }))], "a! 1, b 2"),
            // The last word counts.
            (vec![add("b", write(true)), add("c", write(true)), add("a", write(true))], "a! 1, b 2, c"),
            (vec![add("b", write(true)), add("b", write(false))], "a 1, b 2, c"),
            (
                vec![Change::Remove { index: "a".into(), name: "all".into() }, add("a", json!({}))],
                "a, b 2, c",
            ),
        ] {
            aliases.change(changes).unwrap();
            assert_eq!(now(&aliases), expected);
        }

        aliases.change([add("a", write(true))]).unwrap();
        let before = aliases.writers([&"all".to_string()]);
        aliases.change([add("b", write(true))]).unwrap();
        let mut taken = aliases.clone();
        taken.restore_writers(&before).unwrap();
        assert_eq!(now(&taken), "a, b! 2, c");
        aliases.change([Change::Forget { index: "b".into() }]).unwrap();
        aliases.restore_writers(&before).unwrap();
        assert_eq!(now(&aliases), "a!, c");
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
