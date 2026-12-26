//! What belongs to the whole cluster rather than to one index: aliases,
//! templates, settings of the cluster.
//!
//! It is one JSON object with a named section for each of these. Like a
//! manifest it is versioned: a change is a new object, written only if nobody
//! else has written that version, so changes made at the same time through
//! different nodes all take effect, one after the other. A change to one
//! section is atomic, however much of it changes.
//!
//! To keep something new here, give it a type and a name:
//!
//! ```
//! # use ruskdb_metastore::{Registry, Section};
//! #[derive(Default, serde::Serialize, serde::Deserialize)]
//! struct Notes(std::collections::BTreeMap<String, String>);
//!
//! impl Section for Notes {
//!     const NAME: &'static str = "notes";
//! }
//!
//! # async fn example(registry: &Registry) -> ruskdb_common::Result<()> {
//! registry
//!     .update(|notes: &mut Notes| {
//!         notes.0.insert("monday".into(), "more disks".into());
//!         Ok(())
//!     })
//!     .await?;
//! let notes = registry.read::<Notes>(std::time::Duration::from_secs(60)).await?;
//! assert_eq!(notes.0["monday"], "more disks");
//! # Ok(())
//! # }
//! ```
//!
//! A node sees its own changes at once, and those of others once what it
//! knows is older than it said it would accept. Sections are read whole by
//! every node whenever anything changes, so what is large, or changes with
//! every request, belongs in objects of its own.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::RwLock;
use ruskdb_common::{Error, Result, StoredScripts};
use ruskdb_storage::Storage;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{KNOWN_FOR, MAX_COMMIT_ATTEMPTS, newest_of, now_ms, version_of};

const FOLDER: &str = "system/registry";

/// The newest format of the object. A node refuses what is newer, rather
/// than drop what it does not understand with its next change.
const FORMAT: u32 = 1;

/// Largest the object may become. Every node reads all of it after a change.
const MAX_BYTES: usize = 16 << 20;

/// Something kept in the registry.
pub trait Section: Serialize + DeserializeOwned + Default + Send + Sync + 'static {
    /// Its name there, for good: another name is another section, and what
    /// was in this one is no longer found.
    const NAME: &'static str;
}

impl Section for StoredScripts {
    const NAME: &'static str = "scripts";
}

#[derive(Serialize, Deserialize)]
struct Stored {
    format: u32,
    /// Made up once, when something is first registered.
    cluster_uuid: String,
    changed_at_ms: u64,
    /// Tells this from what another node would have written, had it been
    /// faster: that may be the same otherwise.
    #[serde(default)]
    written: String,
    /// Those this version knows nothing about are kept as they are.
    sections: BTreeMap<String, Box<RawValue>>,
}

/// A section as it was read, and what it means once somebody has asked.
struct Held {
    json: Box<RawValue>,
    parsed: OnceLock<Arc<dyn Any + Send + Sync>>,
}

impl Held {
    fn new(json: Box<RawValue>) -> Arc<Self> {
        Arc::new(Self { json, parsed: OnceLock::new() })
    }

    fn parse<S: Section>(&self) -> Result<S> {
        serde_json::from_str(self.json.get())
            .map_err(|e| Error::Internal(format!("cannot read [{}] of the registry: {e}", S::NAME)))
    }

    fn get<S: Section>(&self) -> Result<Arc<S>> {
        if let Some(parsed) = self.parsed.get()
            && let Ok(parsed) = parsed.clone().downcast::<S>()
        {
            return Ok(parsed);
        }
        let parsed: Arc<S> = Arc::new(self.parse()?);
        let _ = self.parsed.set(parsed.clone());
        Ok(parsed)
    }
}

/// What a store says about the object of a version.
#[derive(Clone, PartialEq)]
struct Found {
    tag: Option<String>,
    written_at_ms: u64,
}

