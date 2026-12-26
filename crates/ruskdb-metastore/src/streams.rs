//! Data streams: one name for a row of indexes, of which the last takes new
//! documents. Each document has a time, and none is replaced through the
//! name.
//!
//! They are kept in the registry, so that a stream moves on to its next index
//! in one change. Like aliases they know their indexes by uuid as well.
//!
//! A stream can have a second row of indexes, its failure store: for documents
//! that it could not take, with the reason for each.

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
/// The same for those of failure stores.
pub const FAILURES_PREFIX: &str = ".fs-";

/// Indexes one stream may have. All of them are read with every search.
const MAX_INDEXES: usize = 10_000;

/// Which indexes of a stream are meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Row {
    /// Those with its documents.
    #[default]
    Data,
    /// Those with what it could not take.
    Failures,
}

/// One index of a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backing {
    pub index: String,
    pub uuid: String,
    /// When the next one took over, in milliseconds by the clock of the
    /// bucket. How old its documents are is counted from there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
}

impl Backing {
    pub fn of(manifest: &Manifest) -> Self {
        let (index, uuid) = (manifest.config.name.clone(), manifest.uuid.clone());
        Self { index, uuid, ended_at_ms: None }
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

/// How long documents are kept. Times are as they were given: `30d`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_retention: Option<String>,
    /// What time series are to be thinned out to as they get older.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downsampling: Option<Vec<Round>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downsampling_method: Option<String>,
    /// From when on they are searched seldom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_after: Option<String>,
}

/// One document for each `fixed_interval` once they are older than that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Round {
    pub after: String,
    pub fixed_interval: String,
}

/// What is asked of a failure store. What it leaves open the cluster decides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
}

/// The failure store of a stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failures {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<FailureOptions>,
    /// Oldest first. There are none before the first failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<Backing>,
    /// Whether the next failure goes to a new index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollover_on_write: bool,
}

impl Failures {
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
    /// None if its documents are kept until somebody deletes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    #[serde(default, skip_serializing_if = "Failures::is_empty")]
    pub failures: Failures,
}

impl Stream {
    /// The index that takes new documents.
    pub fn last(&self) -> &Backing {
        self.indexes.last().expect("a stream has an index")
    }

    pub fn row(&self, row: Row) -> &[Backing] {
        match row {
            Row::Data => &self.indexes,
            Row::Failures => &self.failures.indexes,
        }
    }

    fn row_mut(&mut self, row: Row) -> &mut Vec<Backing> {
        match row {
            Row::Data => &mut self.indexes,
            Row::Failures => &mut self.failures.indexes,
        }
    }

    /// Whether this very index is in the row.
    pub fn has(&self, row: Row, index: &Backing) -> bool {
        self.row(row).iter().any(|backing| backing.index == index.index && backing.uuid == index.uuid)
    }

    /// All its indexes, those with failures last.
    pub fn all(&self) -> impl Iterator<Item = &Backing> {
        self.indexes.iter().chain(&self.failures.indexes)
    }

    /// The row that this index takes new documents for.
    pub fn writes_to(&self, index: &str) -> Option<Row> {
        let is_last = |row: &Row| self.row(*row).last().is_some_and(|last| last.index == index);
        [Row::Data, Row::Failures].into_iter().find(is_last)
    }
}

/// What a list of names and patterns means.
#[derive(Debug)]
pub struct Selected<'a> {
    pub streams: Vec<(&'a str, &'a Stream)>,
    /// Names there is no stream for.
    pub missing: Vec<&'a str>,
    /// Patterns that match none.
    pub unmatched: Vec<&'a str>,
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

/// Indexes that streams have given up because of their age, by name. They are
/// noted here in the same change, so that whoever is interrupted before they
/// are deleted does not leave them behind.
///
/// They are deleted some time later, when all searches have ended that found
/// them through their stream. Whoever begins to read one after that has to pin
/// it at once, and to look here again after: once it is `sealed` it is too late.
/// Whoever deletes one seals it first and looks for pins after, so one of the
/// two sees the other.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expired(pub BTreeMap<String, Expiry>);

