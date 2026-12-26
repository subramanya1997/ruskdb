//! What this node has done for each index since it started, counted in
//! memory. Other nodes on the same bucket count for themselves.

use std::collections::{BTreeMap, HashMap};
use std::ops::{Index, IndexMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use ruskdb_common::{DenseVector, Error, Result};
use ruskdb_ingest::{Action, DocInput, ItemResult, Outcome, Terms};
use ruskdb_metastore::{Expand, Manifest};
use ruskdb_search::{Fielddata, FielddataSizes, Scope};

use crate::Node;
use crate::node::CacheKey;

macro_rules! counted {
    ($($(#[$about:meta])* $name:ident,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Count { $($(#[$about])* $name,)* }

        const COUNTS: usize = [$(Count::$name,)*].len();
    };
}

counted! {
    // From the manifest.
    Shards,
    Docs,
    DeletedDocs,
    Splits,
    Bytes,
    /// Those that can be searched for.
    DenseVectors,
    DenseVectorBytes,
    SparseVectors,
    // Operations of writes.
    Indexed,
    IndexMicros,
    IndexingNow,
    IndexFailed,
    VersionConflicts,
    Deleted,
    DeleteMicros,
    Noops,
    /// Requests, or the parts of them that went to one index.
    Bulks,
    BulkMicros,
    BulkBytes,
    // Documents looked up by id.
    Found,
    FoundMicros,
    Missing,
    MissingMicros,
    Queries,
    QueryMicros,
    QueriesNow,
    QueryFailures,
    /// Queries that returned documents. What that took is in the time of the
    /// query.
    Fetches,
    // Of whole responses.
    CacheHits,
    CacheMisses,
    CacheBytes,
    Refreshes,
    RefreshMicros,
    Flushes,
    FlushMicros,
    // Of splits, counted by the ingest service.
    Merges,
    MergeMicros,
    MergedDocs,
    MergedBytes,
    MergesNow,
    DocsMergedNow,
    BytesMergedNow,
}

/// Names that searches give in `stats`, for each index. More are not told
/// apart from searches without.
const MAX_GROUPS: usize = 1000;

/// Counted for a group of searches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Group {
    pub queries: u64,
    pub micros: u64,
    pub failures: u64,
    pub fetches: u64,
}

impl Group {
    fn add(&mut self, more: Self) {
        self.queries += more.queries;
        self.micros += more.micros;
        self.failures += more.failures;
        self.fetches += more.fetches;
    }
}

/// Seconds after which what was done counts for half in the recent load.
const HALF_LIFE: f64 = 300.0;

/// How long something was done lately, worked out from a counter of
/// microseconds. What is longer ago counts for less, second by second.
#[derive(Default)]
struct Lately {
    /// Up to which second since the counting began.
    second: AtomicU64,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// What counts of all before that second, in microseconds.
    micros: f64,
    /// Where the counter was then.
    counter: u64,
}

impl Lately {
    /// What is left of something after so many seconds.
    fn left(seconds: f64) -> f64 {
        (-seconds / HALF_LIFE).exp2()
    }

    /// To be called before something is added to the counter. The first one
    /// in a second has some work, and nobody waits for it.
    fn turn(&self, counter: &AtomicU64, second: u64) {
        let before = self.second.load(Relaxed);
        if before >= second {
            return;
        }
        let Some(mut known) = self.known.try_lock() else { return };
        // Another one may have been here in between.
        let before = self.second.load(Relaxed);
        if before >= second {
            return;
        }
        let counter = counter.load(Relaxed);
        let more = counter.saturating_sub(known.counter) as f64;
        *known = Known { micros: (known.micros + more) * Self::left((second - before) as f64), counter };
        self.second.store(second, Relaxed);
    }

    /// How many were at it at a time, on average, if counting began so many
    /// seconds ago.
    fn load(&self, counter: &AtomicU64, counted: f64) -> f64 {
        let known = self.known.lock();
        let more = counter.load(Relaxed).saturating_sub(known.counter) as f64;
        let since = (counted - self.second.load(Relaxed) as f64).max(0.0);
        let seconds = (known.micros + more) / 1e6 * Self::left(since);
        // Were one always at it, this many seconds would count.
        let all = (1.0 - Self::left(counted)) * HALF_LIFE / std::f64::consts::LN_2;
        if seconds == 0.0 { 0.0 } else { seconds / all.max(1e-6) }
    }
}

pub struct Counters {
    counts: [AtomicU64; COUNTS],
    groups: Mutex<BTreeMap<String, Group>>,
    since: Instant,
    searches: Lately,
    writes: Lately,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            groups: Mutex::default(),
            since: Instant::now(),
            searches: Lately::default(),
            writes: Lately::default(),
        }
    }
}

