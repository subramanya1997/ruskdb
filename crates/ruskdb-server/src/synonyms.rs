//! Which rules of which sets of synonyms the indexes search with.
//!
//! An index says in its manifest which version of each set it uses, see
//! `ruskdb_metastore::synonyms`. It gets the newest ones when it is created
//! or opened, and when a set changes or a reload is asked for. Whoever makes
//! an index use sets reads the registry after the manifest it changes, and
//! starts again if somebody else has changed it by then, so an index never
//! goes back to an earlier version.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use futures::StreamExt;
use ruskdb_analysis::{Registry, for_searches_only, needs_all_of_sets, sets_in};
use ruskdb_common::{AnalysisConfig, Error, IndexConfig, Problem, Result, SynonymRules, SynonymVersion};
use ruskdb_metastore::synonyms::{Change, Changed, SynonymSets};
use ruskdb_metastore::{Expand, Manifest};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Node;
use crate::node::SWEEP_GRACE;

/// Most rules there may be in a set, by the settings of the cluster.
pub(crate) const MAX_RULES: &str = "synonyms.max_synonym_rules";

/// Largest the sets of one index may be together. All of their rules are in
/// memory while it is searched.
const MAX_INDEX_BYTES: u64 = 32 << 20;

/// Rules that are analyzed within a few milliseconds.
const QUICK_BYTES: u64 = 256 << 10;

/// Indexes that are looked at or changed at the same time.
const AT_ONCE: usize = 16;

/// How often to look at an index again that others keep changing.
const ATTEMPTS: usize = 16;

pub(crate) struct Care {
    /// Turns at trying rules out, which takes a while with many of them.
    trying: Arc<Semaphore>,
    /// Turns at showing what an analyzer with many rules does. They are apart
    /// from those, as anybody who may search can ask for this.
    showing: Arc<Semaphore>,
    /// Whether what is left over is being waited for.
    sweeping: AtomicBool,
}

impl Default for Care {
    fn default() -> Self {
        let one = || Arc::new(Semaphore::new(1));
        Self { trying: one(), showing: one(), sweeping: AtomicBool::new(false) }
    }
}

/// What has become of the indexes after a change.
#[derive(Default)]
pub(crate) struct Reloaded {
    /// How many indexes there were to look at.
    pub total: usize,
    /// Those that go on as before, and why.
    pub failed: Vec<(String, Error)>,
    /// The analyzers that search with the newest rules now, by index.
    pub analyzers: BTreeMap<String, Vec<String>>,
}

/// What an index would search with.
#[derive(Default)]
struct Pins {
    versions: BTreeMap<String, SynonymVersion>,
    /// What an analyzer that takes no mistakes cannot work with.
    trouble: Option<Error>,
}

/// What it means for an index if its analyzers cannot work with the sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trouble {
    /// It cannot be used until they can.
    Stops,
    /// Nothing changes, and it is an error.
    KeepsAll,
}

fn text_of(error: &Error) -> String {
    let Error::Problem(problem) = error else { return error.to_string() };
    let causes = std::iter::successors(Some(&**problem), |problem| problem.cause.as_deref());
    causes.map(|problem| problem.reason.as_str()).collect::<Vec<_>>().join(": ")
}

/// The analyzers of an index that would be loaded again: those that use a
/// set, or all that may change while it is open.
fn analyzers_of(analysis: &AnalysisConfig, set: Option<&str>) -> Vec<String> {
    let names: BTreeSet<String> = match set {
        Some(set) => sets_in(analysis).remove(set).unwrap_or_default(),
        None => for_searches_only(analysis).into_keys().collect(),
    };
    names.into_iter().collect()
}

fn check_size(versions: &BTreeMap<String, SynonymVersion>) -> Result<()> {
    let bytes: u64 = versions.values().map(|version| version.bytes).sum();
    match bytes > MAX_INDEX_BYTES {
        true => Err(Error::invalid(format!(
            "the synonyms sets that are used together are too large: {bytes} bytes, and there may be \
             {MAX_INDEX_BYTES}"
        ))),
        false => Ok(()),
    }
}

/// Whether an index has yet to follow a change of a set.
fn is_behind(config: &IndexConfig, sets: &SynonymSets) -> bool {
    let is_old = |name: &String| {
        let has = config.synonym_sets.get(name).map_or(0, |version| version.version);
        sets.sets.get(name).is_some_and(|set| has < set.due)
    };
    !config.closed && !sets.sets.is_empty() && sets_in(&config.analysis).keys().any(is_old)
}