impl Expired {
    pub fn of(&self, index: &str, uuid: &str) -> Option<&Expiry> {
        self.0.get(index).filter(|expiry| expiry.uuid == uuid)
    }

    /// Has an index stay that somebody wants to keep, which can be too late.
    pub fn take_back(&mut self, index: &str, uuid: &str) -> Result<()> {
        match self.of(index, uuid) {
            Some(expiry) if expiry.sealed => Err(Error::invalid(format!(
                "index [{index}] is being deleted, as data stream [{}] has given it up for its age",
                expiry.stream
            ))),
            Some(_) => {
                self.0.remove(index);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expiry {
    pub uuid: String,
    pub stream: String,
    /// From when on its age counted.
    pub ended_at_ms: u64,
    /// For how long the stream wanted to keep it.
    pub retention: String,
    /// By the clock of the bucket. Nodes that did not wait have not noted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub given_up_at_ms: Option<u64>,
    /// Whether it is being deleted. That is never taken back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sealed: bool,
}

impl Section for Expired {
    const NAME: &'static str = "expired_indexes";
}

/// The error for a stream there is none of.
pub fn no_such_stream(name: &str) -> Error {
    Error::NotFound(format!("index [{name}]"))
}

impl Streams {
    fn turn_round(&mut self) {
        let each = self.by_name.iter().flat_map(|(name, stream)| stream.all().map(move |b| (b, name)));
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

    /// The streams that a list of names and patterns means. Patterns pass over
    /// hidden ones unless told not to.
    pub fn select<'a>(&'a self, expression: &'a str, hidden: bool) -> Selected<'a> {
        let (mut chosen, mut missing, mut unmatched) = (BTreeMap::new(), Vec::new(), Vec::new());
        for part in expression.split(',') {
            let (exclude, part) = part.strip_prefix('-').map_or((false, part), |part| (true, part));
            let part = if part == "_all" || part.is_empty() { "*" } else { part };
            let is_pattern = part.contains('*');
            let shown = |name: &str, stream: &Stream| {
                !is_pattern || hidden || !stream.hidden || (part.starts_with('.') && name.starts_with('.'))
            };
            let mut found = false;
            let meant =
                |(name, stream): &(&str, &Stream)| matches(part, name) && (exclude || shown(name, stream));
            for (name, stream) in self.iter().filter(meant) {
                found = true;
                if exclude {
                    chosen.remove(name);
                } else {
                    chosen.insert(name, stream);
                }
            }
            if !found && !exclude {
                if is_pattern { unmatched.push(part) } else { missing.push(part) }
            }
        }
        Selected { streams: chosen.into_iter().collect(), missing, unmatched }
    }

    /// The stream an index belongs to, in either row. If its uuid is not that
    /// of the index at hand, it has taken the name of one that is gone.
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
        stream.all().try_for_each(|backing| self.check_free(backing, name))?;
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

    /// Refuses an index that is part of a stream already.
    pub fn check_free(&self, backing: &Backing, name: &str) -> Result<()> {
        let index = &backing.index;
        let Some((other, stream)) = self.of(index) else { return Ok(()) };
        let is_failure = stream.failures.indexes.iter().any(|known| known.index == *index);
        let what = if is_failure { "failure store" } else { "backing" };
        Err(Error::invalid(format!(
            "cannot add index [{index}] to data stream [{name}] because it is already a {what} index on data \
             stream [{other}]"
        )))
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
    /// far; there may have been none for failures. Its name has the number
    /// `generation` in it, which both rows count together.
    pub fn move_on(
        &mut self,
        name: &str,
        row: Row,
        last: Option<&Backing>,
        next: Backing,
        generation: u64,
        ended_at_ms: Option<u64>,
    ) -> Result<()> {
        self.check_free(&next, name)?;
        let stream = self.get_mut(name)?;
        let now = stream.row(row).last();
        if now != last {
            let index = now.map_or("none", |now| &now.index);
            let reason = format!("data stream [{name}] has moved on to index [{index}] already");
            return Err(Error::Conflict(reason));
        }
        check_room(name, stream.row(row))?;
        if let Some(last) = stream.row_mut(row).last_mut() {
            last.ended_at_ms = ended_at_ms;
        }
        stream.row_mut(row).push(next);
        stream.generation = generation.max(stream.generation + 1);
        match row {
            Row::Data => stream.rollover_on_write = false,
            Row::Failures => stream.failures.rollover_on_write = false,
        }
        self.turn_round();
        Ok(())
    }

    /// Adds an index with documents older than those of the last.
    pub fn add(&mut self, name: &str, row: Row, backing: Backing) -> Result<()> {
        if self.get(name).is_some_and(|stream| stream.has(row, &backing)) {
            return Ok(());
        }
        self.check_free(&backing, name)?;
        let stream = self.get_mut(name)?;
        check_room(name, stream.row(row))?;
        if row == Row::Failures && stream.failures.indexes.is_empty() {
            stream.failures.rollover_on_write = true;
        }
        stream.row_mut(row).insert(0, backing);
        stream.generation += 1;
        self.turn_round();
        Ok(())
    }

    /// Notes when indexes took their last documents, where that is not known
    /// yet. `ended` says it for their uuids.
    pub fn note_ends(&mut self, name: &str, row: Row, ended: &HashMap<String, u64>) -> Result<()> {
        let row = self.get_mut(name)?.row_mut(row);
        let before = row.len().saturating_sub(1);
        for backing in &mut row[..before] {
            backing.ended_at_ms = backing.ended_at_ms.or_else(|| ended.get(&backing.uuid).copied());
        }
        Ok(())
    }

    /// Takes an index out of a stream, unless it is the last with documents.
    /// The last of a failure store may go: the next failure gets a new one.
    pub fn remove_index(&mut self, name: &str, row: Row, index: &str) -> Result<()> {
        let stream = self.get_mut(name)?;
        let place = stream.row(row).iter().position(|backing| backing.index == index);
        let Some(place) = place else {
            let to = if row == Row::Failures { " failure store" } else { "" };
            return Err(Error::invalid(format!("index [{index}] not found in data stream [{name}]{to}")));
        };
        if row == Row::Data && place + 1 == stream.indexes.len() {
            return Err(Error::invalid(format!(
                "cannot remove backing index [{index}] of data stream [{name}] because it is the write index"
            )));
        }
        if place + 1 == stream.row(row).len() {
            stream.failures.rollover_on_write = true;
        }
        stream.row_mut(row).remove(place);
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

fn check_room(name: &str, row: &[Backing]) -> Result<()> {
    if row.len() < MAX_INDEXES {
        return Ok(());
    }
    Err(Error::invalid(format!("data stream [{name}] has {MAX_INDEXES} indexes already")))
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
    } else if let Some(prefix) = [PREFIX, FAILURES_PREFIX].iter().find(|prefix| name.starts_with(**prefix)) {
        format!("must not start with '{prefix}'")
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
pub fn index_name(stream: &str, row: Row, day: &str, generation: u64) -> String {
    let prefix = if row == Row::Failures { FAILURES_PREFIX } else { PREFIX };
    format!("{prefix}{stream}-{day}-{generation:06}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backing(n: u64) -> Backing {
        Backing { index: format!("i{n}"), uuid: format!("u{n}"), ended_at_ms: None }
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
            lifecycle: None,
            failures: Failures::default(),
        }
    }

    #[test]
    fn indexes_come_and_go() {
        let mut streams = Streams::default();
        streams.create("logs", stream(1)).unwrap();
        assert!(streams.create("logs", stream(9)).is_err());
        assert!(streams.create("others", stream(1)).is_err());
        streams.change("logs", |stream| stream.rollover_on_write = true).unwrap();
        let data = Row::Data;
        streams.move_on("logs", data, Some(&backing(1)), backing(2), 2, None).unwrap();
        // Somebody else has just done that.
        let again = streams.move_on("logs", data, Some(&backing(1)), backing(3), 2, None);
        assert!(matches!(again, Err(Error::Conflict(_))));
        streams.move_on("logs", data, Some(&backing(2)), backing(3), 7, Some(70)).unwrap();
        streams.add("logs", data, backing(0)).unwrap();
        streams.add("logs", data, backing(0)).unwrap();
        assert!(streams.remove_index("logs", data, "i3").is_err());
        streams.remove_index("logs", data, "i2").unwrap();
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
            ("logs,metrics,x", false, "logs metrics", "x/"),
            ("*,m*", false, "logs", "/m*"),
            ("*,x*", true, "logs metrics", "/x*"),
            ("*,-logs", true, "metrics", "/"),
        ] {
            let Selected { streams, missing: none, unmatched } = streams.select(expression, hidden);
            let names: Vec<&str> = streams.iter().map(|(name, _)| *name).collect();
            let without = format!("{}/{}", none.join(" "), unmatched.join(" "));
            assert_eq!((names.join(" ").as_str(), without.as_str()), (found, missing), "{expression}");
        }
        streams.delete("metrics");

        let read: Streams = serde_json::from_str(&serde_json::to_string(&streams).unwrap()).unwrap();
        assert_eq!(read, streams);
        assert_eq!(read.of("i1").map(|(name, _)| name), Some("logs"));
        assert!(read.of("i2").is_none());

        let failures = Row::Failures;
        streams.move_on("logs", failures, None, backing(10), 10, None).unwrap();
        let again = streams.move_on("logs", failures, None, backing(11), 11, None);
        assert!(matches!(again, Err(Error::Conflict(_))));
        streams.move_on("logs", failures, Some(&backing(10)), backing(11), 11, Some(110)).unwrap();
        let ended = [("u0", 1), ("u10", 1), ("u11", 1)].map(|(uuid, at)| (uuid.to_string(), at)).into();
        streams.note_ends("logs", failures, &ended).unwrap();
        let known = |streams: &Streams| {
            let logs = streams.get("logs").unwrap();
            logs.failures.indexes.iter().map(|backing| backing.ended_at_ms).collect::<Vec<_>>()
        };
        assert_eq!(known(&streams), [Some(110), None]);
        // In one row of one stream only.
        assert!(streams.add("logs", data, backing(10)).is_err());
        assert!(streams.remove_index("logs", data, "i10").is_err());
        streams.remove_index("logs", failures, "i10").unwrap();
        let (name, logs) = streams.of("i11").unwrap();
        assert_eq!((name, logs.generation, logs.all().count()), ("logs", 12, 4));
        assert_eq!(logs.writes_to("i11"), Some(failures));
        assert_eq!((logs.writes_to("i3"), logs.writes_to("i1")), (Some(data), None));
        let read: Streams = serde_json::from_str(&serde_json::to_string(&streams).unwrap()).unwrap();
        assert_eq!(read, streams);
        // What was added is not for new failures, nor is what is left when
        // the last one is taken out.
        let state = |streams: &Streams| {
            let store = &streams.get("logs").unwrap().failures;
            (store.rollover_on_write, store.indexes.len())
        };
        streams.add("logs", failures, backing(9)).unwrap();
        assert_eq!(state(&streams), (false, 2));
        streams.remove_index("logs", failures, "i11").unwrap();
        assert_eq!(state(&streams), (true, 1));
        streams.move_on("logs", failures, Some(&backing(9)), backing(12), 12, None).unwrap();
        assert_eq!(state(&streams), (false, 2));
        for index in ["i12", "i9"] {
            streams.remove_index("logs", failures, index).unwrap();
        }
        let mut fresh = Streams::default();
        fresh.create("logs", stream(1)).unwrap();
        fresh.add("logs", failures, backing(9)).unwrap();
        assert_eq!(state(&fresh), (true, 1));
        streams.delete("logs");
        assert_eq!(streams, Streams::default());
        // Whoever goes by the last index must find one.
        assert!(serde_json::from_str::<Streams>(r#"{"x":{"id":"a","generation":1,"indexes":[]}}"#).is_err());
    }
}