impl Counters {
    fn add(&self, count: Count, n: u64) {
        self.counts[count as usize].fetch_add(n, Relaxed);
    }

    /// Adds the time that a search or a write took until `now`.
    fn took(&self, count: Count, micros: u64, now: Instant) {
        let (counter, second) = (&self.counts[count as usize], now.duration_since(self.since).as_secs());
        match count {
            Count::QueryMicros => self.searches.turn(counter, second),
            Count::IndexMicros => self.writes.turn(counter, second),
            _ => {}
        }
        counter.fetch_add(micros, Relaxed);
    }

    fn loads(&self) -> Loads {
        let counted = self.since.elapsed().as_secs_f64();
        let load = |lately: &Lately, count: Count| lately.load(&self.counts[count as usize], counted);
        Loads {
            counted,
            searches: load(&self.searches, Count::QueryMicros),
            writes: load(&self.writes, Count::IndexMicros),
        }
    }
}

/// How busy this node was with an index.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Loads {
    /// Seconds since it began to count.
    counted: f64,
    /// Searches and writes at a time, on average and lately.
    pub searches: f64,
    pub writes: f64,
}

/// What was counted, at one moment and for one index or several.
#[derive(Debug, Clone, PartialEq)]
pub struct Tally {
    counts: [u64; COUNTS],
    pub groups: BTreeMap<String, Group>,
    /// Bytes of the smallest and the largest split.
    pub split_sizes: Option<(u64, u64)>,
    /// Bytes of each field of suggestions.
    pub suggested_bytes: BTreeMap<String, u64>,
    /// The words of texts that this node has in memory.
    pub fielddata: FielddataSizes,
    pub loads: Loads,
}

impl Default for Tally {
    fn default() -> Self {
        Self {
            counts: [0; COUNTS],
            groups: BTreeMap::new(),
            split_sizes: None,
            suggested_bytes: BTreeMap::new(),
            fielddata: FielddataSizes::default(),
            loads: Loads::default(),
        }
    }
}

impl Index<Count> for Tally {
    type Output = u64;

    fn index(&self, count: Count) -> &u64 {
        &self.counts[count as usize]
    }
}

impl IndexMut<Count> for Tally {
    fn index_mut(&mut self, count: Count) -> &mut u64 {
        &mut self.counts[count as usize]
    }
}

impl Tally {
    pub fn add(&mut self, other: &Self) {
        for (count, more) in self.counts.iter_mut().zip(other.counts) {
            *count += more;
        }
        for (name, more) in &other.groups {
            self.groups.entry(name.clone()).or_default().add(*more);
        }
        self.split_sizes = match (self.split_sizes, other.split_sizes) {
            (Some((least, most)), Some((a, b))) => Some((least.min(a), most.max(b))),
            (one, other) => one.or(other),
        };
        for (field, more) in &other.suggested_bytes {
            *self.suggested_bytes.entry(field.clone()).or_default() += more;
        }
        self.fielddata.add(&other.fielddata);
        let (own, more) = (&mut self.loads, other.loads);
        *own = Loads {
            counted: own.counted + more.counted,
            searches: own.searches + more.searches,
            writes: own.writes + more.writes,
        };
    }

    /// How many writes there were at a time, on average since this node began
    /// to count, and over several indexes for each of them.
    pub fn write_load(&self) -> f64 {
        let seconds = self[Count::IndexMicros] as f64 / 1e6;
        if seconds == 0.0 { 0.0 } else { seconds / self.loads.counted.max(1e-6) }
    }

