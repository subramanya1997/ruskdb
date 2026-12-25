//! Ingest pipelines: where they are kept, and what this node knows about
//! those it has run.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use moka::sync::Cache;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result, StoredScripts};
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Section, now_ms};
use ruskdb_pipeline::{Map, Pipeline, Stats, Value, read, write_map};
use serde::{Deserialize, Serialize};

use crate::Node;
use crate::cluster::{MAX_PIPELINE_SIZE, MAX_PIPELINES, MAX_PIPELINES_SIZE};
use crate::streams::LogStreams;
use crate::units::{parse_size, size_text};

mod writes;

pub(crate) use writes::{ANY_VERSION, Arrived, End, Failure, Instead, Own, Plan, Sent};

/// Bytes that compiled pipelines may take which are kept for the next
/// request, and one of them alone.
const KEPT_READY: u64 = 256 << 20;
const LARGEST_READY: usize = 64 << 20;
/// Indexes looked at at once for the pipelines they have.
const MANIFESTS_AT_ONCE: usize = 32;

/// The pipelines of the cluster.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pipelines {
    #[serde(default)]
    pipelines: BTreeMap<String, Kept>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    /// JSON, with the members in the order in which they were written.
    pub config: String,
    /// In milliseconds since the epoch.
    pub created: u64,
    pub modified: u64,
}

impl Section for Pipelines {
    const NAME: &'static str = "ingest_pipelines";
}

impl Kept {
    pub fn read(&self) -> Result<Map> {
        match read(&self.config) {
            Ok(Value::Map(config)) => Ok(config),
            _ => Err(Error::Internal("a pipeline in the registry cannot be read".into())),
        }
    }
}

fn missing(expression: &str) -> Error {
    let reason = format!("pipeline [{expression}] is missing");
    Problem::new(404, "resource_not_found_exception", reason).into()
}

/// What Elasticsearch calls the version of a pipeline is up to those who
/// write it, and may also be written as text.
fn version_of(config: &Map) -> Option<i64> {
    config.get("version").and_then(|version| version.show().parse().ok())
}

/// The largest that may be stored, by the settings of the cluster.
#[derive(Debug, Clone, Copy)]
struct Limits {
    pipelines: usize,
    all: usize,
}

impl Pipelines {
    pub fn get(&self, id: &str) -> Option<&Kept> {
        self.pipelines.get(id)
    }

    /// Those that a list of names and patterns stands for.
    pub fn select<'a>(&'a self, expression: &str) -> impl Iterator<Item = (&'a str, &'a Kept)> {
        let is_wanted = move |id: &str| {
            expression.split(',').any(|wanted| wanted == id || wanted == "_all" || matches(wanted, id))
        };
        let chosen: Vec<_> = self.pipelines.iter().filter(|(id, _)| is_wanted(id)).collect();
        chosen.into_iter().map(|(id, kept)| (id.as_str(), kept))
    }

    fn put(&mut self, id: &str, mut config: Map, if_version: Option<i64>, limits: Limits) -> Result<()> {
        let known = self.pipelines.get(id);
        if let Some(wanted) = if_version {
            let conflict = |but: String| {
                let what = format!("version conflict, required version [{wanted}] for pipeline [{id}]");
                Err(Error::invalid(format!("{what} but {but}")))
            };
            let Some(known) = known else { return conflict("no pipeline was found".into()) };
            let current = version_of(&known.read()?);
            if current != Some(wanted) {
                let current = current.map_or("null".to_string(), |version| version.to_string());
                return conflict(format!("current version is [{current}]"));
            }
            match version_of(&config) {
                Some(version) if version == wanted => {
                    let reason = format!("cannot update pipeline [{id}] with the same version [{version}]");
                    return Err(Error::invalid(reason));
                }
                Some(_) => {}
                None => {
                    config.insert("version".into(), wanted.saturating_add(1).into());
                }
            }
        }
        if known.is_some_and(|known| known.read().is_ok_and(|known| known == config)) {
            return Ok(());
        }
        if known.is_none() && self.pipelines.len() >= limits.pipelines {
            return Err(Error::invalid(format!(
                "cannot add pipeline [{id}]: there are [{}] pipelines, and the setting [{MAX_PIPELINES}] allows \
                 [{}]",
                self.pipelines.len(),
                limits.pipelines
            )));
        }
        let mut text = String::new();
        write_map(&config, &mut text);
        let before = known.map_or(0, |known| known.config.len());
        let all = self.pipelines.values().map(|kept| kept.config.len()).sum::<usize>() - before + text.len();
        // What is there already may always become smaller.
        if text.len() > before && all > limits.all {
            return Err(Error::invalid(format!(
                "cannot store pipeline [{id}]: all pipelines together would take [{}], and the setting \
                 [{MAX_PIPELINES_SIZE}] allows [{}]",
                size_text(all as u64),
                size_text(limits.all as u64)
            )));
        }
        let now = now_ms();
        let kept = Kept { config: text, created: known.map_or(now, |known| known.created), modified: now };
        self.pipelines.insert(id.to_string(), kept);
        Ok(())
    }

    fn delete(&mut self, expression: &str) -> Result<()> {
        let before = self.pipelines.len();
        self.pipelines.retain(|id, _| id != expression && !matches(expression, id));
        // Nothing to delete is fine if everything was to go.
        match self.pipelines.len() == before && expression != "*" {
            true => Err(missing(expression)),
            false => Ok(()),
        }
    }
}

