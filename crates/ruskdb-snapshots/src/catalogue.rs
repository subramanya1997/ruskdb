//! Which snapshots a repository has.
//!
//! **A snapshot is what has a line here that says `complete`, and nothing
//! else.** Whatever lies in a repository without that is on its way or left
//! over. The lines are one section of a [`Registry`](ruskdb_metastore::Registry)
//! in the repository, so a change is made at once or not at all, and nobody
//! overwrites what somebody else has changed.
//!
//! Files are shared between snapshots. When may one be deleted? An attempt to
//! make a snapshot refers to files that it copied itself, and to files of
//! snapshots that were complete when its line was added. If one of these is
//! removed meanwhile, its line stays as `removed` and names all attempts that
//! were running at that moment, and while one of them still is, its files
//! count as needed. Therefore a file that belongs to no line that is complete,
//! and to none that is removed and waits, is not needed now, and nobody can
//! come to need it. That holds for every version of the catalogue, and so also
//! for whoever goes by one that is no longer the newest. But they must have
//! seen the lists of files of all that were needed in that version: one that
//! is gone may have handed its files on to a snapshot they know nothing of.
//! So they look again when they have read them, see
//! [`Catalogue::still_needs`].

use std::collections::{BTreeMap, BTreeSet};

use ruskdb_common::{Problem, Result};
use ruskdb_metastore::Section;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::Id;

/// Goes up when something is written here that older versions of RuskDB would
/// misunderstand. They change nothing then, as they cannot know what is
/// needed.
const FORMAT: u32 = 1;

/// Restores that may read from a repository at once.
const MAX_READING: usize = 1000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    Running,
    Complete {
        ended_at_ms: u64,
        /// Without some of the indexes it was to have.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        partial: bool,
    },
    Failed {
        ended_at_ms: u64,
        reason: String,
    },
    /// Not there any more for anybody. Its files are deleted once none of
    /// these attempts is running.
    Removed {
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        waits_for: BTreeSet<Id>,
        /// Others may refer to its files only if it was.
        was_complete: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub name: String,
    /// By the clock of the store, as all others that nodes compare.
    pub started_at_ms: u64,
    #[serde(flatten)]
    pub state: State,
}

/// Somebody who restores a snapshot, which therefore has to stay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub snapshot: Id,
    pub started_at_ms: u64,
}

/// See the [module](self).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Catalogue {
    format: u32,
    snapshots: BTreeMap<Id, Line>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    reading: BTreeMap<Id, Reading>,
}

impl Default for Catalogue {
    fn default() -> Self {
        Self { format: FORMAT, snapshots: BTreeMap::new(), reading: BTreeMap::new() }
    }
}

impl Section for Catalogue {
    const NAME: &'static str = "snapshots";
}

impl<'de> Deserialize<'de> for Catalogue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        #[derive(Deserialize)]
        struct Read {
            format: u32,
            snapshots: Box<RawValue>,
            #[serde(default)]
            reading: Option<Box<RawValue>>,
        }
        let read = Read::deserialize(deserializer)?;
        // First of all: the rest may be something this version cannot read.
        if read.format > FORMAT {
            return Err(D::Error::custom(newer("the repository", read.format, FORMAT)));
        }
        let wrong = |e: serde_json::Error| D::Error::custom(e);
        let reading = read.reading.map(|reading| serde_json::from_str(reading.get())).transpose();
        Ok(Self {
            format: FORMAT,
            snapshots: serde_json::from_str(read.snapshots.get()).map_err(wrong)?,
            reading: reading.map_err(wrong)?.unwrap_or_default(),
        })
    }
}

/// Why something cannot be read that a later version has written.
pub(crate) fn newer(what: &str, format: u32, known: u32) -> String {
    format!(
        "{what} was written by a newer version of RuskDB (format {format}; this version reads up to {known})"
    )
}

/// What came of an attempt to complete a snapshot, or to end it otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Now,
    /// Somebody has said before that it is complete: that was an earlier try
    /// of the same attempt, whose answer got lost.
    Complete,
    /// It has been given up or removed, and must not be completed.
    Gone,
}

