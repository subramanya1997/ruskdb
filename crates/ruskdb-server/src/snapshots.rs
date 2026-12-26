//! Snapshots of the cluster's indexes. How they are made and kept is in
//! `ruskdb-snapshots`; this is about what goes into one.

mod repositories;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::names::{aliases_of, date_name};
use ruskdb_metastore::{Aliases, Expand, Streams, now_ms};
use ruskdb_snapshots::{Id, Order, Record, Surroundings};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

pub(crate) use repositories::{Definition, Opened};

use crate::Node;
use crate::tasks::{About, Progress};

pub(crate) const CREATE: &str = "cluster:admin/snapshot/create";

/// Sections of the registry that are about the whole cluster. Keys are not
/// kept there, and repositories say nothing about indexes. Synonyms are copied
/// with their rules, which are elsewhere.
const GLOBAL: [&str; 5] = ["cluster_settings", "ingest_pipelines", "log_streams", "scripts", "templates"];

/// Room for what users note about a snapshot.
const MAX_METADATA: usize = 1024;

/// What a snapshot is to have in it, as it was asked for.
pub(crate) struct Wanted {
    pub indexes: String,
    pub expand: Expand,
    pub partial: bool,
    pub global: bool,
    pub synonyms: bool,
    pub metadata: Option<Value>,
}

struct Going(Arc<Mutex<ruskdb_snapshots::Progress>>);

impl Progress for Going {
    fn status(&self) -> Option<Value> {
        serde_json::to_value(*self.0.lock()).ok()
    }
}

fn check_name(repository: &str, name: &str) -> Result<()> {
    let why = if name.is_empty() {
        "cannot be empty"
    } else if name.len() > 255 {
        "cannot be longer than 255 bytes"
    } else if name.chars().any(char::is_whitespace) {
        "must not contain whitespace"
    } else if name.contains(',') {
        "must not contain ','"
    } else if name.contains('#') {
        "must not contain '#'"
    } else if name.starts_with('_') {
        "must not start with '_'"
    } else if name.to_lowercase() != name {
        "must be lowercase"
    } else if name.chars().any(|c| c.is_control() || r#""*/<>?\|"#.contains(c)) {
        r#"must not contain the following characters ['"','*','/','<','>','?','\','|']"#
    } else {
        return Ok(());
    };
    let reason = format!("[{repository}:{name}] Invalid snapshot name [{name}], {why}");
    Err(Problem::bad("invalid_snapshot_name_exception", reason).into())
}

impl Node {
    /// What there is of all that was asked for: the indexes, and whatever
    /// belongs to them.
    async fn order(&self, wanted: Wanted) -> Result<Order> {
        let registry = self.metastore.registry();
        // First of all: an index that is made after this is missing, but no
        // stream has one that is not there yet.
        let (streams, aliases) = registry.read_both::<Streams, Aliases>(Duration::ZERO).await?;
        let expression = if wanted.indexes.is_empty() { "*" } else { &wanted.indexes };
        let mut found = self.metastore.find(expression, &wanted.expand, Duration::ZERO).await?;
        // What a stream has given up is of no use to anybody, and once it is
        // restored it would stay. Whoever names it may still have it.
        let expired = self.metastore.expired(Duration::ZERO).await?;
        found.retain(|manifest| {
            let name = &manifest.config.name;
            expired.of(name, &manifest.uuid).is_none() || expression.split(',').any(|named| named == name)
        });
        let mut names: BTreeSet<String> = found.iter().map(|manifest| manifest.config.name.clone()).collect();

        let mut around = Surroundings::default();
        for (name, stream) in streams.select(expression, true).streams {
            if !stream.indexes.iter().any(|backing| names.contains(&backing.index)) {
                continue;
            }
            // Those with what it could not take are not meant by its name,
            // but it is not whole without.
            for backing in &stream.failures.indexes {
                if !names.contains(&backing.index)
                    && let Ok(manifest) = self.metastore.refresh(&backing.index).await
                    && manifest.uuid == backing.uuid
                {
                    names.insert(backing.index.clone());
                    found.push(manifest);
                }
            }
            around.streams.insert(name.to_string(), stream.clone());
            let of_stream =
                aliases.of(name, &stream.id).map(|(name, alias)| (name.to_string(), alias.clone()));
            around.aliases.insert(name.to_string(), of_stream.collect());
        }
        for manifest in &found {
            around.aliases.insert(manifest.config.name.clone(), aliases_of(&aliases, manifest));
        }
        around.aliases.retain(|_, aliases| !aliases.is_empty());
        if wanted.global {
            around.global = Some(registry.raw(&GLOBAL, Duration::ZERO).await?);
        }
        if let Some(metadata) = wanted.metadata {
            let text = metadata.to_string();
            if text.len() > MAX_METADATA {
                let why = format!("metadata must be smaller than {MAX_METADATA} bytes, was [{}]", text.len());
                return Err(crate::api::validation_failed(&[why]));
            }
            around.metadata = Some(RawValue::from_string(text).map_err(Error::internal)?);
        }
        Ok(Order {
            indexes: names.into_iter().collect(),
            partial: wanted.partial,
            synonyms: wanted.synonyms,
            around,
        })
    }

