//! What a repository says about its snapshots.
//!
//! All of this is written once and never again, before the catalogue calls
//! the snapshot complete. It may have been written by an earlier version of
//! RuskDB, or by somebody who means harm: nothing in it is taken for a key,
//! and everything is checked before it is used.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::synonyms::SynonymSets;
use ruskdb_metastore::{Alias, Manifest, SplitMeta, Stream};
use ruskdb_storage::Contents;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::Id;
use crate::catalogue::newer;

/// Of a record and of the files of an index. Goes up when an older version of
/// RuskDB would restore something else than what was there.
const FORMAT: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexRecord {
    pub name: String,
    /// Under which its files are found, and those of the same index in other
    /// snapshots.
    pub id: Id,
    pub docs: u64,
    pub splits: usize,
    /// With the one that lists them all.
    pub files: usize,
    pub bytes: u64,
    /// What had to be copied, as no earlier snapshot had it.
    pub new_files: usize,
    pub new_bytes: u64,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
}

/// An index that is missing in a snapshot, although it was to be there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub index: String,
    /// If it got so far that files may have been written down under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    pub reason: String,
}

/// What else belongs to indexes, and what whoever made the snapshot says.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Surroundings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub streams: BTreeMap<String, Stream>,
    /// By index, and then by their names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, BTreeMap<String, Alias>>,
    /// Sections of the registry that belong to the whole cluster, if they
    /// were asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<BTreeMap<String, Box<RawValue>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Box<RawValue>>,
}

/// Everything about a snapshot but the files of its indexes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    format: u32,
    pub name: String,
    /// The version of RuskDB that made it.
    pub version: String,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub indexes: Vec<IndexRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
    /// The sets of synonyms of the cluster, if there were any and they were
    /// asked for. They are kept like an index that has sets for documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synonyms: Option<IndexRecord>,
    pub around: Surroundings,
}

impl Record {
    pub(crate) fn new(name: &str, started_at_ms: u64, around: Surroundings) -> Self {
        Self {
            format: FORMAT,
            name: name.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at_ms,
            ended_at_ms: started_at_ms,
            indexes: Vec::new(),
            failures: Vec::new(),
            synonyms: None,
            around,
        }
    }

    pub fn is_partial(&self) -> bool {
        !self.failures.is_empty()
    }

    /// The indexes under which files may be written down. An answer that got
    /// lost is taken for a failure, and later snapshots may go by a list that
    /// was written all the same.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &Id> {
        let copied = self.indexes.iter().chain(&self.synonyms).map(|index| &index.id);
        copied.chain(self.failures.iter().filter_map(|failure| failure.id.as_ref()))
    }
}

/// A split, a list that is kept beside one, or the rules of a set of synonyms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub id: Id,
    /// The attempt that has copied it, under which it is found.
    pub from: Id,
    pub size: u64,
    /// `None` if the store has copied it and nobody has written down what
    /// is in it: a split from before that was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crc32: Option<u32>,
}

impl File {
    /// Whether this is what the file is to be.
    pub fn is(&self, found: Contents) -> bool {
        found.size == self.size && self.crc32.is_none_or(|crc32| crc32 == found.crc32)
    }
}

/// An index as it was, or the sets of synonyms.
#[derive(Debug, Serialize, Deserialize)]
pub struct Kept {
    format: u32,
    /// As [`Manifest::to_json`] has it, which has a format of its own. Of
    /// synonyms it is what the registry has about them.
    manifest: Box<RawValue>,
    pub files: Vec<File>,
}

impl Kept {
    pub(crate) fn new(manifest: &Manifest, files: Vec<File>) -> Result<Self> {
        // What is no longer part of the index is not copied either.
        let bare = Manifest {
            retired: Vec::new(),
            retired_deletes: Vec::new(),
            tombstones: Vec::new(),
            ..manifest.clone()
        };
        let text = String::from_utf8(bare.to_json()?).map_err(Error::internal)?;
        let manifest = RawValue::from_string(text).map_err(Error::internal)?;
        Ok(Self { format: FORMAT, manifest, files })
    }

    pub(crate) fn of_synonyms(sets: &SynonymSets, files: Vec<File>) -> Result<Self> {
        let manifest = serde_json::value::to_raw_value(sets).map_err(Error::internal)?;
        Ok(Self { format: FORMAT, manifest, files })
    }

