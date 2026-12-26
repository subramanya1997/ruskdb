//! Snapshots of the cluster's indexes. How they are made and kept is in
//! `ruskdb-snapshots`; this is about what goes into one.

mod repositories;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::names::{aliases_of, date_name};
use ruskdb_metastore::{Aliases, Expand, Manifest, Streams, now_ms};
use ruskdb_snapshots::{Id, Order, Record, Surroundings};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(crate) use repositories::{Definition, Opened};

use crate::Node;
use crate::tasks::{About, Progress};

pub(crate) const CREATE: &str = "cluster:admin/snapshot/create";
/// How all actions on snapshots begin. Only an admin may take one, or hear
/// about it.
pub(crate) const ACTIONS: &str = "cluster:admin/snapshot/";

/// How long a repository has to say whether somebody is making a snapshot.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);

/// Sections of the registry that are about the whole cluster. Keys are not
/// kept there, and repositories say nothing about indexes. Synonyms are copied
/// with their rules, which are elsewhere.
const GLOBAL: [&str; 5] = ["cluster_settings", "ingest_pipelines", "log_streams", "scripts", "templates"];

/// Manifests that are read at once.
const READ_AT_ONCE: usize = 32;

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

/// Whether an index was not deleted because of a snapshot.
pub(crate) fn is_copied(error: &Error) -> bool {
    matches!(error, Error::Problem(why) if why.kind == "snapshot_in_progress_exception")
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
    /// The indexes that an expression means, and the names of those that are
    /// damaged.
    async fn find_for_snapshot(
        &self,
        expression: &str,
        expand: &Expand,
    ) -> Result<(Vec<Arc<Manifest>>, Vec<String>)> {
        let targets = self.metastore.resolve(expression, expand, Duration::ZERO).await?;
        let reading = targets.into_iter().map(|target| async move {
            let read = self.metastore.manifest_of(&target, expand, Duration::ZERO).await;
            (target.index, read)
        });
        let reading: Vec<_> = reading.collect();
        let mut reading = futures::stream::iter(reading).buffered(READ_AT_ONCE);
        let (mut found, mut unreadable) = (Vec::new(), Vec::new());
        while let Some((index, read)) = reading.next().await {
            match read {
                Ok(manifest) => found.extend(manifest),
                Err(Error::Internal(_)) => unreadable.push(index),
                Err(error) => return Err(error),
            }
        }
        Ok((found, unreadable))
    }

    /// Refuses if a snapshot is being made of one of these indexes.
    pub(crate) async fn check_not_copied(&self, indexes: &[String]) -> Result<()> {
        match self.metastore.check_not_copied(indexes).await {
            Err(error) if is_copied(&error) && self.let_go(indexes).await? => {
                self.metastore.check_not_copied(indexes).await
            }
            checked => checked,
        }
    }

    /// Takes away what holds indexes for snapshots that nobody is making any
    /// more: a node that was killed has let go of nothing. Returns whether
    /// there was something.
    pub(crate) async fn let_go(&self, indexes: &[String]) -> Result<bool> {
        let mut held = Vec::new();
        for index in indexes {
            held.push((index, self.metastore.copied_for(index).await?));
        }
        // Whoever holds one has a line in some repository since before that.
        let making = match self.snapshots_being_made().await {
            Ok(making) => making,
            Err(error) => {
                tracing::warn!(%error, "cannot tell whether snapshots of indexes are still being made");
                return Ok(false);
            }
        };
        let mut has_let_go = false;
        for (index, ids) in held {
            for id in ids.iter().filter(|id| !making.contains(*id)) {
                self.metastore.unpin_snapshot(index, id).await?;
                tracing::info!(index, snapshot = id, "an index was held for a snapshot that nobody makes");
                has_let_go = true;
            }
        }
        Ok(has_let_go)
    }

    /// The ids of the snapshots that somebody is making, in any repository.
    async fn snapshots_being_made(&self) -> Result<BTreeSet<String>> {
        let known = self.repositories(Duration::ZERO).await?;
        let asking = known.0.iter().map(|(name, definition)| async move {
            let repository = self.open_repository(name, definition)?;
            let running = async {
                if !repository.terms().readonly {
                    repository.bury().await?;
                }
                let catalogue = repository.catalogue(Duration::ZERO).await?;
                Ok::<Vec<_>, Error>(catalogue.running().map(|(id, _)| id.to_string()).collect())
            };
            let no_answer = |_| Error::Unavailable(format!("repository [{name}] does not answer"));
            tokio::time::timeout(ANSWERS_WITHIN, running).await.map_err(no_answer)?
        });
        let asking: Vec<_> = asking.collect();
        Ok(futures::future::try_join_all(asking).await?.into_iter().flatten().collect())
    }

    /// What there is of all that was asked for: the indexes, and whatever
    /// belongs to them.
    async fn order(&self, wanted: Wanted) -> Result<Order> {
        let registry = self.metastore.registry();
        // First of all: an index that is made after this is missing, but no
        // stream has one that is not there yet.
        let (streams, aliases) = registry.read_both::<Streams, Aliases>(Duration::ZERO).await?;
        let expression = if wanted.indexes.is_empty() { "*" } else { &wanted.indexes };
        let (mut found, unreadable) = self.find_for_snapshot(expression, &wanted.expand).await?;
        // What a stream has given up is of no use to anybody, and once it is
        // restored it would stay. Whoever names it may still have it.
        let expired = self.metastore.expired(Duration::ZERO).await?;
        found.retain(|manifest| {
            let name = &manifest.config.name;
            expired.of(name, &manifest.uuid).is_none() || expression.split(',').any(|named| named == name)
        });
        let mut names: BTreeSet<String> = found.iter().map(|manifest| manifest.config.name.clone()).collect();
        // They fail when they are to be copied, like any other that cannot be.
        names.extend(unreadable);

        let mut around = Surroundings::default();
        for (name, stream) in streams.select(expression, true).streams {
            if !stream.indexes.iter().any(|backing| names.contains(&backing.index)) {
                continue;
            }
            // Those with what it could not take are not meant by its name,
            // but it is not whole without.
            for backing in &stream.failures.indexes {
                if names.contains(&backing.index) {
                    continue;
                }
                match self.metastore.refresh(&backing.index).await {
                    Ok(manifest) if manifest.uuid == backing.uuid => found.push(manifest),
                    Ok(_) | Err(Error::NotFound(_)) => continue,
                    // As above.
                    Err(Error::Internal(_)) => {}
                    Err(error) => return Err(error),
                }
                names.insert(backing.index.clone());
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
        let (node, repository) = (self.clone(), repository.to_string());
        let (begun, has_begun) = oneshot::channel();
        let making = tokio::spawn(async move {
            // As soon as others can see it somebody has to make it, whoever
            // has gone away meanwhile.
            let attempt = match opened.begin(&name).await {
                Ok(attempt) => attempt,
                Err(error) => {
                    let _ = begun.send(Err(error.clone()));
                    return Err(error);
                }
            };
            let own = attempt.id.clone();
            let _ = begun.send(Ok(own.clone()));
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
        Ok((has_begun.await.map_err(Error::internal)??, making))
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