fn name_taken(name: &str, why: &str) -> Problem {
    Problem::bad("invalid_snapshot_name_exception", format!("Invalid snapshot name [{name}], {why}"))
}

impl Catalogue {
    /// All that are there, removed ones not among them, oldest first.
    pub fn snapshots(&self) -> impl Iterator<Item = (&Id, &Line)> {
        let mut there: Vec<_> =
            self.snapshots.iter().filter(|(_, line)| !matches!(line.state, State::Removed { .. })).collect();
        there.sort_by_key(|(id, line)| (line.started_at_ms, *id));
        there.into_iter()
    }

    pub fn find(&self, name: &str) -> Option<(&Id, &Line)> {
        self.snapshots().find(|(_, line)| line.name == name)
    }

    pub fn line(&self, id: &Id) -> Option<&Line> {
        self.snapshots.get(id)
    }

    fn is_running(&self, id: &Id) -> bool {
        self.snapshots.get(id).is_some_and(|line| line.state == State::Running)
    }

    pub fn running(&self) -> impl Iterator<Item = (&Id, &Line)> {
        self.snapshots.iter().filter(|(_, line)| line.state == State::Running)
    }

    pub fn reading(&self) -> impl Iterator<Item = (&Id, &Reading)> {
        self.reading.iter()
    }

    /// Those whose files a new attempt may refer to, newest first.
    pub fn complete(&self) -> Vec<Id> {
        let complete = |(id, line): (&Id, &Line)| {
            matches!(line.state, State::Complete { .. }).then(|| (line.started_at_ms, id.clone()))
        };
        let mut found: Vec<(u64, Id)> = self.snapshots.iter().filter_map(complete).collect();
        found.sort_by(|a, b| b.cmp(a));
        found.into_iter().map(|(_, id)| id).collect()
    }

    /// Adds an attempt, and returns what it may refer to.
    pub fn begin(&mut self, id: &Id, name: &str, now_ms: u64, most: usize) -> Result<Vec<Id>> {
        if let Some((_, line)) = self.find(name) {
            return Err(match line.state {
                State::Running => name_taken(name, "snapshot with the same name is already in-progress"),
                _ => name_taken(name, "snapshot with the same name already exists"),
            }
            .into());
        }
        let there = self.snapshots().count();
        if there >= most {
            let reason = format!(
                "Cannot add another snapshot to this repository as it already contains [{there}] snapshots and is \
                 configured to hold up to [{most}] snapshots only."
            );
            return Err(Problem::bad("repository_exception", reason).into());
        }
        let line = Line { name: name.to_string(), started_at_ms: now_ms, state: State::Running };
        self.snapshots.insert(id.clone(), line);
        Ok(self.complete())
    }

    fn settle(&mut self, id: &Id, state: State) -> Settled {
        match self.snapshots.get_mut(id) {
            Some(line) if line.state == State::Running => {
                line.state = state;
                Settled::Now
            }
            Some(line) if matches!(line.state, State::Complete { .. }) => Settled::Complete,
            _ => Settled::Gone,
        }
    }

    /// From now on the snapshot is there.
    pub fn completed(&mut self, id: &Id, partial: bool, now_ms: u64) -> Settled {
        self.settle(id, State::Complete { ended_at_ms: now_ms, partial })
    }

    /// Gives an attempt up. Whoever makes it can no longer complete it.
    pub fn fail(&mut self, id: &Id, reason: &str, now_ms: u64) -> Settled {
        self.settle(id, State::Failed { ended_at_ms: now_ms, reason: reason.to_string() })
    }