#[derive(Default)]
struct State {
    /// Zero as long as nothing has been registered.
    version: u64,
    /// `None` if this was not read, but written here.
    found: Option<Found>,
    cluster_uuid: String,
    changed_at_ms: u64,
    sections: BTreeMap<String, Arc<Held>>,
}

impl State {
    fn decode(version: u64, bytes: &[u8], before: Option<&State>) -> Result<Self> {
        let corrupt = |e| Error::Internal(format!("corrupt registry version {version}: {e}"));
        #[derive(Deserialize)]
        struct Header {
            format: u32,
        }
        let Header { format } = serde_json::from_slice(bytes).map_err(corrupt)?;
        if format > FORMAT {
            return Err(Error::Internal(format!(
                "the registry was written by a newer version of RuskDB (format {format}; this version reads up \
                 to {FORMAT})"
            )));
        }
        let stored: Stored = serde_json::from_slice(bytes).map_err(corrupt)?;
        // A section that has not changed need not be parsed again.
        let held = |name: &str, json: Box<RawValue>| {
            let known = before.and_then(|before| before.sections.get(name));
            known.filter(|known| known.json.get() == json.get()).cloned().unwrap_or_else(|| Held::new(json))
        };
        let sections = stored.sections.into_iter().map(|(name, json)| (name.clone(), held(&name, json)));
        Ok(Self {
            version,
            found: None,
            cluster_uuid: stored.cluster_uuid,
            changed_at_ms: stored.changed_at_ms,
            sections: sections.collect(),
        })
    }

    fn encode(&self) -> Result<Bytes> {
        let sections = self.sections.iter().map(|(name, held)| (name.clone(), held.json.clone()));
        let stored = Stored {
            format: FORMAT,
            cluster_uuid: self.cluster_uuid.clone(),
            changed_at_ms: self.changed_at_ms,
            written: ulid::Ulid::new().to_string().to_lowercase(),
            sections: sections.collect(),
        };
        serde_json::to_vec(&stored).map(Bytes::from).map_err(Error::internal)
    }

    /// Whether this is what a store has listed.
    fn is(&self, version: u64, found: &Found) -> bool {
        self.version == version && found.tag.is_some() && self.found.as_ref() == Some(found)
    }

    /// The number of the version that is made of this one. Nobody else can
    /// make another of the same number.
    ///
    /// In a place that is begun anew, the numbers go on from the time of the
    /// first one, by the clock of the store. So they are higher than all there
    /// were before, and whoever still goes by those can neither write over a
    /// new version nor take it for an old one and remove it. The first one is
    /// always 1, for only one of many who begin at once to succeed.
    fn next(&self, is_watchful: bool) -> u64 {
        let begun_at = self.found.as_ref().filter(|_| is_watchful && self.version == 1);
        begun_at.map_or(0, |found| found.written_at_ms).max(self.version + 1)
    }

    fn get<S: Section>(&self) -> Result<Arc<S>> {
        self.sections.get(S::NAME).map_or_else(|| Ok(Arc::default()), |held| held.get())
    }

    fn to_edit<S: Section>(&self) -> Result<S> {
        self.sections.get(S::NAME).map_or_else(|| Ok(S::default()), |held| held.parse())
    }

    /// The section as it is to be from now on, if that is something else.
    fn edited<S: Section>(&self, section: &S) -> Result<Option<Edited>> {
        let held = encode(section)?;
        let same = match self.sections.get(S::NAME) {
            Some(before) => before.json.get() == held.json.get(),
            None => encode(&S::default())?.json.get() == held.json.get(),
        };
        Ok((!same).then_some((S::NAME, held)))
    }

    fn edit_both<A: Section, B: Section, T>(
        &self,
        edit: impl FnOnce(&mut A, &mut B) -> Result<T>,
    ) -> Result<(T, Vec<Edited>)> {
        let (mut a, mut b) = (self.to_edit::<A>()?, self.to_edit::<B>()?);
        let result = edit(&mut a, &mut b)?;
        Ok((result, self.edited(&a)?.into_iter().chain(self.edited(&b)?).collect()))
    }
}

