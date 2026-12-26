//! Sets of synonyms.
//!
//! The registry has the name of each set, its version and the object with its
//! rules, and not the rules: every node reads all of the registry whenever
//! anything in it changes. An object with rules is written once,
//! `system/synonyms/{id}.json`, under an id that says nothing about the set,
//! so that a name can be anything.
//!
//! An index says in its manifest which version of each set it uses, see
//! `IndexConfig::synonym_sets`. So a search needs nothing but the manifest to
//! know its rules, and a manifest of before still has those of before.
//!
//! What nothing names any more is removed by [`Metastore::sweep_synonyms`],
//! once it has been like that for longer than anybody works with a manifest
//! or a registry that is out of date.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result, SynonymRules, SynonymVersion};
use ruskdb_storage::Storage;
use serde::{Deserialize, Serialize};

use crate::registry::Section;
use crate::{MAX_COMMIT_ATTEMPTS, Manifest, Metastore};

const FOLDER: &str = "system/synonyms";

/// The newest format of an object with rules.
const FORMAT: u32 = 1;

/// Sets there may be. All nodes know the names of all of them.
pub const MAX_SETS: usize = 10_000;

/// Largest the rules of a set may be together, with their ids. A node needs
/// several times as much memory to search with them.
pub const MAX_SET_BYTES: u64 = 16 << 20;

/// Memory for rules that have been read.
const CACHE_BYTES: u64 = 64 << 20;

/// Longest it may take from writing an object to naming it. What takes longer
/// starts again, as the object may be gone by then.
const NAMED_WITHIN: Duration = Duration::from_secs(60);

/// The sets of the cluster.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SynonymSets {
    /// The number of the last version of any set.
    #[serde(default)]
    last: u64,
    #[serde(default)]
    pub sets: BTreeMap<String, SynonymSet>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SynonymSet {
    #[serde(flatten)]
    pub newest: SynonymVersion,
    /// Every open index that names the set is to have at least this version.
    /// It is older than the newest one if that was not to be used yet.
    pub due: u64,
}

impl Section for SynonymSets {
    const NAME: &'static str = "synonyms";
}

#[derive(Deserialize)]
struct Header {
    format: u32,
}

#[derive(Serialize)]
struct Written<'a> {
    format: u32,
    rules: &'a SynonymRules,
}

#[derive(Deserialize)]
struct Read {
    rules: SynonymRules,
}

/// Where the rules of a version are.
pub fn rules_key(object: &str) -> String {
    format!("{FOLDER}/{object}.json")
}

/// How long rules and their ids are together.
pub fn size_of_rules(rules: &SynonymRules) -> u64 {
    rules.iter().map(|(id, rule)| (id.len() + rule.len()) as u64).sum()
}

fn missing(set: &str) -> Error {
    Problem::new(404, "resource_not_found_exception", format!("synonyms set [{set}] not found")).into()
}

fn check_size(set: &str, rules: &SynonymRules) -> Result<u64> {
    let bytes = size_of_rules(rules);
    match bytes > MAX_SET_BYTES {
        true => Err(Error::invalid(format!(
            "the rules of the synonyms set [{set}] are too long: {bytes} bytes, and there may be {MAX_SET_BYTES}"
        ))),
        false => Ok(bytes),
    }
}

/// The rules that have been read, and what may have to be removed.
pub(crate) struct Shared {
    rules: moka::future::Cache<String, Arc<SynonymRules>>,
    /// Changes of sets made through one node wait for each other, as each of
    /// them writes all the rules of a set.
    turn: tokio::sync::Mutex<()>,
    /// Objects that nothing has named, since this node knows about it.
    unnamed: Mutex<HashMap<String, Instant>>,
}

impl Default for Shared {
    fn default() -> Self {
        let weigh = |_: &String, rules: &Arc<SynonymRules>| {
            let bytes = size_of_rules(rules) + 96 * rules.len() as u64 + 128;
            bytes.min(u32::MAX.into()) as u32
        };
        Self {
            rules: moka::future::Cache::builder().max_capacity(CACHE_BYTES).weigher(weigh).build(),
            turn: Default::default(),
            unnamed: Default::default(),
        }
    }
}

/// The rules in what is found under a key.
pub fn read_rules(key: &str, bytes: &[u8]) -> Result<SynonymRules> {
    let corrupt = |e| Error::Internal(format!("corrupt synonyms {key}: {e}"));
    let Header { format } = serde_json::from_slice(bytes).map_err(corrupt)?;
    if format > FORMAT {
        return Err(Error::Internal(format!("[{key}] was written by a newer version of RuskDB")));
    }
    serde_json::from_slice::<Read>(bytes).map(|read| read.rules).map_err(corrupt)
}