    /// Has a snapshot be gone, whatever state it is in. An attempt that runs
    /// finds out before it could complete it.
    pub fn remove(&mut self, id: &Id) -> Result<()> {
        if self.reading.values().any(|reading| reading.snapshot == *id) {
            let reason = "cannot delete a snapshot while it is being restored";
            return Err(Problem::new(503, "concurrent_snapshot_execution_exception", reason).into());
        }
        let running: BTreeSet<Id> = self.running().map(|(id, _)| id.clone()).collect();
        if let Some(line) = self.snapshots.get_mut(id) {
            line.state = match &line.state {
                State::Removed { .. } => return Ok(()),
                State::Complete { .. } => State::Removed { waits_for: running, was_complete: true },
                _ => State::Removed { waits_for: BTreeSet::new(), was_complete: false },
            };
        }
        Ok(())
    }

    fn waits(&self, line: &Line) -> Option<bool> {
        match &line.state {
            State::Removed { waits_for, .. } => Some(waits_for.iter().any(|id| self.is_running(id))),
            _ => None,
        }
    }

    /// Those that were removed and whose files may be deleted now.
    pub fn to_delete(&self) -> Vec<Id> {
        let due = |(_, line): &(&Id, &Line)| self.waits(line) == Some(false);
        self.snapshots.iter().filter(due).map(|(id, _)| id.clone()).collect()
    }

    /// Those whose files are needed: by whoever may restore them, or by an
    /// attempt that may refer to them.
    pub fn needed(&self) -> BTreeSet<Id> {
        let needed = |(_, line): &(&Id, &Line)| {
            matches!(line.state, State::Complete { .. }) || self.waits(line) == Some(true)
        };
        self.snapshots.iter().filter(needed).map(|(id, _)| id.clone()).collect()
    }

    /// Whether all of these are still needed, which means that nothing of
    /// what they consist of has been deleted yet.
    pub fn still_needs(&self, ids: &BTreeSet<Id>) -> bool {
        ids.is_subset(&self.needed())
    }

    /// Forgets what has been removed, once nothing of it is left.
    pub fn forget(&mut self, id: &Id) {
        if self.snapshots.get(id).is_some_and(|line| self.waits(line) == Some(false)) {
            self.snapshots.remove(id);
        }
    }

    /// Keeps a snapshot from being removed until this reader is done.
    /// `false` if it is not there, or not complete.
    pub fn read_by(&mut self, reader: &Id, id: &Id, now_ms: u64) -> Result<bool> {
        if !self.snapshots.get(id).is_some_and(|line| matches!(line.state, State::Complete { .. })) {
            return Ok(false);
        }
        if self.reading.len() >= MAX_READING {
            let reason = format!("{MAX_READING} restores from this repository are running already");
            return Err(Problem::new(429, "concurrent_snapshot_execution_exception", reason).into());
        }
        self.reading.insert(reader.clone(), Reading { snapshot: id.clone(), started_at_ms: now_ms });
        Ok(true)
    }