impl Node {
    /// The sets as they are right now, for an index that uses any.
    async fn sets_for(&self, analysis: &AnalysisConfig) -> Result<Option<Arc<SynonymSets>>> {
        match sets_in(analysis).is_empty() {
            true => Ok(None),
            false => self.metastore.synonym_sets(Duration::ZERO).await.map(Some),
        }
    }

    async fn pins(&self, config: &IndexConfig, sets: Option<&SynonymSets>) -> Result<Pins> {
        let Some(sets) = sets else { return Ok(Pins::default()) };
        let newest = |name: String| Some((name.clone(), sets.sets.get(&name)?.newest.clone()));
        let versions: BTreeMap<String, SynonymVersion> =
            sets_in(&config.analysis).into_keys().filter_map(newest).collect();
        check_size(&versions)?;
        let trouble = match needs_all_of_sets(&config.analysis) {
            true => self.try_out(&config.analysis, &versions).await?,
            false => None,
        };
        Ok(Pins { versions, trouble })
    }

    /// What stops analyzers from working that need every set and every rule.
    async fn try_out(
        &self,
        analysis: &AnalysisConfig,
        versions: &BTreeMap<String, SynonymVersion>,
    ) -> Result<Option<Error>> {
        let sets = self.search.synonyms(versions).await?;
        let turn = self.synonyms.trying.clone().acquire_owned().await.map_err(Error::internal)?;
        let analysis = analysis.clone();
        let trying = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            Registry::check_sets(&analysis, sets).err()
        });
        trying.await.map_err(Error::internal)
    }

    /// The newest versions of the sets of these names, as far as there are
    /// such sets.
    pub(crate) async fn newest_synonyms(
        &self,
        names: BTreeSet<String>,
    ) -> Result<BTreeMap<String, SynonymVersion>> {
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let sets = self.metastore.synonym_sets(Duration::ZERO).await?;
        let newest = |name: String| Some((name.clone(), sets.sets.get(&name)?.newest.clone()));
        let versions = names.into_iter().filter_map(newest).collect();
        check_size(&versions)?;
        Ok(versions)
    }

    /// A turn at showing what an analyzer with these sets does, to be kept
    /// until that is done. Small ones need none.
    pub(crate) async fn turn_at_showing(
        &self,
        versions: &BTreeMap<String, SynonymVersion>,
    ) -> Result<Option<OwnedSemaphorePermit>> {
        match versions.values().map(|version| version.bytes).sum::<u64>() > QUICK_BYTES {
            true => self.synonyms.showing.clone().acquire_owned().await.map(Some).map_err(Error::internal),
            false => Ok(None),
        }
    }

    /// Gives an index that does not exist yet the newest version of the sets
    /// that it names.
    pub(crate) async fn pin_synonyms(&self, config: &mut IndexConfig) -> Result<()> {
        let sets = self.sets_for(&config.analysis).await?;
        let Pins { versions, trouble } = self.pins(config, sets.as_deref()).await?;
        config.synonym_sets = versions;
        config.unusable = trouble.as_ref().map(text_of);
        Ok(())
    }

    /// Makes sure that a new index has the newest sets.
    pub(crate) async fn catch_up(&self, manifest: Arc<Manifest>) -> Result<Arc<Manifest>> {
        if sets_in(&manifest.config.analysis).is_empty() {
            return Ok(manifest);
        }
        let caught_up = async {
            self.repin(&manifest, None, Trouble::Stops, |_| Ok(())).await?;
            self.metastore.manifest(&manifest.config.name, Duration::MAX).await
        };
        match caught_up.await {
            // It was created all the same, and deleted right after that.
            Err(Error::NotFound(_)) => Ok(manifest),
            result => result,
        }
    }

    /// Changes the configuration of an index and gives it the newest version
    /// of the sets that it names then. `sets` must have been read after the
    /// manifest `known`. Returns whether anything has changed.
    ///
    /// An index that begins to use sets is looked at again after that: a
    /// change that went through all indexes meanwhile has not seen it.
    pub(crate) async fn repin(
        &self,
        known: &Arc<Manifest>,
        mut sets: Option<Arc<SynonymSets>>,
        trouble: Trouble,
        edit: impl Fn(&mut IndexConfig) -> Result<()>,
    ) -> Result<bool> {
        let mut known = known.clone();
        let mut any = false;
        for _ in 0..ATTEMPTS {
            let mut next = known.config.clone();
            edit(&mut next)?;
            if sets.is_none() {
                sets = self.sets_for(&next.analysis).await?;
            }
            let pins = self.pins(&next, sets.take().as_deref()).await?;
            next.synonym_sets = pins.versions;
            next.unusable = match (pins.trouble, trouble) {
                (Some(error), Trouble::KeepsAll) => return Err(error),
                (error, _) => error.as_ref().map(text_of),
            };
            let is_as_known = |config: &IndexConfig| {
                (config.closed, &config.unusable, &config.synonym_sets, &config.analysis)
                    == (
                        known.config.closed,
                        &known.config.unusable,
                        &known.config.synonym_sets,
                        &known.config.analysis,
                    )
            };
            let too_late = AtomicBool::new(false);
            let changed = self.reconfigure(&known, |config| {
                too_late.store(!is_as_known(config), Relaxed);
                if too_late.load(Relaxed) {
                    return Err(Error::Conflict("the index has been changed".into()));
                }
                edit(config)?;
                config.synonym_sets = next.synonym_sets.clone();
                config.unusable = next.unusable.clone();
                Ok(())
            });
            let changed = changed.await;
            if !too_late.load(Relaxed) {
                let changed = changed?;
                any |= changed;
                let is_done = !changed || trouble == Trouble::KeepsAll || sets_in(&next.analysis).is_empty();
                if is_done {
                    return Ok(any);
                }
            }
            known = self.metastore.refresh(&known.config.name).await?;
        }
        Err(Error::Unavailable(format!("index [{}] is changing too fast", known.config.name)))
    }

    /// Makes indexes search with the newest rules of their sets, those that
    /// use `set` if one is given. Each of them goes its own way: what is wrong
    /// with one does not keep the others from it.
    async fn reload(&self, indexes: Vec<Arc<Manifest>>, set: Option<&str>) -> Result<Reloaded> {
        let mut out = Reloaded { total: indexes.len(), ..Reloaded::default() };
        let concerned = indexes.into_iter().filter_map(|manifest| {
            let analyzers = analyzers_of(&manifest.config.analysis, set);
            (!analyzers.is_empty()).then_some((manifest, analyzers))
        });
        let concerned: Vec<_> = concerned.collect();
        if concerned.is_empty() {
            return Ok(out);
        }
        let sets = self.metastore.synonym_sets(Duration::ZERO).await?;
        let reload = concerned.into_iter().map(|(manifest, analyzers)| {
            let sets = sets.clone();
            async move {
                let done = self.repin(&manifest, Some(sets), Trouble::KeepsAll, |_| Ok(())).await;
                (manifest, analyzers, done)
            }
        });
        let mut reloading = futures::stream::iter(reload).buffer_unordered(AT_ONCE);
        while let Some((manifest, analyzers, done)) = reloading.next().await {
            let name = manifest.config.name.clone();
            match done {
                Ok(_) => drop(out.analyzers.insert(name, analyzers)),
                // Deleted in the meantime.
                Err(Error::NotFound(_)) => out.total -= 1,
                Err(error) => {
                    tracing::warn!(index = name, %error, "index goes on with the synonyms it has");
                    out.failed.push((name, error));
                }
            }
        }
        out.failed.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The same for the indexes that an expression means.
    pub(crate) async fn reload_analyzers(
        &self,
        expression: &str,
        expand: &Expand,
        set: Option<&str>,
    ) -> Result<Reloaded> {
        let indexes = self.metastore.find(expression, expand, Duration::ZERO).await?;
        self.reload(indexes, set).await
    }

    /// Every index that is open, as it is right now. One that cannot be read
    /// is not used by anybody.
    async fn open_indexes(&self) -> Result<Vec<Arc<Manifest>>> {
        let names = self.metastore.list_names().await?;
        let read = names.into_iter().map(|name| async move { self.metastore.refresh(&name).await });
        let mut reading = futures::stream::iter(read).buffer_unordered(AT_ONCE);
        let mut out = Vec::new();
        while let Some(read) = reading.next().await {
            match read {
                Ok(manifest) if !manifest.config.closed => out.push(manifest),
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(error @ Error::Internal(_)) => {
                    tracing::warn!(%error, "could not look at the synonyms of an index");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(out)
    }

    /// Changes a set, and what the indexes that use it search with if
    /// `refresh` says so. Once started this is seen through even if the
    /// caller goes away.
    pub(crate) async fn change_synonyms<T, F>(
        &self,
        set: String,
        reads: bool,
        refresh: bool,
        edit: F,
    ) -> Result<(T, Option<Reloaded>)>
    where
        T: Send + 'static,
        F: Fn(Option<&SynonymRules>) -> Changed<T> + Send + Sync + 'static,
    {
        let node = self.clone();
        let changing = tokio::spawn(async move {
            let done = node.metastore.change_synonyms(&set, Change { reads, due: refresh }, edit).await;
            node.sweep_synonyms_later();
            let done = done?;
            let reloaded = match refresh {
                true => Some(node.reload(node.open_indexes().await?, Some(&set)).await?),
                false => None,
            };
            Ok((done, reloaded))
        });
        changing.await.map_err(Error::internal)?
    }

    /// Deletes a set that no open index uses.
    pub(crate) async fn delete_synonyms(&self, set: &str) -> Result<()> {
        let indexes = self.open_indexes().await?;
        let users = indexes.iter().filter(|manifest| sets_in(&manifest.config.analysis).contains_key(set));
        let mut users: Vec<&str> = users.map(|manifest| manifest.config.name.as_str()).collect();
        if !users.is_empty() {
            users.sort_unstable();
            return Err(Error::invalid(format!(
                "synonyms set [{set}] cannot be deleted as it is used in the following indices: {}",
                users.join(", ")
            )));
        }
        let missing =
            Problem::new(404, "resource_not_found_exception", format!("synonyms set [{set}] not found"));
        let edit = move |rules: Option<&SynonymRules>| match rules {
            Some(_) => Ok((None, ())),
            None => Err(missing.clone().into()),
        };
        self.change_synonyms(set.to_string(), false, false, edit).await.map(|_| ())
    }

    /// Tries again to use indexes whose analyzers could not work with their
    /// sets.
    pub(crate) async fn retry_unusable(&self) -> Result<()> {
        for index in self.open_indexes().await? {
            if index.config.unusable.is_some() {
                self.repin(&index, None, Trouble::Stops, |_| Ok(())).await?;
            }
        }
        Ok(())
    }

    /// Makes an index follow a change that whoever has made it did not live to
    /// see through.
    pub(crate) async fn follow_synonyms(&self, manifest: &Manifest, sets: &SynonymSets) -> Result<()> {
        if !is_behind(&manifest.config, sets) {
            return Ok(());
        }
        let manifest = self.metastore.refresh(&manifest.config.name).await?;
        self.repin(&manifest, None, Trouble::KeepsAll, |_| Ok(())).await.map(|_| ())
    }

    /// How long after a set has changed nobody goes by what was before.
    fn synonyms_grace(&self) -> Duration {
        let search = &self.config.search;
        SWEEP_GRACE.max(search.retired_grace).max(2 * search.manifest_staleness)
    }

    pub(crate) async fn sweep_synonyms(&self) -> Result<()> {
        let removed = self.metastore.sweep_synonyms(self.synonyms_grace()).await?;
        if removed > 0 {
            tracing::info!(removed, "old versions of synonyms sets removed");
        }
        Ok(())
    }

    /// Removes the rules that a change has left over once nobody needs them,
    /// and does not leave it to the hourly round: there may be many changes in
    /// an hour, and each leaves a whole set.
    fn sweep_synonyms_later(&self) {
        if !self.metastore.has_old_synonyms() || self.synonyms.sweeping.swap(true, Relaxed) {
            return;
        }
        let (parts, grace) = (Arc::downgrade(&self.0), self.synonyms_grace());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(grace + Duration::from_secs(1)).await;
                let Some(node) = parts.upgrade().map(Node) else { return };
                if let Err(error) = node.sweep_synonyms().await {
                    tracing::warn!(%error, "could not remove old versions of synonyms sets");
                }
                if !node.metastore.has_old_synonyms() {
                    node.synonyms.sweeping.store(false, Relaxed);
                    // A change may have come just before that.
                    return node.sweep_synonyms_later();
                }
            }
        });
    }
}