async fn find_rules(storage: &Storage, object: &str) -> Result<Arc<SynonymRules>> {
    let key = rules_key(object);
    let Some(bytes) = storage.get(&key).await? else {
        return Err(Error::Storage(format!("[{key}] is gone")));
    };
    let decode = move || read_rules(&key, &bytes).map(Arc::new);
    tokio::task::spawn_blocking(decode).await.map_err(Error::internal)?
}

/// What it takes to change a set.
#[derive(Debug, Clone, Copy)]
pub struct Change {
    /// Whether it matters which rules there are, and not only whether there is
    /// such a set. Otherwise a set that is there seems empty.
    pub reads: bool,
    /// Whether all indexes that use the set are to follow.
    pub due: bool,
}

/// What a change of a set comes to: its rules from now on, or none if there
/// is to be no such set, and what to tell whoever asked.
pub type Changed<T> = Result<(Option<SynonymRules>, T)>;

impl Metastore {
    /// The sets there are, as they were at most `max_staleness` ago.
    pub async fn synonym_sets(&self, max_staleness: Duration) -> Result<Arc<SynonymSets>> {
        self.registry().read(max_staleness).await
    }

    pub async fn synonym_rules(&self, version: &SynonymVersion) -> Result<Arc<SynonymRules>> {
        let read = find_rules(&self.storage, &version.object);
        let read = self.synonyms.rules.try_get_with_by_ref(&version.object, read);
        read.await.map_err(|error: Arc<Error>| (*error).clone())
    }

