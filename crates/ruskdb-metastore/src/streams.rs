//! Data streams: one name for a row of indexes, of which the last takes new
//! documents. Each document has a time, and none is replaced through the
//! name.
//!
//! They are kept in the registry, so that a stream moves on to its next index
//! in one change. Like aliases they know their indexes by uuid as well.

use std::collections::{BTreeMap, HashMap};

use ruskdb_common::{Error, Problem, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Manifest;
use crate::aliases::{Member, invalid_alias};
use crate::names::matches;
use crate::registry::Section;

/// What the names of indexes that streams create begin with.
pub const PREFIX: &str = ".ds-";

/// Indexes one stream may have. All of them are read with every search.
const MAX_INDEXES: usize = 10_000;

/// One index of a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backing {
    pub index: String,
    pub uuid: String,
}

impl Backing {
    pub fn of(manifest: &Manifest) -> Self {
        Self { index: manifest.config.name.clone(), uuid: manifest.uuid.clone() }
    }
}

/// What the next indexes of a stream get whatever its template says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Own {
    /// By their full names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mappings: Option<Value>,
}

impl Own {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stream {
    /// Made up when it is created. Tells it from the next of that name.
    pub id: String,
    /// Goes up with every index that comes or goes.
    pub generation: u64,
    /// Never empty, oldest first.
    pub indexes: Vec<Backing>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_custom_routing: bool,
    /// Whether the next document goes to a new index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollover_on_write: bool,
    #[serde(default, skip_serializing_if = "Own::is_empty")]
    pub own: Own,
}

impl Stream {
    /// The index that takes new documents.
    pub fn last(&self) -> &Backing {
        self.indexes.last().expect("a stream has an index")
    }
}

/// All data streams there are.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<String, Stream>", into = "BTreeMap<String, Stream>")]
pub struct Streams {
    by_name: BTreeMap<String, Stream>,
    /// The stream each index is of.
    by_index: HashMap<String, String>,
}

impl Section for Streams {
    const NAME: &'static str = "data_streams";
}

impl TryFrom<BTreeMap<String, Stream>> for Streams {
    type Error = String;

    fn try_from(by_name: BTreeMap<String, Stream>) -> Result<Self, String> {
        if let Some((name, _)) = by_name.iter().find(|(_, stream)| stream.indexes.is_empty()) {
            return Err(format!("data stream [{name}] has no index"));
        }
        let mut out = Self { by_name, by_index: HashMap::new() };
        out.turn_round();
        Ok(out)
    }
}

impl From<Streams> for BTreeMap<String, Stream> {
    fn from(streams: Streams) -> Self {
        streams.by_name
    }
}

/// The error for a stream there is none of.
pub fn no_such_stream(name: &str) -> Error {
    Error::NotFound(format!("index [{name}]"))
}

impl Streams {
    fn turn_round(&mut self) {
        let each =
            self.by_name.iter().flat_map(|(name, stream)| stream.indexes.iter().map(move |b| (b, name)));
        self.by_index = each.map(|(backing, name)| (backing.index.clone(), name.clone())).collect();
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&Stream> {
        self.by_name.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Stream)> {
        self.by_name.iter().map(|(name, stream)| (name.as_str(), stream))
    }

    /// The streams that a list of names and patterns means, and the names
    /// among them there is no stream for. Patterns pass over hidden ones
    /// unless told not to.
    pub fn select<'a>(
        &'a self,
        expression: &'a str,
        hidden: bool,
    ) -> (Vec<(&'a str, &'a Stream)>, Vec<&'a str>) {
        let (mut chosen, mut missing) = (BTreeMap::new(), Vec::new());
        for part in expression.split(',') {
            let (exclude, part) = part.strip_prefix('-').map_or((false, part), |part| (true, part));
            let part = if part == "_all" || part.is_empty() { "*" } else { part };
            let is_pattern = part.contains('*');
            let shown = |name: &str, stream: &Stream| {
                !is_pattern || hidden || !stream.hidden || (part.starts_with('.') && name.starts_with('.'))
            };
            let mut found = false;
            for (name, stream) in self.iter().filter(|(name, _)| matches(part, name)) {
                found = true;
                if exclude {
                    chosen.remove(name);
                } else if shown(name, stream) {
                    chosen.insert(name, stream);
                }
            }
            if !found && !is_pattern && !exclude {
                missing.push(part);
            }
        }
        (chosen.into_iter().collect(), missing)
    }

