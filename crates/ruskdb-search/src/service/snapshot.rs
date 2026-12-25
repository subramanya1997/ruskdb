//! The state of indexes for something that goes through them page by page
//! and must miss nothing: updates and deletions by query, and copies.

use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::now_ms;

use super::contexts::Holder;
use super::{Moment, Part, Scope, SearchService};
use crate::context::Context;
use crate::request::SearchRequest;
use crate::response::SearchResponse;

/// Indexes as they were at one moment, held for as long as they are used.
///
/// What they consist of is kept from being removed until some time after the
/// last search, like that of a point in time. Nothing has to be done at the
/// end: what keeps it is shared with others, and ends by itself.
pub struct Snapshot {
    context: Mutex<Context>,
    parts: Vec<Part>,
    /// What `now` stands for in queries.
    now: i128,
    keep_alive: Duration,
}

impl Snapshot {
    /// The names of the indexes, in the order in which `_shard_doc` goes.
    pub fn indexes(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().map(|part| part.manifest.config.name.as_str())
    }

    /// The versions at which the indexes are held.
    pub fn versions(&self) -> impl Iterator<Item = (&str, u64)> {
        self.parts.iter().map(|part| (part.manifest.config.name.as_str(), part.manifest.version))
    }

    /// Which index of this name is meant: another may have taken its place.
    pub fn uuid_of(&self, index: &str) -> Option<&str> {
        let mut parts = self.parts.iter().map(|part| &part.manifest);
        parts.find(|manifest| manifest.config.name == index).map(|manifest| manifest.uuid.as_str())
    }
}

impl SearchService {
    /// Holds on to indexes as they are now. `keep_alive` is the longest time
    /// there will be between two searches, a day at most.
    pub async fn snapshot(&self, scope: impl Into<Scope<'_>>, keep_alive: Duration) -> Result<Snapshot> {
        let begun = now_ms();
        let parts = self.parts(scope.into()).await?;
        let context = self.hold(&parts, begun, Some(keep_alive), Holder::Operation).await?;
        Ok(Snapshot { context: Mutex::new(context), parts, now: crate::query::now(), keep_alive })
    }

    /// Searches a snapshot. It is an error if anything of it cannot be read:
    /// hits are never left out for that.
    ///
    /// The cheapest way through all hits, also of a slice, is to sort by
    /// `_shard_doc` alone, to track no total, and to pass the sort value of
    /// the last hit of a page as `search_after` for the next. What lies
    /// before is not looked at again.
    pub async fn search_snapshot(
        &self,
        snapshot: &Snapshot,
        request: &SearchRequest,
    ) -> Result<SearchResponse> {
        self.keep_snapshot(snapshot).await?;
        let mut request = request.clone();
        request.all_or_nothing = Some(true);
        // Slices are for searches that go on, which this is.
        let slice = request.slice.take();
        request.validate()?;
        request.slice = slice;
        // Whoever writes sources somewhere would lose what is left out.
        request.source_filter.get_or_insert_default().exclude_vectors.get_or_insert(false);
        let moment = Moment { now: snapshot.now, ..Moment::begin() };
        let response = self.search_in(&snapshot.parts, &request, moment).await?;
        match response.failures.is_empty() {
            true => Ok(response),
            false => Err(Error::internal("a search of a snapshot has left something out")),
        }
    }

    /// Holds a snapshot for longer if it is time to. Every search does so;
    /// this is for pauses that take longer than was said at the beginning.
    pub async fn keep_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        let mut context = snapshot.context.lock().clone();
        let left = context.until.saturating_sub(now_ms());
        if u128::from(left) > snapshot.keep_alive.as_millis() / 2 {
            return Ok(());
        }
        if left == 0 {
            return Err(context.missing());
        }
        self.extend(&mut context, &snapshot.parts, Some(snapshot.keep_alive), Holder::Operation).await?;
        let mut held = snapshot.context.lock();
        if held.until < context.until {
            *held = context;
        }
        Ok(())
    }
}