    /// The rules of a set as they are now.
    pub async fn rules_of_set(&self, set: &str) -> Result<Arc<SynonymRules>> {
        let mut last = None;
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let sets = self.synonym_sets(Duration::ZERO).await?;
            let version = &sets.sets.get(set).ok_or_else(|| missing(set))?.newest;
            match self.synonym_rules(version).await {
                // Replaced long ago, but not for whoever has just asked. With
                // the same version again it is lost.
                Err(Error::Storage(error)) if last.as_ref() != Some(version) => {
                    tracing::debug!(set, error, "looking for a set of synonyms again");
                    last = Some(version.clone());
                }
                result => return result,
            }
        }
        Err(Error::Unavailable(format!("the synonyms set [{set}] is changing too fast to be read")))
    }

    /// Changes a set and returns what `edit` does, which is given the rules
    /// there are. It is called again if somebody else was faster, with what
    /// they have left, so no change is lost.
    pub async fn change_synonyms<T, F>(&self, set: &str, how: Change, edit: F) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(Option<&SynonymRules>) -> Changed<T> + Send + Sync + 'static,
    {
        let _turn = self.synonyms.turn.lock().await;
        let edit = Arc::new(edit);
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let sets = self.synonym_sets(Duration::ZERO).await?;
            let base = sets.sets.get(set).map(|known| known.newest.clone());
            let rules = match &base {
                Some(base) if how.reads => Some(self.synonym_rules(base).await?),
                other => other.as_ref().map(|_| Arc::default()),
            };
            let (edit, name) = (edit.clone(), set.to_string());
            let work = move || {
                let (next, result) = edit(rules.as_deref())?;
                // What says the same as before need not be written.
                let next = match next {
                    Some(next) if how.reads && rules.as_deref() == Some(&next) => Next::Same,
                    Some(next) => {
                        let bytes = check_size(&name, &next)?;
                        let written = Written { format: FORMAT, rules: &next };
                        let body = serde_json::to_vec(&written).map_err(Error::internal)?;
                        Next::Rules { bytes, body: body.into(), rules: Arc::new(next) }
                    }
                    None => Next::Nothing,
                };
                Ok::<_, Error>((next, result))
            };
            let (next, result) = tokio::task::spawn_blocking(work).await.map_err(Error::internal)??;
            if self.publish(set, base, next, how.due).await? {
                return Ok(result);
            }
        }
        Err(Error::Unavailable(format!("synonyms set [{set}]: lost {MAX_COMMIT_ATTEMPTS} races in a row")))
    }

    /// Makes `next` the newest version of a set, if that is still `base`.
    async fn publish(&self, set: &str, base: Option<SynonymVersion>, next: Next, due: bool) -> Result<bool> {
        let begun = Instant::now();
        let new = match next {
            Next::Same => base.clone(),
            Next::Nothing => None,
            Next::Rules { bytes, body, rules } => {
                let object = ulid::Ulid::new().to_string().to_lowercase();
                let version = SynonymVersion { version: 0, object, rules: rules.len() as u64, bytes };
                self.storage.put(&rules_key(&version.object), body).await?;
                self.synonyms.rules.insert(version.object.clone(), rules).await;
                Some(version)
            }
        };
        let written = new.as_ref().filter(|new| Some(*new) != base.as_ref()).map(|new| new.object.clone());
        let named = self.registry().update(|sets: &mut SynonymSets| {
            let known = sets.sets.get(set);
            if known.map(|known| &known.newest) != base.as_ref() || begun.elapsed() > NAMED_WITHIN {
                return Ok(false);
            }
            let before = known.map_or(0, |known| known.due);
            let Some(mut newest) = new.clone() else {
                sets.sets.remove(set);
                return Ok(true);
            };
            if known.is_none() && sets.sets.len() >= MAX_SETS {
                return Err(Error::invalid(format!("there may be {MAX_SETS} synonyms sets, and there are")));
            }
            if written.is_some() {
                sets.last += 1;
                newest.version = sets.last;
            }
            let due = if due { newest.version } else { before };
            sets.sets.insert(set.to_string(), SynonymSet { newest, due });
            Ok(true)
        });
        let named = named.await;
        // Of the two objects one is not needed.
        let over = match named {
            Ok(true) => base.map(|base| base.object).filter(|_| new.is_none() || written.is_some()),
            _ => written,
        };
        if let Some(object) = over {
            self.synonyms.unnamed.lock().entry(object).or_insert_with(Instant::now);
        }
        named
    }

    /// Whether there may be rules to be removed that this node knows about.
    pub fn has_old_synonyms(&self) -> bool {
        !self.synonyms.unnamed.lock().is_empty()
    }

    /// Removes the objects with rules that nothing has named for `grace`,
    /// which has to be longer than anybody goes by an earlier registry or
    /// manifest. Returns how many.
    pub async fn sweep_synonyms(&self, grace: Duration) -> Result<usize> {
        // In this order: what is named only after it has been looked for was
        // written after that, or is named by the registry.
        let listed = self.storage.list(FOLDER, None).await?;
        let mut objects: HashSet<String> =
            listed.iter().filter_map(|object| id_in(&object.path)).map(String::from).collect();
        let sets = self.synonym_sets(Duration::ZERO).await?;
        for set in sets.sets.values() {
            objects.remove(&set.newest.object);
        }
        let names = if objects.is_empty() { Vec::new() } else { self.list_names().await? };
        for name in names {
            let manifest = match self.refresh(&name).await {
                Ok(manifest) => manifest,
                Err(Error::NotFound(_)) => continue,
                // It may name any of them.
                Err(error) => return Err(error),
            };
            let held = self.held(&name, &manifest.uuid).await?;
            let used = |manifest: &Arc<Manifest>| manifest.config.synonym_sets.clone().into_values();
            for version in std::iter::once(&manifest).chain(&held).flat_map(used) {
                objects.remove(&version.object);
            }
        }
        let over: Vec<String> = {
            let mut unnamed = self.synonyms.unnamed.lock();
            unnamed.retain(|object, _| objects.contains(object));
            for object in objects {
                unnamed.entry(object).or_insert_with(Instant::now);
            }
            let old = unnamed.iter().filter(|(_, since)| since.elapsed() >= grace);
            old.map(|(object, _)| object.clone()).collect()
        };
        self.storage.delete_all(over.iter().map(|object| rules_key(object)).collect()).await?;
        self.synonyms.unnamed.lock().retain(|object, _| !over.contains(object));
        Ok(over.len())
    }
}

/// What is to become of a set.
enum Next {
    Same,
    Nothing,
    Rules { bytes: u64, body: Bytes, rules: Arc<SynonymRules> },
}