    /// The stream an index belongs to. If its uuid is not that of the index
    /// at hand, it has taken the name of one that is gone.
    pub fn of(&self, index: &str) -> Option<(&str, &Stream)> {
        let name = self.by_index.get(index)?;
        Some((name, self.by_name.get(name)?))
    }

    /// Adds a stream that consists of `indexes`, the last of which takes new
    /// documents.
    pub fn create(&mut self, name: &str, stream: Stream) -> Result<()> {
        validate_stream_name(name)?;
        if self.by_name.contains_key(name) {
            let reason = format!("data_stream [{name}] already exists");
            return Err(Problem::bad("resource_already_exists_exception", reason).into());
        }
        stream.indexes.iter().try_for_each(|backing| self.check_free(backing))?;
        self.by_name.insert(name.to_string(), stream);
        self.turn_round();
        Ok(())
    }

    /// Whether an alias goes with the streams: its name is none of theirs, and
    /// it stands either for streams or for indexes.
    pub(crate) fn check_alias(&self, name: &str, members: &[Member]) -> Result<()> {
        if self.by_name.contains_key(name) {
            return Err(invalid_alias(name, "a data stream exists with the same name as the alias"));
        }
        let is_stream =
            |member: &&Member| self.get(&member.index).is_some_and(|stream| stream.id == member.uuid);
        let streams = members.iter().filter(is_stream).count();
        if streams > 0 && streams < members.len() {
            let reason = format!("data stream alias and indices alias have the same name ({name})");
            return Err(Problem::new(500, "illegal_state_exception", reason).into());
        }
        Ok(())
    }

    fn check_free(&self, backing: &Backing) -> Result<()> {
        match self.by_index.get(&backing.index) {
            None => Ok(()),
            Some(other) => {
                let index = &backing.index;
                Err(Error::invalid(format!(
                    "cannot add index [{index}] to a data stream because it is already a backing index on data \
                     stream [{other}]"
                )))
            }
        }
    }

    fn get_mut(&mut self, name: &str) -> Result<&mut Stream> {
        self.by_name.get_mut(name).ok_or_else(|| no_such_stream(name))
    }

    /// Changes what is said about a stream, and none of its indexes.
    pub fn change(&mut self, name: &str, change: impl FnOnce(&mut Stream)) -> Result<()> {
        change(self.get_mut(name)?);
        Ok(())
    }

    /// Makes `next` the index that takes new documents, if `last` has been so
    /// far. Its name has the number `generation` in it.
    pub fn move_on(&mut self, name: &str, last: &Backing, next: Backing, generation: u64) -> Result<()> {
        self.check_free(&next)?;
        let stream = self.get_mut(name)?;
        if stream.last() != last {
            let reason =
                format!("data stream [{name}] has moved on to index [{}] already", stream.last().index);
            return Err(Error::Conflict(reason));
        }
        if stream.indexes.len() == MAX_INDEXES {
            return Err(Error::invalid(format!("data stream [{name}] has {MAX_INDEXES} indexes already")));
        }
        stream.indexes.push(next);
        stream.generation = generation.max(stream.generation + 1);
        stream.rollover_on_write = false;
        self.turn_round();
        Ok(())
    }

    /// Adds an index with documents older than those of the last.
    pub fn add(&mut self, name: &str, backing: Backing) -> Result<()> {
        if self.get(name).is_some_and(|stream| stream.indexes.contains(&backing)) {
            return Ok(());
        }
        self.check_free(&backing)?;
        let stream = self.get_mut(name)?;
        if stream.indexes.len() == MAX_INDEXES {
            return Err(Error::invalid(format!("data stream [{name}] has {MAX_INDEXES} indexes already")));
        }
        stream.indexes.insert(0, backing);
        stream.generation += 1;
        self.turn_round();
        Ok(())
    }

    /// Takes an index out of a stream, unless it is the last.
    pub fn remove_index(&mut self, name: &str, index: &str) -> Result<()> {
        let stream = self.get_mut(name)?;
        let Some(place) = stream.indexes.iter().position(|backing| backing.index == index) else {
            return Err(Error::invalid(format!("index [{index}] not found in data stream [{name}]")));
        };
        if place + 1 == stream.indexes.len() {
            return Err(Error::invalid(format!(
                "cannot remove backing index [{index}] of data stream [{name}] because it is the write index"
            )));
        }
        stream.indexes.remove(place);
        stream.generation += 1;
        self.turn_round();
        Ok(())
    }