    pub fn millis(&self, micros: Count) -> u64 {
        self[micros] / 1000
    }
}

/// The counters of every index, with the uuid of the index they are of:
/// another one of that name starts at zero.
#[derive(Clone, Default)]
pub struct AllCounters(Arc<RwLock<HashMap<String, OfIndex>>>);

/// The id of an index, and its counters.
type OfIndex = (String, Arc<Counters>);

impl AllCounters {
    fn of(&self, manifest: &Manifest) -> Arc<Counters> {
        let (name, uuid) = (&manifest.config.name, &manifest.uuid);
        if let Some((known, counters)) = self.0.read().get(name)
            && known == uuid
        {
            return counters.clone();
        }
        let mut all = self.0.write();
        let entry = all.entry(name.clone()).or_default();
        if entry.0 != *uuid {
            *entry = (uuid.clone(), Arc::default());
        }
        entry.1.clone()
    }

    /// Forgets the indexes that are no longer there.
    pub fn retain(&self, is_there: impl Fn(&str) -> bool) {
        self.0.write().retain(|name, _| is_there(name));
    }
}

/// Something that is going on for some indexes, and counted as such until
/// this is dropped.
pub struct Doing {
    counters: Vec<Arc<Counters>>,
    now: Option<Count>,
    started: Instant,
}

impl Doing {
    fn new(counters: Vec<Arc<Counters>>, now: Option<Count>) -> Self {
        if let Some(now) = now {
            counters.iter().for_each(|counters| counters.add(now, 1));
        }
        Self { counters, now, started: Instant::now() }
    }

    fn micros(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Counts `n` of something that has taken the time since it began.
    pub fn done(&self, count: Count, micros: Count, n: u64) {
        let took = self.micros();
        for counters in &self.counters {
            counters.add(count, n);
            counters.add(micros, took);
        }
    }

    pub fn count(&self, count: Count, n: u64) {
        self.counters.iter().for_each(|counters| counters.add(count, n));
    }

    /// Counts a search: whether it went well, whether it was for documents,
    /// and the groups it says it belongs to.
    pub fn searched(&self, succeeded: bool, fetched: bool, groups: &[String]) {
        let now = Instant::now();
        let took = now.duration_since(self.started);
        let one = Group {
            queries: 1,
            micros: u64::try_from(took.as_micros()).unwrap_or(u64::MAX),
            failures: (!succeeded).into(),
            fetches: (succeeded && fetched).into(),
        };
        for counters in &self.counters {
            counters.add(Count::Queries, one.queries);
            counters.took(Count::QueryMicros, one.micros, now);
            counters.add(Count::QueryFailures, one.failures);
            counters.add(Count::Fetches, one.fetches);
            if groups.is_empty() {
                continue;
            }
            let mut all = counters.groups.lock();
            for name in groups {
                if all.len() < MAX_GROUPS || all.contains_key(name) {
                    all.entry(name.clone()).or_default().add(one);
                }
            }
        }
    }
}

impl Drop for Doing {
    fn drop(&mut self) {
        let Some(now) = self.now else { return };
        for counters in &self.counters {
            counters.counts[now as usize].fetch_sub(1, Relaxed);
        }
    }
}

/// Indexes, and the names of those whose manifest is damaged.
pub(crate) type Survey = (Vec<Arc<Manifest>>, Vec<(String, Error)>);

/// How many times as old as elsewhere what statistics add up may be.
const STATISTICS_LAG: u32 = 30;

/// How many indexes the bucket is asked about at a time.
const AT_ONCE: usize = 32;

/// The bytes of documents that this node writes.
#[derive(Debug, Default)]
pub(crate) struct Volume {
    now: AtomicU64,
    ever: AtomicU64,
}

impl Volume {
    /// How many there are at the moment, and how many there have been with
    /// these.
    pub fn read(&self) -> (u64, u64) {
        (self.now.load(Relaxed), self.ever.load(Relaxed))
    }

    /// Counts `bytes` as being written until what this returns is dropped.
    pub fn begin(&self, bytes: u64) -> impl Drop + '_ {
        struct Writing<'a>(&'a Volume, u64);