type Edited = (&'static str, Arc<Held>);

fn encode<S: Section>(section: &S) -> Result<Arc<Held>> {
    let held = Held::new(serde_json::value::to_raw_value(section).map_err(Error::internal)?);
    // What cannot be read again is lost, and all else in here with it.
    if held.parse::<S>().is_err() {
        return Err(Error::invalid(format!("[{}] cannot be stored: nested too deeply", S::NAME)));
    }
    Ok(held)
}

struct Known {
    state: Arc<State>,
    checked_at: Instant,
    /// When it was written here, or somebody began to look for it.
    since: Instant,
}

struct Inner {
    storage: Storage,
    known: RwLock<Option<Known>>,
    /// Changes made through one node wait for each other instead of racing.
    turn: tokio::sync::Mutex<()>,
    is_watchful: bool,
}

/// See the [module](self).
#[derive(Clone)]
pub struct Registry {
    inner: Arc<Inner>,
}

fn key(version: u64) -> String {
    format!("{FOLDER}/{version:020}.json")
}

fn gone() -> Error {
    Error::Storage("versions of the registry are listed but cannot be found".into())
}

impl Registry {
    pub fn new(storage: Storage) -> Self {
        Self::open(storage, false)
    }

    /// One in a place that others may empty and begin anew. What is known is
    /// not trusted to be still there then: whoever asks for the newest version
    /// gets the newest that is there, even if a higher one was known.
    pub fn watchful(storage: Storage) -> Self {
        Self::open(storage, true)
    }

    fn open(storage: Storage, is_watchful: bool) -> Self {
        let (known, turn) = (RwLock::default(), Default::default());
        Self { inner: Arc::new(Inner { storage, known, turn, is_watchful }) }
    }

    /// The sections that something has been put into.
    pub async fn sections(&self, max_staleness: Duration) -> Result<Vec<String>> {
        Ok(self.state(max_staleness).await?.sections.keys().cloned().collect())
    }

    /// A section as it was at most `max_staleness` ago. One that nothing has
    /// been put into yet is its default.
    pub async fn read<S: Section>(&self, max_staleness: Duration) -> Result<Arc<S>> {
        self.state(max_staleness).await?.get()
    }

    /// Two sections as they were at the same moment.
    pub async fn read_both<A: Section, B: Section>(
        &self,
        max_staleness: Duration,
    ) -> Result<(Arc<A>, Arc<B>)> {
        let state = self.state(max_staleness).await?;
        Ok((state.get()?, state.get()?))
    }

    /// Sections as they are stored, for keeping them elsewhere. Those that
    /// nothing has been put into yet are left out.
    pub async fn raw(
        &self,
        names: &[&str],
        max_staleness: Duration,
    ) -> Result<BTreeMap<String, Box<RawValue>>> {
        let state = self.state(max_staleness).await?;
        let raw = |name: &&str| Some((name.to_string(), state.sections.get(*name)?.json.clone()));
        Ok(names.iter().filter_map(raw).collect())
    }

    /// Changes a section, and returns what `edit` does once that is durable.
    /// An `edit` that fails changes nothing, and one that leaves the section
    /// as it was writes nothing. It is called again when another node was
    /// faster, with what that has left.
    pub async fn update<S: Section, T>(&self, mut edit: impl FnMut(&mut S) -> Result<T>) -> Result<T> {
        self.change(|base| {
            let mut section = base.to_edit::<S>()?;
            let result = edit(&mut section)?;
            Ok((result, base.edited(&section)?.into_iter().collect()))
        })
        .await
    }

    /// Changes two sections at once, for what holds between them.
    pub async fn update_both<A: Section, B: Section, T>(
        &self,
        mut edit: impl FnMut(&mut A, &mut B) -> Result<T>,
    ) -> Result<T> {
        self.change(|base| base.edit_both(&mut edit)).await
    }

    /// Changes two sections at once by what a third one says at that moment.
    pub async fn update_both_by<A: Section, B: Section, C: Section, T>(
        &self,
        mut edit: impl FnMut(&mut A, &mut B, &C) -> Result<T>,
    ) -> Result<T> {
        self.change(|base| {
            let by = base.get::<C>()?;
            base.edit_both(|a, b| edit(a, b, &by))
        })
        .await
    }

    async fn change<T>(&self, mut edit: impl FnMut(&State) -> Result<(T, Vec<Edited>)>) -> Result<T> {
        let _turn = self.inner.turn.lock().await;
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            // Not what is merely known: whether something exists, say, must
            // not be decided by what another node has changed since.
            let base = self.state(Duration::ZERO).await?;
            let (result, sections) = edit(&base)?;
            if sections.is_empty() || self.commit(&base, sections).await? {
                return Ok(result);
            }
        }
        Err(Error::Unavailable(format!("registry: lost {MAX_COMMIT_ATTEMPTS} commit races in a row")))
    }

    /// Publishes `base` with these sections changed. False if somebody else
    /// took the version.
    async fn commit(&self, base: &State, changed: Vec<Edited>) -> Result<bool> {
        let names = changed.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
        let mut sections = base.sections.clone();
        sections.extend(changed.into_iter().map(|(name, held)| (name.to_string(), held)));
        let cluster_uuid = match base.cluster_uuid.is_empty() {
            true => ulid::Ulid::new().to_string().to_lowercase(),
            false => base.cluster_uuid.clone(),
        };
        let version = base.next(self.inner.is_watchful);
        let next = State { version, found: None, cluster_uuid, changed_at_ms: now_ms(), sections };
        let (key, body) = (key(next.version), next.encode()?);
        if body.len() > MAX_BYTES {
            return Err(Error::invalid(format!(
                "[{names}] would be too large: aliases, templates and all else that belongs to the cluster may \
                 take {} MiB together",
                MAX_BYTES >> 20
            )));
        }
        // An object found in place may be this one: see `Metastore::write`.
        let written = self.inner.storage.put_if_absent(&key, body.clone()).await?
            || self.inner.storage.get(&key).await? == Some(body);
        if written {
            self.remember(next);
        }
        Ok(written)
    }

    async fn state(&self, max_staleness: Duration) -> Result<Arc<State>> {
        let known = self.inner.known.read().as_ref().map(|known| (known.state.clone(), known.checked_at));
        let Some((state, checked_at)) = known else { return self.look().await };
        // As for manifests: asking for the next version is cheap, and right
        // as long as it cannot have been purged.
        match checked_at.elapsed() {
            age if age <= max_staleness && !max_staleness.is_zero() => Ok(state),
            _ if self.inner.is_watchful => self.look().await,
            age if age < KNOWN_FOR => {
                let asked_at = Instant::now();
                if self.inner.storage.get(&key(state.version + 1)).await?.is_some() {
                    return self.look_up(Some(&state)).await;
                }
                if let Some(known) = self.inner.known.write().as_mut()
                    && known.state.version == state.version
                {
                    known.checked_at = asked_at;
                }
                Ok(state)
            }
            _ => self.look().await,
        }
    }

    /// Finds the newest version, whatever is known.
    async fn look(&self) -> Result<Arc<State>> {
        if !self.inner.is_watchful {
            return self.look_up(None).await;
        }
        let storage = &self.inner.storage;
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let began = Instant::now();
            let listed = storage.list(FOLDER, None).await?;
            let newest = listed.iter().rev().find_map(|object| Some((version_of(&object.path)?, object)));
            let Some((version, object)) = newest else {
                return Ok(self.replace(State::default(), began));
            };
            let found = Found { tag: object.tag.clone(), written_at_ms: object.modified_at_ms };
            let before = self.inner.known.read().as_ref().map(|known| known.state.clone());
            if let Some(state) = before.as_ref().filter(|state| state.is(version, &found)) {
                return Ok(self.replace(state.clone(), began));
            }
            // Purged between the two requests: look again.
            let Some(bytes) = storage.get(&object.path).await? else { continue };
            let state = State::decode(version, &bytes, before.as_deref())?;
            return Ok(self.replace(State { found: Some(found), ..state }, began));
        }
        Err(gone())
    }

    /// Goes by what somebody has found who began to look at that moment,
    /// unless something was found or written since.
    fn replace(&self, state: impl Into<Arc<State>>, began: Instant) -> Arc<State> {
        let mut known = self.inner.known.write();
        match &*known {
            Some(known) if known.since > began => known.state.clone(),
            _ => {
                let state = state.into();
                *known = Some(Known { state: state.clone(), checked_at: began, since: began });
                state
            }
        }
    }

    /// Finds the newest version, among those after `known` if there is one.
    async fn look_up(&self, known: Option<&State>) -> Result<Arc<State>> {
        let storage = &self.inner.storage;
        let after = known.map(|known| key(known.version));
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let listed = storage.list(FOLDER, after.as_deref()).await?;
            let Some((version, newest)) = newest_of(&listed) else {
                return Ok(self.remember(State::default()));
            };
            // Purged between the two requests: look again.
            let Some(bytes) = storage.get(newest).await? else { continue };
            return Ok(self.remember(State::decode(version, &bytes, known)?));
        }
        Err(gone())
    }

    fn remember(&self, state: State) -> Arc<State> {
        let mut known = self.inner.known.write();
        match &*known {
            // Never let a slow reader replace a newer version.
            Some(known) if known.state.version > state.version => known.state.clone(),
            _ => {
                let state = Arc::new(state);
                let now = Instant::now();
                *known = Some(Known { state: state.clone(), checked_at: now, since: now });
                state
            }
        }
    }

    /// Looks for changes made through other nodes.
    pub async fn refresh(&self) -> Result<()> {
        self.state(Duration::ZERO).await.map(|_| ())
    }

    /// Tells this cluster from others. `None` until something is registered.
    pub async fn cluster_uuid(&self, max_staleness: Duration) -> Result<Option<String>> {
        let state = self.state(max_staleness).await?;
        Ok(Some(state.cluster_uuid.clone()).filter(|uuid| !uuid.is_empty()))
    }

    /// How often anything has been changed.
    pub async fn version(&self, max_staleness: Duration) -> Result<u64> {
        Ok(self.state(max_staleness).await?.version)
    }

    /// Removes versions that have been superseded for `grace`, which must be
    /// longer than a node goes without listing them. Returns how many.
    pub async fn purge(&self, grace: Duration) -> Result<usize> {
        let newest = self.look().await?;
        if Duration::from_millis(now_ms().saturating_sub(newest.changed_at_ms)) < grace {
            return Ok(0);
        }
        let is_old = |path: &String| version_of(path).is_some_and(|version| version < newest.version);
        let listed = self.inner.storage.list(FOLDER, None).await?;
        let old: Vec<String> = listed.into_iter().map(|o| o.path).filter(is_old).collect();
        let removed = old.len();
        self.inner.storage.delete_all(old).await?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_storage::StorageOptions;

    use super::*;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Words(BTreeMap<String, u32>);
    impl Section for Words {
        const NAME: &'static str = "words";
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Limits {
        most: Option<u32>,
    }
    impl Section for Limits {
        const NAME: &'static str = "limits";
    }

    fn storage() -> Storage {
        Storage::from_uri("memory://", StorageOptions::default()).unwrap()
    }

    async fn put(registry: &Registry, word: &str, n: u32) {
        let edit = |words: &mut Words| {
            words.0.insert(word.into(), n);
            Ok(())
        };
        registry.update(edit).await.unwrap();
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn nodes_changing_it_at_once_lose_nothing() {
        let storage = storage();
        let nodes = (0..6).map(|node| {
            let registry = Registry::new(storage.clone());
            tokio::spawn(async move {
                for n in 0..5 {
                    put(&registry, &format!("{node}-{n}"), n).await;
                    let count = |limits: &mut Limits| {
                        limits.most = Some(limits.most.unwrap_or(0) + 1);
                        Ok(())
                    };
                    registry.update(count).await.unwrap();
                }
            })
        });
        for node in nodes.collect::<Vec<_>>() {
            node.await.unwrap();
        }
        let registry = Registry::new(storage);
        assert_eq!(registry.read::<Words>(LONG).await.unwrap().0.len(), 30);
        assert_eq!(registry.read::<Limits>(LONG).await.unwrap().most, Some(30));
        assert_eq!(registry.version(LONG).await.unwrap(), 60);
    }

    #[tokio::test]
    async fn a_node_sees_its_own_changes_at_once_and_others_in_time() {
        let storage = storage();
        let (a, b) = (Registry::new(storage.clone()), Registry::new(storage.clone()));
        assert!(b.read::<Words>(LONG).await.unwrap().0.is_empty());
        assert_eq!(b.cluster_uuid(LONG).await.unwrap(), None);
        put(&a, "x", 1).await;
        let before = storage.stats();
        assert_eq!(a.read::<Words>(LONG).await.unwrap().0["x"], 1);
        assert!(b.read::<Words>(LONG).await.unwrap().0.is_empty(), "known well enough");
        assert_eq!(storage.stats().gets, before.gets, "without asking the bucket");
        assert_eq!(b.read::<Words>(Duration::ZERO).await.unwrap().0["x"], 1);
        assert_eq!(a.cluster_uuid(LONG).await.unwrap(), b.cluster_uuid(LONG).await.unwrap());

        // What is unchanged is not even parsed again.
        let words = b.read::<Words>(LONG).await.unwrap();
        let raise = |limits: &mut Limits| {
            limits.most = Some(3);
            Ok(())
        };
        a.update(raise).await.unwrap();
        b.refresh().await.unwrap();
        assert_eq!(b.read::<Limits>(LONG).await.unwrap().most, Some(3));
        assert!(Arc::ptr_eq(&words, &b.read::<Words>(LONG).await.unwrap()));
    }

    #[tokio::test]
    async fn an_edit_that_fails_or_changes_nothing_writes_nothing() {
        let storage = storage();
        let registry = Registry::new(storage.clone());
        put(&registry, "x", 1).await;
        let puts = storage.stats().puts;
        let failed = registry.update(|words: &mut Words| {
            words.0.clear();
            Err::<(), _>(Error::invalid("no"))
        });
        assert_eq!(failed.await, Err(Error::invalid("no")));
        put(&registry, "x", 1).await;
        let large = "x".repeat(MAX_BYTES);
        let refused = registry.update(|words: &mut Words| Ok(words.0.insert(large.clone(), 1))).await;
        assert!(refused.unwrap_err().to_string().contains("too large"));
        assert_eq!(storage.stats().puts, puts);
        assert_eq!(registry.read::<Words>(Duration::ZERO).await.unwrap().0.len(), 1);
    }

    #[tokio::test]
    async fn two_sections_change_together_or_not_at_all() {
        let registry = Registry::new(storage());
        let move_one = |words: &mut Words, limits: &mut Limits| {
            words.0.insert("x".into(), 1);
            limits.most = Some(limits.most.map_or(1, |most| most + 1));
            if words.0.contains_key("full") { Err(Error::invalid("full")) } else { Ok(()) }
        };
        registry.update_both(move_one).await.unwrap();
        put(&registry, "full", 1).await;
        registry.update_both(move_one).await.unwrap_err();
        let (words, limits) = registry.read_both::<Words, Limits>(LONG).await.unwrap();
        assert_eq!((words.0.len(), limits.most, registry.version(LONG).await.unwrap()), (2, Some(1), 2));
    }

    #[tokio::test]
    async fn what_other_versions_wrote_is_kept_or_refused() {
        let storage = storage();
        let newer = r#"{"format":1,"cluster_uuid":"u","changed_at_ms":1,"also":0,
                        "sections":{"pipelines":{"p":[1.10]},"limits":"?"}}"#;
        storage.put(&key(4), Bytes::from_static(newer.as_bytes())).await.unwrap();
        storage.put(&format!("{FOLDER}/copy.json"), Bytes::from_static(b"{")).await.unwrap();
        let registry = Registry::new(storage.clone());
        put(&registry, "x", 1).await;
        let written = storage.get(&key(5)).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&written).contains(r#""pipelines":{"p":[1.10]}"#));
        // A damaged section does not take the others with it.
        assert!(matches!(registry.read::<Limits>(LONG).await, Err(Error::Internal(_))));
        assert_eq!(registry.read::<Words>(LONG).await.unwrap().0["x"], 1);

        storage.put(&key(6), Bytes::from_static(br#"{"format":2}"#)).await.unwrap();
        let clear = |words: &mut Words| {
            words.0.clear();
            Ok(())
        };
        let refused = registry.update(clear).await;
        assert!(refused.unwrap_err().to_string().contains("newer version"));
    }

    #[tokio::test]
    async fn a_place_that_was_emptied_is_noticed() {
        let storage = storage();
        let nodes = [(); 2].map(|()| Registry::watchful(storage.clone()));
        let [a, b] = &nodes;
        for n in 0..5 {
            put(a, "old", n).await;
        }
        assert_eq!(b.read::<Words>(Duration::ZERO).await.unwrap().0["old"], 4);
        let uuid = b.cluster_uuid(LONG).await.unwrap();
        let mut highest = b.version(LONG).await.unwrap();
        // The second time to as many versions as there were before.
        for times in [2, 2, 1] {
            let there = storage.list("", None).await.unwrap().into_iter().map(|object| object.path);
            storage.delete_all(there.collect()).await.unwrap();
            assert!(a.read::<Words>(Duration::ZERO).await.unwrap().0.is_empty());
            tokio::time::sleep(Duration::from_millis(2)).await;
            for n in 0..times {
                put(a, "new", n).await;
            }
            // The other one has seen nothing of that.
            b.purge(Duration::ZERO).await.unwrap();
            let found = b.read::<Words>(LONG).await.unwrap();
            assert_eq!(found.0, BTreeMap::from([("new".to_string(), times - 1)]));
            assert_ne!(b.cluster_uuid(LONG).await.unwrap(), uuid);
            // The first is 1, and what follows is higher than all from before.
            let version = b.version(Duration::ZERO).await.unwrap();
            assert!(if times == 1 { version == 1 } else { version > highest }, "{version}");
            highest = highest.max(version);
        }
        // Whoever asks again and nothing has changed reads nothing.
        let before = storage.stats();
        b.refresh().await.unwrap();
        assert_eq!(storage.stats().gets, before.gets);
        put(b, "more", 1).await;
        assert_eq!(a.read::<Words>(Duration::ZERO).await.unwrap().0.len(), 2);
    }

    #[tokio::test]
    async fn purging_leaves_the_newest_version() {
        let storage = storage();
        let (a, b) = (Registry::new(storage.clone()), Registry::new(storage.clone()));
        assert_eq!(a.purge(Duration::ZERO).await.unwrap(), 0);
        for n in 0..4 {
            put(&a, "x", n).await;
        }
        assert_eq!(a.purge(LONG).await.unwrap(), 0, "too soon");
        assert_eq!(a.purge(Duration::ZERO).await.unwrap(), 3);
        assert_eq!(b.read::<Words>(LONG).await.unwrap().0["x"], 3);
        put(&b, "x", 9).await;
        assert_eq!(a.read::<Words>(Duration::ZERO).await.unwrap().0["x"], 9);
    }
}