    /// Removes a stream and says which indexes it had.
    pub fn delete(&mut self, name: &str) -> Option<Stream> {
        let gone = self.by_name.remove(name);
        self.turn_round();
        gone
    }
}

pub fn validate_stream_name(name: &str) -> Result<()> {
    const REFUSED: [char; 10] = [' ', '"', '*', ',', '/', '<', '>', '?', '\\', '|'];
    let must = if name.is_empty() {
        "must not be empty".to_string()
    } else if name.chars().any(|c| REFUSED.contains(&c) || c.is_control()) {
        r#"must not contain the following characters [' ','"','*',',','/','<','>','?','\','|']"#.into()
    } else if let Some(c) = name.chars().find(|c| matches!(c, '#' | ':')) {
        format!("must not contain '{c}'")
    } else if name.starts_with(['_', '-', '+']) {
        "must not start with '_', '-', or '+'".into()
    } else if name.starts_with(PREFIX) {
        format!("must not start with '{PREFIX}'")
    } else if matches!(name, "." | "..") {
        "must not be '.' or '..'".into()
    } else if name.chars().any(char::is_uppercase) {
        "must be lowercase".into()
    } else {
        return Ok(());
    };
    Err(Error::invalid(format!("data_stream [{name}] {must}")))
}

/// The name of the index a stream has with this number. The day in it is only
/// for people.
pub fn index_name(stream: &str, day: &str, generation: u64) -> String {
    format!("{PREFIX}{stream}-{day}-{generation:06}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backing(n: u64) -> Backing {
        Backing { index: format!("i{n}"), uuid: format!("u{n}") }
    }

    fn stream(n: u64) -> Stream {
        Stream {
            id: format!("s{n}"),
            generation: 1,
            indexes: vec![backing(n)],
            hidden: false,
            allow_custom_routing: false,
            rollover_on_write: false,
            own: Own::default(),
        }
    }

    #[test]
    fn indexes_come_and_go() {
        let mut streams = Streams::default();
        streams.create("logs", stream(1)).unwrap();
        assert!(streams.create("logs", stream(9)).is_err());
        assert!(streams.create("others", stream(1)).is_err());
        streams.change("logs", |stream| stream.rollover_on_write = true).unwrap();
        streams.move_on("logs", &backing(1), backing(2), 2).unwrap();
        // Somebody else has just done that.
        assert!(matches!(streams.move_on("logs", &backing(1), backing(3), 2), Err(Error::Conflict(_))));
        streams.move_on("logs", &backing(2), backing(3), 7).unwrap();
        streams.add("logs", backing(0)).unwrap();
        streams.add("logs", backing(0)).unwrap();
        assert!(streams.remove_index("logs", "i3").is_err());
        streams.remove_index("logs", "i2").unwrap();
        let logs = streams.get("logs").unwrap();
        assert_eq!(logs.indexes, [backing(0), backing(1), backing(3)]);
        assert_eq!((logs.generation, logs.rollover_on_write, logs.last()), (9, false, &backing(3)));

        let own = Own {
            settings: [("index.refresh_interval".to_string(), "9s".to_string())].into(),
            mappings: Some(serde_json::json!({ "dynamic": false })),
        };
        streams.change("logs", |stream| stream.own = own).unwrap();
        streams.create("metrics", Stream { hidden: true, ..stream(8) }).unwrap();
        for (expression, hidden, found, missing) in [
            ("logs,metrics,x", false, "logs metrics", "x"),
            ("*", false, "logs", ""),
            ("*,x*", true, "logs metrics", ""),
            ("*,-logs", true, "metrics", ""),
        ] {
            let (chosen, none) = streams.select(expression, hidden);
            let names: Vec<&str> = chosen.iter().map(|(name, _)| *name).collect();
            assert_eq!((names.join(" ").as_str(), none.join(" ").as_str()), (found, missing), "{expression}");
        }
        streams.delete("metrics");

        let read: Streams = serde_json::from_str(&serde_json::to_string(&streams).unwrap()).unwrap();
        assert_eq!(read, streams);
        assert_eq!(read.of("i1").map(|(name, _)| name), Some("logs"));
        assert!(read.of("i2").is_none());
        streams.delete("logs");
        assert_eq!(streams, Streams::default());
        // Whoever goes by the last index must find one.
        assert!(serde_json::from_str::<Streams>(r#"{"x":{"id":"a","generation":1,"indexes":[]}}"#).is_err());
    }
}