/// What a node keeps of pipelines for as long as it runs.
#[derive(Debug)]
pub(crate) struct Workshop {
    /// Compiled pipelines, by their names, what they are made of and when they
    /// were made first.
    ready: Cache<(String, String, u64), Arc<Pipeline>>,
    pub stats: Stats,
}

impl Default for Workshop {
    fn default() -> Self {
        let weigh = |(id, config, _): &(String, String, u64), pipeline: &Arc<Pipeline>| {
            let room = pipeline.room.min(LARGEST_READY) + id.len() + 10 * config.len();
            room.min(u32::MAX as usize) as u32
        };
        Self {
            ready: Cache::builder().weigher(weigh).max_capacity(KEPT_READY).build(),
            stats: Stats::default(),
        }
    }
}

/// The pipelines of the cluster as they were at one moment, ready to run.
pub(crate) struct Book {
    kept: Arc<Pipelines>,
    pub scripts: Arc<StoredScripts>,
    /// Pipelines that take the place of others of their names.
    instead: Arc<HashMap<String, Arc<Pipeline>>>,
    workshop: Arc<Workshop>,
    /// Which indexes only their pipelines may send documents to.
    logs: Arc<LogStreams>,
    /// Those that have been asked for.
    seen: Mutex<HashMap<String, Option<Arc<Pipeline>>>>,
}

impl Book {
    fn look_up(&self, id: &str) -> Result<Option<Arc<Pipeline>>, Problem> {
        if let Some(pipeline) = self.instead.get(id) {
            return Ok(Some(pipeline.clone()));
        }
        let Some(kept) = self.kept.get(id) else { return Ok(None) };
        let key = (id.to_string(), kept.config.clone(), kept.created);
        let compile = || {
            let config = kept.read().map_err(|error| crate::api::describe(&error))?;
            let pipeline = Pipeline::again(id, &config)?;
            Ok(Arc::new(pipeline.counted(kept.created, &self.workshop.stats)))
        };
        let ready = self.workshop.ready.try_get_with(key, compile);
        ready.map(Some).map_err(|why| Problem::clone(&why))
    }
}

impl ruskdb_pipeline::Pipelines for Book {
    fn find(&self, id: &str) -> Result<Option<Arc<Pipeline>>, Problem> {
        if let Some(known) = self.seen.lock().get(id) {
            return Ok(known.clone());
        }
        let found = self.look_up(id)?;
        self.seen.lock().insert(id.to_string(), found.clone());
        Ok(found)
    }
}

/// Tells those who work for a request when nobody waits for it any more.
#[derive(Default)]
pub(crate) struct Waiting(Arc<AtomicBool>);

impl Waiting {
    pub fn gone(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A moment the way `_ingest.timestamp` has it.
pub(crate) fn timestamp() -> String {
    use std::sync::LazyLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    use ruskdb_dates::{DateFormat, TimeZone};

    static FORMAT: LazyLock<Option<DateFormat>> =
        LazyLock::new(|| DateFormat::parse_pattern("uuuu-MM-dd'T'HH:mm:ss.SSSSSSSSSX").ok());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_nanos() as i128);
    FORMAT.as_ref().and_then(|format| format.format(now, Some(&TimeZone::UTC)).ok()).unwrap_or_default()
}

impl Node {
    pub(crate) async fn pipelines(&self, max_staleness: Duration) -> Result<Arc<Pipelines>> {
        self.metastore.registry().read(max_staleness).await
    }

    /// The pipelines to run, as they were a moment ago. Those of these names
    /// that are not there are looked for once more, since they may just have
    /// been stored through another node.
    pub(crate) async fn book(&self, names: impl Iterator<Item = &str>) -> Result<Book> {
        let registry = self.metastore.registry();
        let staleness = self.config.search.manifest_staleness;
        let (mut kept, mut scripts) = registry.read_both::<Pipelines, StoredScripts>(staleness).await?;
        if { names }.any(|name| kept.get(name).is_none()) {
            (kept, scripts) = registry.read_both(Duration::ZERO).await?;
        }
        let (instead, workshop) = (Arc::default(), self.workshop.clone());
        let logs = self.log_streams().await?;
        Ok(Book { kept, scripts, instead, workshop, logs, seen: Mutex::default() })
    }