    /// Begins to make a snapshot. It is seen through even if nobody waits
    /// for it. Returns what it is called and how it will end.
    pub(crate) async fn begin_snapshot(
        &self,
        repository: &str,
        name: &str,
        wanted: Wanted,
        opaque_id: Option<String>,
    ) -> Result<(Id, JoinHandle<Result<Arc<Record>>>)> {
        let opened = self.repository(repository).await?;
        let name = date_name(name, now_ms())?.into_owned();
        check_name(repository, &name)?;
        let order = self.order(wanted).await?;
        let progress = Arc::new(Mutex::new(ruskdb_snapshots::Progress::default()));
        let about = About {
            action: CREATE,
            description: format!("snapshot [{repository}:{name}]"),
            cancellable: true,
            opaque_id,
        };
        let task = self.tasks.begin(&self.identity.id, about, Arc::new(Going(progress.clone())))?;
        let attempt = opened.begin(&name).await?;
        let (id, node, repository) = (attempt.id.clone(), self.clone(), repository.to_string());
        let own = id.clone();
        let making = tokio::spawn(async move {
            let making = attempt.make(&node.storage, &node.metastore, order, &progress);
            let stopping = async {
                task.until_cancelled().await;
                opened.stop(&own, task.cancelled().unwrap_or_default());
                std::future::pending::<()>().await
            };
            let made = tokio::select! {
                made = making => made,
                () = stopping => Err(Error::internal("a task that never ends has ended")),
            };
            if let Ok(record) = &made {
                let copied: u64 = record.indexes.iter().map(|index| index.new_bytes).sum();
                tracing::info!(
                    repository,
                    snapshot = name,
                    indexes = record.indexes.len(),
                    failed = record.failures.len(),
                    copied_bytes = copied,
                    "snapshot made"
                );
            }
            made
        });
        Ok((id, making))
    }
}

/// How many shards a snapshot has, and how many it was to have. Every index
/// has one.
pub(crate) fn shards(done: usize, failed: usize) -> Value {
    json!({ "total": done + failed, "failed": failed, "successful": done })
}

/// The indexes and streams in a snapshot by name, for those that only look.
pub(crate) fn names_in(record: &Record) -> (Vec<&str>, Vec<&str>) {
    let indexes = record.indexes.iter().map(|index| index.name.as_str()).collect();
    (indexes, record.around.streams.keys().map(String::as_str).collect())
}

/// What whoever made a snapshot has noted.
pub(crate) fn metadata(record: &Record) -> Option<Value> {
    serde_json::from_str(record.around.metadata.as_ref()?.get()).ok()
}