    /// The manifest, if there is a file for all that it refers to.
    pub fn manifest(&self, index: &str) -> Result<Manifest> {
        let manifest = Manifest::from_json(index, self.manifest.get().as_bytes())?;
        self.has_all(ids_of(&manifest.splits), &format!("the files of index [{index}]"))?;
        Ok(manifest)
    }

    /// The sets of synonyms, if the rules of all of them are there.
    pub fn synonyms(&self) -> Result<SynonymSets> {
        const WHAT: &str = "the sets of synonyms";
        let sets: SynonymSets =
            serde_json::from_str(self.manifest.get()).map_err(|e| damaged(WHAT, &e.to_string()))?;
        self.has_all(sets.sets.values().map(|set| &set.newest.object), WHAT)?;
        Ok(sets)
    }

    fn has_all<'a>(&self, mut ids: impl Iterator<Item = &'a String>, what: &str) -> Result<()> {
        let files = self.by_id();
        match ids.find(|id| !files.contains_key(id.as_str())) {
            None => Ok(()),
            Some(id) => Err(damaged(what, &format!("[{id}] is missing"))),
        }
    }

    pub fn by_id(&self) -> HashMap<&str, &File> {
        self.files.iter().map(|file| (file.id.as_str(), file)).collect()
    }
}

/// All objects that splits consist of.
pub(crate) fn ids_of(splits: &[SplitMeta]) -> impl Iterator<Item = &String> {
    splits.iter().flat_map(|split| std::iter::once(&split.id).chain(split.lists()))
}

/// What an attempt is to take in, written down before it begins, so that
/// others can tell and clear up after it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    format: u32,
    /// With the id under which the files of the index are written down.
    pub indexes: Vec<(String, Id)>,
    /// Whether it is to have the sets of synonyms.
    #[serde(default)]
    synonyms: bool,
}

impl Plan {
    pub(crate) fn new(indexes: Vec<(String, Id)>, synonyms: bool) -> Self {
        Self { format: FORMAT, indexes, synonyms }
    }

    /// Under which files may have been written down.
    pub(crate) fn into_ids(self) -> impl Iterator<Item = Id> {
        self.indexes.into_iter().map(|(_, id)| id).chain(self.synonyms.then(Id::of_synonyms))
    }
}

pub(crate) trait Written: Serialize + DeserializeOwned {
    /// What it is, for messages.
    const WHAT: &'static str;
}

impl Written for Record {
    const WHAT: &'static str = "the record of a snapshot";
}
impl Written for Kept {
    const WHAT: &'static str = "the list of the files of an index";
}
impl Written for Plan {
    const WHAT: &'static str = "the plan of a snapshot";
}

pub(crate) fn damaged(what: &str, why: &str) -> Error {
    Error::Storage(format!("{what} cannot be read from the repository: {why}"))
}

pub(crate) fn write<T: Written>(written: &T) -> Result<Bytes> {
    serde_json::to_vec(written).map(Bytes::from).map_err(Error::internal)
}

/// What was looked for in a repository.
pub(crate) enum Found<T> {
    There(T),
    Missing,
    /// It will never be read again. Not so if it is from a newer version of
    /// RuskDB, or the store does not answer: these are errors.
    Damaged(Error),
}

impl<T> Found<T> {
    /// For whoever cannot do without.
    pub fn whole(self) -> Result<Option<T>> {
        match self {
            Self::There(found) => Ok(Some(found)),
            Self::Missing => Ok(None),
            Self::Damaged(why) => Err(why),
        }
    }
}

pub(crate) fn read<T: Written>(bytes: &[u8]) -> Result<Found<T>> {
    #[derive(Deserialize)]
    struct Header {
        format: u32,
    }
    match serde_json::from_slice(bytes) {
        Ok(Header { format }) if format > FORMAT => Err(Error::invalid(newer(T::WHAT, format, FORMAT))),
        header => Ok(header
            .and_then(|_| serde_json::from_slice(bytes))
            .map_or_else(|why| Found::Damaged(damaged(T::WHAT, &why.to_string())), Found::There)),
    }
}

/// The id of an index, under which its files are written down. An index from
/// before indexes had one gets another each time, and shares no files.
pub(crate) fn id_of(manifest: &Manifest) -> Id {
    Id::read(&manifest.uuid).unwrap_or_default()
}