        impl Drop for Writing<'_> {
            fn drop(&mut self) {
                self.0.now.fetch_sub(self.1, Relaxed);
            }
        }

        self.now.fetch_add(bytes, Relaxed);
        self.ever.fetch_add(bytes, Relaxed);
        Writing(self, bytes)
    }
}

impl Node {
    /// The counters of an index, if this node has heard of it.
    fn counters_of(&self, index: &str) -> Option<Arc<Counters>> {
        let manifest = self.metastore.cached(index).filter(|manifest| !manifest.deleted)?;
        Some(self.counters.of(&manifest))
    }

    /// Begins to count something done to one index.
    pub(crate) fn doing(&self, index: &str, now: Option<Count>) -> Doing {
        Doing::new(self.counters_of(index).into_iter().collect(), now)
    }

    /// To count something that was done to one index and began earlier.
    pub(crate) fn doing_since(&self, started: Instant, index: &str) -> Doing {
        let mut doing = self.doing(index, None);
        doing.started = started;
        doing
    }

    /// Begins to count a search. Whether what it asks for exists is found out
    /// by the search itself.
    pub(crate) async fn searching(&self, scope: Scope<'_>) -> Doing {
        let targets = self.search.resolve(scope).await.unwrap_or_default();
        let counters = targets.iter().filter_map(|target| self.counters_of(&target.index)).collect();
        Doing::new(counters, Some(Count::QueriesNow))
    }

    /// The same for the next page of a scroll, or a point in time.
    pub(crate) async fn searching_held(&self, id: &str) -> Doing {
        let indexes = self.search.indexes_held(id).await.unwrap_or_default();
        let counters = indexes.iter().filter_map(|index| self.counters_of(index)).collect();
        Doing::new(counters, Some(Count::QueriesNow))
    }

    /// Writes documents to an index there is, and counts them.
    pub(crate) async fn write_counted(
        &self,
        index: &str,
        docs: Arc<Vec<DocInput>>,
        terms: Terms<'_>,
    ) -> Result<Vec<ItemResult>> {
        let doing = self.doing(index, Some(Count::IndexingNow));
        let only_deletes = docs.iter().all(|doc| doc.action == Action::Delete);
        let bytes: usize = docs.iter().map(|doc| doc.raw.len()).sum();
        let _writing = self.volume.begin(bytes as u64);
        let results = self.ingest.write_on(index, docs, terms).await;
        let Some(counters) = doing.counters.first() else { return results };
        let took = doing.micros();
        let (mut indexed, mut deleted, mut noops, mut failed, mut conflicts) = (0, 0, 0, 0, 0);
        for item in results.iter().flatten() {
            match item.outcome {
                Outcome::Created | Outcome::Updated => indexed += 1,
                Outcome::Deleted => deleted += 1,
                Outcome::Missing if item.error.is_none() => deleted += 1,
                Outcome::Missing => {}
                Outcome::Unchanged | Outcome::Declined => noops += 1,
                Outcome::Exists | Outcome::Conflict => (failed, conflicts) = (failed + 1, conflicts + 1),
                Outcome::Invalid | Outcome::Failed => failed += 1,
            }
        }
        for (count, n) in [
            (Count::Bulks, 1),
            (Count::BulkMicros, took),
            (Count::BulkBytes, bytes as u64),
            (Count::Indexed, indexed),
            (Count::Deleted, deleted),
            (Count::Noops, noops),
            (Count::IndexFailed, failed),
            (Count::VersionConflicts, conflicts),
        ] {
            counters.add(count, n);
        }
        let count = if only_deletes { Count::DeleteMicros } else { Count::IndexMicros };
        counters.took(count, took, Instant::now());
        results
    }

