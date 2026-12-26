//! Runtime fields of the type `lookup`, which show what documents of another
//! index have. Each value they are found by takes a small search of its own.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::Lookup;
use serde_json::{Value, json};

use super::{Moment, Scope, SearchService};
use crate::fetch::Sought;
use crate::request::{FieldAsked, SearchRequest, TrackTotal};
use crate::response::Hit;

/// Searches for the lookups of one search that run at the same time.
const AT_ONCE: usize = 8;

/// How many of these searches a request may cause, and how many lookups may
/// be behind each other. Two indexes can show each other's lookups.
const MAX_SEARCHES: usize = 65_536;
const MAX_DEPTH: usize = 5;

/// How many bytes the hits of a search may get from other indexes. They may
/// all show the same document.
const MAX_BYTES: usize = 128 << 20;

/// The lookups that a search is made for.
#[derive(Clone, Copy)]
pub(super) struct Behind<'a> {
    depth: usize,
    /// How many more searches there may be.
    left: &'a AtomicUsize,
}

/// What to find: a document with this value.
type Key = (Arc<Lookup>, String);

/// What to show of it, and how many bytes that has as JSON.
type Shown = Option<(Value, usize)>;

impl SearchService {
    /// Gives hits the values they want from other indexes.
    pub(super) async fn fill_lookups(&self, hits: &mut [Hit], behind: Option<Behind<'_>>) -> Result<()> {
        let keys = |hit: &Hit| -> Vec<Key> {
            let of_one = |sought: &Sought| {
                let lookup = sought.lookup.clone();
                sought.values.iter().map(|value| (lookup.clone(), value.clone())).collect::<Vec<_>>()
            };
            hit.sought.iter().flat_map(of_one).collect()
        };
        let wanted: HashSet<Key> = hits.iter().flat_map(keys).collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let all = AtomicUsize::new(MAX_SEARCHES);
        let behind = behind.unwrap_or(Behind { depth: 0, left: &all });
        if behind.depth == MAX_DEPTH {
            return Err(refused(format!("lookup fields may show each other only [{MAX_DEPTH}] deep")));
        }
        #[allow(deprecated)] // Later versions of Rust call it `try_update`.
        if behind.left.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(wanted.len())).is_err() {
            return Err(refused(format!(
                "the lookup fields of a search may have no more than [{MAX_SEARCHES}] different values"
            )));
        }
        let behind = Behind { depth: behind.depth + 1, ..behind };
        let searches: Vec<_> = wanted
            .into_iter()
            .map(|key| async move {
                let shown = self.look_for(&key, behind).await?;
                Ok::<_, Error>((key, shown))
            })
            .collect();
        let found = futures::stream::iter(searches).buffer_unordered(AT_ONCE);
        let found: HashMap<Key, Shown> = found.try_collect().await?;

        let mut held = 0;
        for hit in hits {
            for sought in std::mem::take(&mut hit.sought) {
                let mut shown = Vec::new();
                for value in sought.values {
                    let found = found.get(&(sought.lookup.clone(), value)).and_then(Option::as_ref);
                    let Some((fields, size)) = found else { continue };
                    held += size;
                    if held > MAX_BYTES {
                        let reason = format!("the lookup fields would return more than [{MAX_BYTES}] bytes");
                        return Err(refused(reason));
                    }
                    shown.push(fields.clone());
                }
                if !shown.is_empty() {
                    hit.fields.insert(sought.name, shown.into());
                }
            }
        }
        Ok(())
    }

    /// The first document with a value.
    async fn look_for(&self, (lookup, value): &Key, behind: Behind<'_>) -> Result<Shown> {
        let index = lookup.target_index.as_str();
        // This is one name, not a list.
        if index.contains(',') {
            return Err(failed(missing(index)));
        }
        let fields = lookup.fetch_fields.iter().map(|(name, format)| FieldAsked {
            name: name.clone(),
            format: format.clone(),
            include_unmapped: false,
        });
        let request = SearchRequest {
            query: Some(json!({ "term": { &lookup.target_field: { "value": value } } })),
            size: 1,
            include_source: false,
            fields: fields.collect(),
            track_total: TrackTotal::No,
            ..SearchRequest::default()
        };
        let scope = Scope::from(index);
        // Boxed, as this is a search within a search.
        let found = Box::pin(self.settled(scope, || async {
            let parts = self.parts(scope).await?;
            let moment = Moment { behind: Some(behind), ..Moment::begin() };
            self.search_in(&parts, &request, moment).await
        }));
        let found = found.await.map_err(|error| match error {
            Error::Problem(problem) => failed(*problem),
            Error::NotFound(_) => failed(missing(index)),
            error => error,
        })?;
        let hit = found.hits.into_iter().next().filter(|hit| !hit.fields.is_empty());
        let Some(hit) = hit else { return Ok(None) };
        let fields = Value::Object(hit.fields);
        let size = serde_json::to_vec(&fields).map_err(Error::internal)?.len();
        Ok(Some((fields, size)))
    }
}

fn missing(index: &str) -> Problem {
    Problem::new(404, "index_not_found_exception", format!("no such index [{index}]"))
        .with("resource.type", "index_or_alias")
        .with("resource.id", index)
        .with("index_uuid", "_na_")
        .with("index", index)
}

fn refused(reason: String) -> Error {
    failed(Problem::bad("illegal_argument_exception", reason))
}

/// The error of a search whose hits could not get their values.
fn failed(cause: Problem) -> Error {
    let status = cause.status;
    let reason = "failed to fetch lookup fields";
    Problem { status, ..Problem::of_shards(Vec::new(), "fetch_lookup_fields", reason) }.because(cause).into()
}