    /// Stores a pipeline that has been read from `size` bytes.
    pub(crate) async fn put_pipeline(
        &self,
        id: String,
        config: Map,
        size: usize,
        if_version: Option<i64>,
    ) -> Result<()> {
        let largest = parse_size(MAX_PIPELINE_SIZE, &self.setting(MAX_PIPELINE_SIZE).await?)?;
        if size as u64 > largest {
            return Err(Error::invalid(format!(
                "pipeline request body of size [{}] exceeds the maximum allowed size of [{}]; this limit is \
                 controlled by the [{MAX_PIPELINE_SIZE}] setting",
                size_text(size as u64),
                size_text(largest)
            )));
        }
        let limits = Limits {
            pipelines: self.setting(MAX_PIPELINES).await?.parse().unwrap_or(usize::MAX),
            all: parse_size(MAX_PIPELINES_SIZE, &self.setting(MAX_PIPELINES_SIZE).await?)? as usize,
        };
        let scripts: Arc<StoredScripts> = self.metastore.registry().read(Duration::ZERO).await?;
        let (name, checked) = (id.clone(), config.clone());
        let check = move || Pipeline::new(&name, &checked, &scripts).map(drop);
        tokio::task::spawn_blocking(check).await.map_err(Error::internal)??;
        let edit = |all: &mut Pipelines| all.put(&id, config.clone(), if_version, limits);
        self.metastore.registry().update(edit).await
    }

    pub(crate) async fn delete_pipelines(&self, expression: &str) -> Result<()> {
        let doomed = self.pipelines(Duration::ZERO).await?;
        self.check_unused(doomed.select(expression).map(|(id, _)| id).collect()).await?;
        self.metastore.registry().update(|all: &mut Pipelines| all.delete(expression)).await
    }
}

impl Node {
    /// Fails if one of these pipelines is one that an index has.
    async fn check_unused(&self, ids: Vec<&str>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let staleness = Duration::from_secs(60);
        let own = async |index: String| {
            let manifest = self.metastore.manifest(&index, staleness).await;
            // One that cannot be read is no reason to keep a pipeline.
            manifest.ok().map(|manifest| (index, Own::of(&manifest.config)))
        };
        let indexes = futures::stream::iter(self.metastore.list_indexes().await?);
        let indexes: Vec<(String, Own)> =
            indexes.map(own).buffered(MANIFESTS_AT_ONCE).filter_map(async |found| found).collect().await;
        for id in ids {
            let of = |what: &str, pipeline: fn(&Own) -> &Option<String>| {
                let has = |(_, own): &&(String, Own)| pipeline(own).as_deref() == Some(id);
                let having: Vec<&str> = indexes.iter().filter(has).map(|(index, _)| index.as_str()).collect();
                let some = having[..having.len().min(3)].join(",");
                let count = having.len();
                (count > 0).then(|| format!("the {what} pipeline for {count} index(es) including [{some}]"))
            };
            let uses = [of("default", |own| &own.usual), of("final", |own| &own.last)];
            let uses: Vec<String> = uses.into_iter().flatten().collect();
            if !uses.is_empty() {
                let reason =
                    format!("pipeline [{id}] cannot be deleted because it is {}", uses.join(" and "));
                return Err(Error::invalid(reason));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(text: &str) -> Map {
        let Ok(Value::Map(map)) = read(text) else { panic!("{text}") };
        map
    }

    #[test]
    fn pipelines_are_replaced_by_newer_ones_only() {
        let limits = Limits { pipelines: 2, all: 100 };
        let mut all = Pipelines::default();
        all.put("a", map(r#"{"z":1,"processors":[]}"#), None, limits).unwrap();
        assert_eq!(all.get("a").unwrap().config, r#"{"z":1,"processors":[]}"#);
        let mut put = |config: &str, version| all.put("a", map(config), version, limits);
        assert!(put(r#"{"version":4}"#, Some(1)).is_err());
        put(r#"{"version":4}"#, None).unwrap();
        assert!(put(r#"{"version":4}"#, Some(4)).is_err());
        put(r#"{"b":1}"#, Some(4)).unwrap();
        assert!(put(r#"{"b":2}"#, Some(4)).is_err());
        assert_eq!(all.get("a").unwrap().config, r#"{"b":1,"version":5}"#);
        assert!(all.put("b", Map::new(), Some(1), limits).is_err());

        let long = format!(r#"{{"a":"{}"}}"#, "x".repeat(90));
        assert!(all.put("b", map(&long), None, limits).unwrap_err().to_string().contains(MAX_PIPELINES_SIZE));
        all.put("b", Map::new(), None, limits).unwrap();
        assert!(all.put("c", Map::new(), None, limits).unwrap_err().to_string().contains(MAX_PIPELINES));
        all.put("a", map(&long), None, Limits { all: 1000, ..limits }).unwrap();
        all.put("a", map(&long.replace("xx", "x")), None, Limits { all: 1, ..limits }).unwrap();

        assert_eq!(all.select("b,a*").map(|(id, _)| id).collect::<Vec<_>>(), ["a", "b"]);
        assert!(all.delete("c*").is_err());
        all.delete("*").unwrap();
        all.delete("*").unwrap();
    }
}