    /// What there is to say about one index. `held` is what the search service
    /// has in memory for all.
    pub(crate) fn tally(&self, manifest: &Manifest, held: &Fielddata) -> Tally {
        let counters = self.counters.of(manifest);
        let merges = self.ingest.merges(manifest);
        let sizes = || manifest.splits.iter().map(|split| split.size_bytes);
        let mut suggested_bytes = BTreeMap::new();
        for (field, bytes) in manifest.splits.iter().flat_map(|split| &split.suggested_bytes) {
            *suggested_bytes.entry(field.clone()).or_default() += bytes;
        }
        let mut tally = Tally {
            counts: std::array::from_fn(|i| counters.counts[i].load(Relaxed)),
            groups: counters.groups.lock().clone(),
            split_sizes: sizes().min().zip(sizes().max()),
            suggested_bytes,
            fielddata: held.of(manifest),
            loads: counters.loads(),
        };
        for (count, n) in [
            (Count::Shards, 1),
            (Count::Docs, manifest.num_docs()),
            (Count::DeletedDocs, manifest.num_deleted()),
            (Count::Splits, manifest.splits.len() as u64),
            (Count::Bytes, manifest.size_bytes()),
            (Count::Merges, merges.done),
            (Count::MergeMicros, u64::try_from(merges.elapsed.as_micros()).unwrap_or(u64::MAX)),
            (Count::MergedDocs, merges.docs),
            (Count::MergedBytes, merges.bytes),
            (Count::MergesNow, merges.running),
            (Count::DocsMergedNow, merges.running_docs),
            (Count::BytesMergedNow, merges.running_bytes),
        ] {
            tally[count] = n;
        }
        let vectors = manifest.splits.iter().flat_map(|split| &split.vectors);
        for (field, n) in vectors {
            let Some(mapping) = manifest.config.mapping.get(field) else { continue };
            match DenseVector::of(mapping) {
                Some(vector) if vector.indexed => {
                    tally[Count::DenseVectors] += n;
                    let each = vector.space().map_or(0, |space| space.bytes() as u64);
                    tally[Count::DenseVectorBytes] += n * each;
                }
                Some(_) => {}
                None => tally[Count::SparseVectors] += n,
            }
        }
        tally
    }

    /// The responses that are kept, by their keys, and the bytes of each.
    fn cached(&self) -> impl Iterator<Item = (Arc<CacheKey>, u64)> {
        self.results.iter().flat_map(|results| results.iter()).map(|(key, response)| {
            let (expression, versions, request) = &*key;
            let bytes = expression.len() + versions.len() + request.len() + response.len();
            (key, bytes as u64)
        })
    }