/// The id of an object with rules. Anything else in the folder is none.
fn id_in(path: &str) -> Option<&str> {
    let id = path.rsplit('/').next()?.strip_suffix(".json")?;
    (id.len() == 26 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(id)
}

#[cfg(test)]
mod tests {
    use ruskdb_common::IndexConfig;
    use ruskdb_storage::StorageOptions;

    use super::*;
    use crate::{Pin, now_ms};

    const ALL: Change = Change { reads: true, due: true };

    fn storage() -> Storage {
        Storage::from_uri("memory://", StorageOptions::default()).unwrap()
    }

    /// Adds a rule, and says how many there were.
    async fn add(store: &Metastore, set: &str, id: &str, how: Change) -> Result<usize> {
        let id = id.to_string();
        let edit = move |known: Option<&SynonymRules>| {
            let mut rules = known.cloned().unwrap_or_default();
            rules.insert(id.clone(), format!("{id}, x"));
            Ok((Some(rules), known.map_or(0, BTreeMap::len)))
        };
        store.change_synonyms(set, how, edit).await
    }

    async fn objects(storage: &Storage) -> usize {
        storage.list(FOLDER, None).await.unwrap().len()
    }

    #[tokio::test]
    async fn no_rule_gets_lost_between_writers() {
        let storage = storage();
        let mut tasks = Vec::new();
        for node in 0..4 {
            let store = Metastore::new(storage.clone());
            tasks.push(tokio::spawn(async move {
                for n in 0..5 {
                    add(&store, "s", &format!("{node}-{n}"), ALL).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let store = Metastore::new(storage.clone());
        assert_eq!(store.rules_of_set("s").await.unwrap().len(), 20);
        let sets = store.synonym_sets(Duration::ZERO).await.unwrap();
        let SynonymSet { newest, due } = &sets.sets["s"];
        assert_eq!((newest.version, newest.rules, *due), (20, 20, 20));
        assert!(
            matches!(store.rules_of_set("t").await, Err(Error::Problem(problem)) if problem.status == 404)
        );
    }

    #[tokio::test]
    async fn only_what_changes_is_written() {
        let storage = storage();
        let store = Metastore::new(storage.clone());
        add(&store, "s", "1", Change { reads: true, due: false }).await.unwrap();
        let sets = async || store.synonym_sets(Duration::ZERO).await.unwrap().sets.clone();
        let before = sets().await["s"].clone();
        assert_eq!((before.newest.version, before.due), (1, 0));
        assert_eq!(add(&store, "s", "1", ALL).await.unwrap(), 1);
        assert_eq!(sets().await["s"], SynonymSet { due: 1, ..before });
        assert_eq!(objects(&storage).await, 1);

        // An edit that fails changes nothing, and neither do rules that are
        // too long.
        let fails = |_: Option<&SynonymRules>| Err::<(_, ()), _>(Error::invalid("no"));
        assert!(store.change_synonyms("s", ALL, fails).await.is_err());
        let long = |_: Option<&SynonymRules>| {
            Ok((Some(SynonymRules::from([("1".into(), "x".repeat(MAX_SET_BYTES as usize))])), ()))
        };
        assert!(store.change_synonyms("s", ALL, long).await.is_err());
        assert_eq!((sets().await["s"].newest.version, objects(&storage).await), (1, 1));

        // Versions go on even if the set was gone in between.
        store.change_synonyms("s", ALL, |_| Ok((None, ()))).await.unwrap();
        assert!(sets().await.is_empty());
        add(&store, "s", "1", ALL).await.unwrap();
        assert_eq!(sets().await["s"].newest.version, 2);
    }

    /// Rules stay for as long as the registry, an index or a point in time
    /// names them, and a while longer.
    #[tokio::test]
    async fn what_nothing_names_is_removed() {
        let storage = storage();
        let store = Metastore::new(storage.clone());
        let newest = async || store.synonym_sets(Duration::ZERO).await.unwrap().sets["s"].newest.clone();
        let mut versions = Vec::new();
        for id in ["1", "2", "3", "4"] {
            add(&store, "s", id, ALL).await.unwrap();
            versions.push(newest().await);
        }
        let use_version = |version: &SynonymVersion| BTreeMap::from([("s".to_string(), version.clone())]);
        let config =
            IndexConfig { name: "a".into(), synonym_sets: use_version(&versions[0]), ..Default::default() };
        let first = store.create_index(config).await.unwrap();
        store
            .commit("a", |manifest| {
                manifest.config.synonym_sets = use_version(&versions[1]);
                Ok(())
            })
            .await
            .unwrap();
        let until = now_ms() + 60_000;
        store.pin("a", &Pin { version: first.version, until, holder: "h" }).await.unwrap();
        storage.put(&format!("{FOLDER}/other"), Bytes::new()).await.unwrap();

        assert!(store.has_old_synonyms());
        assert_eq!(store.sweep_synonyms(Duration::from_secs(60)).await.unwrap(), 0);
        assert_eq!(store.sweep_synonyms(Duration::ZERO).await.unwrap(), 1);
        assert!(!store.has_old_synonyms());
        // Another node, which has none of it in memory.
        let other = Metastore::new(storage.clone());
        for (n, version) in versions.iter().enumerate() {
            assert_eq!(other.synonym_rules(version).await.is_ok(), n != 2, "{version:?}");
        }
        store.unpin("a", &Pin { version: first.version, until, holder: "h" }).await.unwrap();
        // It has only just learnt that nobody needs them.
        assert_eq!(other.sweep_synonyms(Duration::from_secs(60)).await.unwrap(), 0);
        assert_eq!(other.sweep_synonyms(Duration::ZERO).await.unwrap(), 1);
        store.delete_index("a").await.unwrap();
        assert_eq!(other.sweep_synonyms(Duration::ZERO).await.unwrap(), 1);
        assert_eq!(objects(&storage).await, 2, "the newest, and what is none of ours");
    }
}