    pub fn read_no_more(&mut self, reader: &Id) {
        self.reading.remove(reader);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rand::rngs::StdRng;
    use rand::seq::IndexedRandom;
    use rand::{Rng, SeedableRng};

    use super::*;

    fn id(text: &str) -> Id {
        Id::read(text).unwrap()
    }

    #[test]
    fn a_name_is_taken_until_its_snapshot_is_removed() {
        let mut catalogue = Catalogue::default();
        let (a, b, c) = (id("a"), id("b"), id("c"));
        assert!(catalogue.begin(&a, "one", 1, 2).unwrap().is_empty());
        let refused = catalogue.begin(&b, "one", 2, 2).unwrap_err().to_string();
        assert!(refused.contains("in-progress"), "{refused}");
        assert_eq!(catalogue.completed(&a, false, 3), Settled::Now);
        assert_eq!(catalogue.completed(&a, false, 4), Settled::Complete);
        assert_eq!(catalogue.fail(&a, "why", 4), Settled::Complete);
        assert!(catalogue.begin(&b, "one", 2, 2).unwrap_err().to_string().contains("already exists"));
        assert_eq!(catalogue.begin(&b, "two", 5, 2).unwrap(), std::slice::from_ref(&a));
        assert!(catalogue.begin(&c, "three", 6, 2).unwrap_err().to_string().contains("up to [2]"));
        catalogue.remove(&a).unwrap();
        // One that failed keeps its name, for somebody to see why.
        assert_eq!(catalogue.fail(&b, "why", 7), Settled::Now);
        assert_eq!(catalogue.completed(&b, false, 8), Settled::Gone);
        assert!(catalogue.begin(&c, "two", 9, 2).is_err());
        assert!(catalogue.begin(&c, "one", 9, 2).unwrap().is_empty());
    }

    #[test]
    fn what_is_removed_waits_for_attempts_that_may_refer_to_it() {
        let mut catalogue = Catalogue::default();
        let (a, b, c) = (id("a"), id("b"), id("c"));
        catalogue.begin(&a, "a", 1, 9).unwrap();
        catalogue.completed(&a, false, 1);
        catalogue.begin(&b, "b", 2, 9).unwrap();
        catalogue.remove(&a).unwrap();
        catalogue.remove(&a).unwrap();
        // This one has not been told of it.
        catalogue.begin(&c, "c", 3, 9).unwrap();
        assert!(catalogue.to_delete().is_empty());
        assert_eq!(catalogue.needed(), [a.clone()].into());
        catalogue.forget(&a);
        assert!(catalogue.line(&a).is_some());
        catalogue.fail(&b, "", 4);
        assert_eq!(catalogue.to_delete(), std::slice::from_ref(&a));
        assert!(catalogue.needed().is_empty());
        catalogue.forget(&a);
        assert!(catalogue.line(&a).is_none());
        // An attempt that is removed itself can no longer be completed.
        catalogue.remove(&c).unwrap();
        assert_eq!(catalogue.completed(&c, false, 5), Settled::Gone);
        assert_eq!(catalogue.to_delete(), [c]);
    }

    #[test]
    fn what_is_being_restored_stays() {
        let mut catalogue = Catalogue::default();
        let (a, r) = (id("a"), id("r"));
        assert!(!catalogue.read_by(&r, &a, 1).unwrap());
        catalogue.begin(&a, "a", 1, 9).unwrap();
        assert!(!catalogue.read_by(&r, &a, 1).unwrap());
        catalogue.completed(&a, false, 1);
        assert!(catalogue.read_by(&r, &a, 1).unwrap());
        assert!(catalogue.remove(&a).is_err());
        catalogue.read_no_more(&r);
        catalogue.remove(&a).unwrap();
        assert!(!catalogue.read_by(&r, &a, 1).unwrap());
    }

    #[test]
    fn one_from_the_future_is_not_touched() {
        let mut catalogue = Catalogue::default();
        catalogue.begin(&id("a"), "a", 1, 9).unwrap();
        catalogue.completed(&id("a"), true, 2);
        catalogue.begin(&id("b"), "b", 3, 9).unwrap();
        catalogue.remove(&id("a")).unwrap();
        let mut written = serde_json::to_value(&catalogue).unwrap();
        assert_eq!(serde_json::from_value::<Catalogue>(written.clone()).unwrap(), catalogue);
        written["format"] = 2.into();
        written["snapshots"] = "something else".into();
        let refused = serde_json::from_value::<Catalogue>(written).unwrap_err().to_string();
        assert!(refused.contains("format 2; this version reads up to 1"), "{refused}");
    }

    /// Whoever makes a snapshot: what it may refer to, and what it has taken.
    struct Maker {
        id: Id,
        bases: Vec<Id>,
        files: BTreeSet<u32>,
    }

    /// Whoever deletes: the removed snapshot, what is needed as far as they
    /// know, whose lists they have not read yet, and what is to go.
    struct Deleter {
        id: Id,
        needed: BTreeSet<Id>,
        unread: Vec<Id>,
        files: BTreeSet<u32>,
        has_looked_again: bool,
    }

    /// Many who make and delete snapshots, each a step at a time, in any
    /// order, and any of them may stop for good.
    #[test]
    fn no_file_is_deleted_that_somebody_needs() {
        let mut deleted = 0;
        for seed in 0..500 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut catalogue = Catalogue::default();
            let (mut stored, mut last) = (BTreeSet::<u32>::new(), 0);
            let mut manifests = HashMap::<Id, BTreeSet<u32>>::new();
            let (mut makers, mut deleters) = (Vec::<Maker>::new(), Vec::<Deleter>::new());
            for step in 0..400 {
                let now = step as u64;
                match rng.random_range(0..16) {
                    0 | 1 if makers.len() < 3 => {
                        let id = id(&format!("s{step}"));
                        let bases = catalogue.begin(&id, &format!("n{step}"), now, 1000).unwrap();
                        makers.push(Maker { id, bases, files: BTreeSet::new() });
                    }
                    // Takes a file from an earlier one, or copies its own.
                    2..=5 if !makers.is_empty() => {
                        let i = rng.random_range(0..makers.len());
                        let maker = &mut makers[i];
                        let base = maker.bases.choose(&mut rng).filter(|_| rng.random_bool(0.7));
                        // Gone only if this one was given up.
                        let list = base.and_then(|base| manifests.get(base));
                        let taken = list.map(|files| files.iter().copied().collect::<Vec<_>>());
                        match taken.as_ref().and_then(|files| files.choose(&mut rng)) {
                            Some(file) => {
                                maker.files.insert(*file);
                            }
                            None => {
                                last += 1;
                                stored.insert(last);
                                maker.files.insert(last);
                            }
                        }
                    }
                    6 | 7 if !makers.is_empty() => {
                        let maker = makers.swap_remove(rng.random_range(0..makers.len()));
                        manifests.insert(maker.id.clone(), maker.files);
                        if catalogue.completed(&maker.id, false, now) == Settled::Gone {
                            manifests.remove(&maker.id);
                        }
                    }
                    // Taken for dead, rightly or not: it goes on regardless.
                    8 if !makers.is_empty() => {
                        let maker = makers.choose(&mut rng).unwrap();
                        catalogue.fail(&maker.id, "silent", now);
                    }
                    9 => {
                        let there: Vec<Id> = catalogue.snapshots().map(|(id, _)| id.clone()).collect();
                        if let Some(id) = there.choose(&mut rng) {
                            catalogue.remove(id).unwrap();
                        }
                    }
                    10 => {
                        if let Some(id) = catalogue.to_delete().choose(&mut rng).cloned() {
                            let needed = catalogue.needed();
                            let files = manifests.get(&id).cloned().unwrap_or_default();
                            let unread = needed.iter().cloned().collect();
                            deleters.push(Deleter { id, needed, unread, files, has_looked_again: false });
                        }
                    }
                    // Reads a list, looks again, deletes files, or the rest:
                    // any of it may be long after the step before.
                    11.. if !deleters.is_empty() => {
                        let i = rng.random_range(0..deleters.len());
                        let deleter = &mut deleters[i];
                        if let Some(read) = deleter.unread.pop() {
                            let needed = manifests.get(&read).cloned().unwrap_or_default();
                            deleter.files.retain(|file| !needed.contains(file));
                        } else if !deleter.has_looked_again {
                            deleter.has_looked_again = catalogue.still_needs(&deleter.needed);
                            if !deleter.has_looked_again {
                                deleters.swap_remove(i);
                            }
                        } else if !deleter.files.is_empty() {
                            deleted += deleter.files.len();
                            stored.retain(|file| !deleter.files.contains(file));
                            deleter.files.clear();
                        } else {
                            let Deleter { id, .. } = deleters.swap_remove(i);
                            manifests.remove(&id);
                            catalogue.forget(&id);
                        }
                    }
                    _ => {}
                }
                for (id, line) in catalogue.snapshots() {
                    if matches!(line.state, State::Complete { .. }) {
                        assert!(manifests[id].is_subset(&stored), "seed {seed}, step {step}: {id}");
                    }
                }
            }
        }
        assert!(deleted > 1000, "{deleted}");
    }
}