    /// Bytes of cached responses by the index they are about, or by the first
    /// of several.
    pub(crate) fn cached_bytes(&self) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        for (key, bytes) in self.cached() {
            let (expression, versions, _) = &*key;
            let index = versions.split('@').next().unwrap_or(expression);
            *out.entry(index.to_string()).or_default() += bytes;
        }
        out
    }

    /// The indexes an expression means, and the names of those among them
    /// whose manifest is damaged.
    pub(crate) async fn survey(&self, expression: &str, expand: &Expand) -> Result<Survey> {
        self.survey_within(expression, expand, self.config.search.manifest_staleness).await
    }

    /// All indexes, for what is asked every few seconds and says something
    /// about everything. What other nodes have done may be missing for longer
    /// than elsewhere, so that not every time the bucket is asked about every
    /// index.
    pub(crate) async fn survey_all(&self) -> Result<Survey> {
        let staleness = self.config.search.manifest_staleness.saturating_mul(STATISTICS_LAG);
        self.survey_within("*", &Expand::EVERYTHING, staleness).await
    }

    async fn survey_within(&self, expression: &str, expand: &Expand, staleness: Duration) -> Result<Survey> {
        let targets = self.metastore.resolve(expression, expand, staleness).await?;
        let looked_up = futures::stream::iter(targets).map(|target| async move {
            let found = self.metastore.manifest_of(&target, expand, staleness).await;
            (target.index, found)
        });
        let mut looked_up = std::pin::pin!(looked_up.buffered(AT_ONCE));
        let (mut found, mut damaged) = (Vec::new(), Vec::new());
        while let Some((index, manifest)) = looked_up.next().await {
            match manifest {
                Ok(manifest) => found.extend(manifest),
                Err(error @ Error::Internal(_)) => damaged.push((index, error)),
                Err(error) => return Err(error),
            }
        }
        Ok((found, damaged))
    }

    /// The same, with those that cannot be used for another reason among the
    /// damaged ones.
    pub(crate) async fn survey_shards(
        &self,
        expression: &str,
        expand: &Expand,
    ) -> Result<(Vec<Arc<Manifest>>, Vec<(String, Error)>)> {
        let (found, mut damaged) = self.survey(expression, expand).await?;
        let is_usable =
            |manifest: &Arc<Manifest>| manifest.config.closed || manifest.config.unusable.is_none();
        let (found, unusable): (Vec<_>, Vec<_>) = found.into_iter().partition(is_usable);
        let describe = |manifest: Arc<Manifest>| (manifest.config.name.clone(), manifest.unusable().into());
        damaged.extend(unusable.into_iter().map(describe));
        Ok((found, damaged))
    }

    /// Everything about every index that can be read.
    pub(crate) async fn tally_all(&self) -> Result<Tally> {
        Ok(self.tally_of(&self.survey_all().await?.0))
    }

    /// The same if they are at hand.
    pub(crate) fn tally_of(&self, all_indexes: &[Arc<Manifest>]) -> Tally {
        let (mut all, held) = (Tally::default(), self.search.fielddata());
        all_indexes.iter().for_each(|manifest| all.add(&self.tally(manifest, &held)));
        all[Count::CacheBytes] = self.cached().map(|(_, bytes)| bytes).sum();
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_long_ago_counts_for_less() {
        let (lately, counter) = (Lately::default(), AtomicU64::new(0));
        let add = |micros: u64, second: u64| {
            lately.turn(&counter, second);
            counter.fetch_add(micros, Relaxed);
        };
        let load = |counted: f64| lately.load(&counter, counted);
        assert_eq!(load(0.0), 0.0);
        // Two at a time, all the time.
        for quarter in 0..2400 {
            add(500_000, quarter / 4);
        }
        assert!((load(600.0) - 2.0).abs() < 0.01);
        let later = load(900.0);
        assert!((later - 2.0 * 0.5 * (1.0 - 0.25) / (1.0 - 0.125)).abs() < 0.01, "{later}");
        assert!(load(1_000_000.0) < 1e-9);
        // What comes after a long time counts in full, and only that.
        add(3_000_000, 1_000_000);
        let one = 3.0 * std::f64::consts::LN_2 / HALF_LIFE;
        assert!((load(1_000_000.0) - one).abs() < 1e-6);
        // One that began in an earlier second changes nothing before it.
        add(3_000_000, 999_999);
        assert!((load(1_000_000.0) - 2.0 * one).abs() < 1e-6);
    }

    #[test]
    fn what_is_going_on_ends() {
        let counters: Arc<Counters> = Arc::default();
        let count = |count: Count| counters.counts[count as usize].load(Relaxed);
        let doing = Doing::new(vec![counters.clone()], Some(Count::QueriesNow));
        assert_eq!(count(Count::QueriesNow), 1);
        doing.searched(true, true, &["a".into()]);
        doing.searched(false, true, &["a".into(), "b".into()]);
        drop(doing);
        let counts = [Count::QueriesNow, Count::Queries, Count::QueryFailures, Count::Fetches].map(count);
        assert_eq!(counts, [0, 2, 1, 1]);
        let groups = counters.groups.lock().clone();
        assert_eq!((groups["a"].queries, groups["a"].failures, groups["b"].queries), (2, 1, 1));

        let one = Tally { groups, split_sizes: Some((3, 5)), ..Tally::default() };
        let mut both = one.clone();
        both.add(&one);
        both.add(&Tally { split_sizes: Some((1, 4)), ..Tally::default() });
        assert_eq!((both.groups["a"].queries, both.split_sizes), (4, Some((1, 5))));
    }

    #[test]
    fn groups_are_not_without_end() {
        let counters: Arc<Counters> = Arc::default();
        let doing = Doing::new(vec![counters.clone()], None);
        for n in 0..MAX_GROUPS + 10 {
            doing.searched(true, false, &[n.to_string()]);
        }
        assert_eq!(counters.groups.lock().len(), MAX_GROUPS);
        assert_eq!(counters.counts[Count::Queries as usize].load(Relaxed), (MAX_GROUPS + 10) as u64);
    }
}
