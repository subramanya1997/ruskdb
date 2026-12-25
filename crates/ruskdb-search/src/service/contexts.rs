//! Scrolls and points in time: searches of indexes as they were.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::{Access, Expand, Manifest, SplitMeta, now_ms};
use serde_json::Value;

use super::{Moment, Part, Scope, SearchService};
use crate::context::{Context, HeldIndex, Pages, Scroll, Secret};
use crate::ranking::SortValue;
use crate::request::{Params, PointInTime, SearchRequest, SortKey, TrackTotal};
use crate::response::SearchResponse;

/// The longest a context stays without being used. Elasticsearch's limit.
const MAX_KEEP_ALIVE: Duration = Duration::from_secs(24 * 3600);
/// The longest it stays however often it is used: what it is about is kept
/// from being removed all the while.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// For who does not say how long.
const KEEP_ALIVE: Duration = Duration::from_secs(300);

/// Replaced splits are taken to stay so much shorter than they are meant
/// to: clocks differ, and pinning takes a moment.
const MARGIN: Duration = Duration::from_secs(60);
/// Versions are pinned for longer than was asked, so that not every page
/// needs new pins.
const RESERVE: Duration = Duration::from_secs(600);

/// Requests to the bucket at once.
const CONCURRENCY: usize = 32;

/// What this node remembers of a context. A client is to use the last id it
/// was given, and may talk to any node. Many use the first one throughout,
/// which works as long as they talk to one node.
#[derive(Clone)]
pub(super) enum Remembered {
    Closed,
    /// How far a scroll has come.
    At(Arc<Position>),
}

pub(super) struct Position {
    pages: u64,
    after: Option<Vec<SortValue>>,
    until: u64,
    pinned: u64,
}

impl Remembered {
    /// Roughly how much memory it takes.
    fn weight(&self) -> u32 {
        let after = match self {
            Self::Closed => 0,
            Self::At(position) => position
                .after
                .iter()
                .flatten()
                .map(|value| match value {
                    SortValue::Text(text) => text.len() + 32,
                    _ => 32,
                })
                .sum(),
        };
        u32::try_from(160 + after).unwrap_or(u32::MAX)
    }

    pub(super) fn cache() -> moka::sync::Cache<String, Self> {
        moka::sync::Cache::builder()
            .max_capacity(32 << 20)
            .weigher(|_: &String, seen: &Self| seen.weight())
            .time_to_live(MAX_KEEP_ALIVE)
            .build()
    }
}

/// A time the way Elasticsearch writes it: the largest unit, with one digit
/// after the point.
fn in_words(time: Duration) -> String {
    let millis = time.as_millis();
    let (unit, name) = [(86_400_000, "d"), (3_600_000, "h"), (60_000, "m"), (1000, "s"), (1, "ms")]
        .into_iter()
        .find(|(unit, _)| millis >= *unit)
        .unwrap_or((1, "ms"));
    match millis * 10 / unit % 10 {
        0 => format!("{}{name}", millis / unit),
        tenth => format!("{}.{tenth}{name}", millis / unit),
    }
}

/// How long to keep a context that is to be kept for so long.
fn allowed(keep_alive: Option<Duration>) -> Result<Duration, Problem> {
    match keep_alive {
        None | Some(Duration::ZERO) => Ok(KEEP_ALIVE),
        Some(time) if time > MAX_KEEP_ALIVE => Err(Problem::bad(
            "illegal_argument_exception",
            format!(
                "Keep alive for request ({}) is too large. It must be less than ({}).",
                in_words(time),
                in_words(MAX_KEEP_ALIVE)
            ),
        )),
        Some(time) => Ok(time),
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

impl SearchService {
    /// Holds on to the indexes of a search as they are now, but for those
    /// that can have nothing for `filter`. Returns the id to search them by,
    /// and how many there are.
    pub async fn open_point_in_time(
        &self,
        scope: impl Into<Scope<'_>>,
        keep_alive: Option<Duration>,
        filter: Option<&Value>,
    ) -> Result<(String, usize)> {
        let begun = now_ms();
        let mut parts = self.parts(scope.into()).await?;
        if let Some(filter) = filter {
            parts = self.possible(parts, filter).await?;
        }
        let context = self.hold(&parts, begun, keep_alive).await?;
        Ok((context.to_id(&self.secret().await?)?, parts.len()))
    }

    async fn secret(&self) -> Result<Secret> {
        self.inner.metastore.secret().await
    }

    /// The indexes that a point in time or a scroll is about.
    pub async fn indexes_held(&self, id: &str) -> Result<Vec<String>> {
        let context = Context::of_either(id, &self.secret().await?)?;
        Ok(context.indexes.into_iter().map(|index| index.name).collect())
    }

    /// Ends what an id stands for, as far as this node is concerned.
    /// Returns how many indexes that lets go of.
    pub async fn close_point_in_time(&self, id: &str) -> Result<usize> {
        Ok(self.close(&Context::from_id(id, &self.secret().await?)?))
    }

    /// The same for a scroll.
    pub async fn close_scroll(&self, id: &str) -> Result<usize> {
        Ok(self.close(&Scroll::from_id(id, &self.secret().await?)?.context))
    }

    /// Ends every scroll that this node knows of.
    pub fn close_scrolls(&self) -> usize {
        let contexts = &self.inner.contexts_seen;
        let open: Vec<Arc<String>> = contexts
            .iter()
            .filter(|(_, seen)| matches!(seen, Remembered::At(_)))
            .map(|(key, _)| key)
            .collect();
        open.iter().for_each(|key| contexts.insert(key.to_string(), Remembered::Closed));
        open.len()
    }

    fn close(&self, context: &Context) -> usize {
        let closed = matches!(self.inner.contexts_seen.get(&context.key), Some(Remembered::Closed));
        if closed || context.until < now_ms() {
            return 0;
        }
        self.inner.contexts_seen.insert(context.key.clone(), Remembered::Closed);
        context.indexes.len()
    }

    /// `begun` is when finding the parts was begun.
    pub(super) async fn hold(
        &self,
        parts: &[Part],
        begun: u64,
        keep_alive: Option<Duration>,
    ) -> Result<Context> {
        let index = |part: &Part| HeldIndex {
            name: part.manifest.config.name.clone(),
            uuid: part.manifest.uuid.clone(),
            version: part.manifest.version,
            filter: part.filter.as_deref().cloned(),
        };
        let mut context = Context {
            key: format!("{:032x}", rand::random::<u128>()),
            // The manifests may be older than the request.
            opened: begun.saturating_sub(millis(self.inner.config.manifest_staleness)),
            until: begun,
            pinned: 0,
            indexes: parts.iter().map(index).collect(),
        };
        context.check()?;
        self.extend(&mut context, keep_alive).await?;
        Ok(context)
    }

    /// Makes a context last for this long from now, if it does not anyway.
    pub(super) async fn extend(&self, context: &mut Context, keep_alive: Option<Duration>) -> Result<()> {
        let keep_alive = allowed(keep_alive).map_err(|problem| match context.indexes.first() {
            Some(index) => problem.in_search(&index.name, &index.uuid),
            None => problem,
        })?;
        let now = now_ms();
        let latest = context.opened + millis(MAX_AGE);
        context.until = context.until.max(now + millis(keep_alive)).min(latest);
        // Whatever the indexes have replaced since stays for a while.
        let unpinned = context.opened + millis(self.inner.config.retired_grace.saturating_sub(MARGIN));
        let kept = unpinned.max(context.pinned);
        if context.until <= kept {
            return Ok(());
        }
        let until = context.until.max(now + millis(RESERVE)).min(latest);
        let first = context.pinned == 0;
        let pins: Vec<_> = context.indexes.iter().map(|index| self.pin(index, until, first)).collect();
        let pinned: Vec<u64> =
            futures::stream::iter(pins).buffer_unordered(CONCURRENCY).try_collect().await?;
        context.pinned = pinned.into_iter().min().unwrap_or(until);
        if now_ms() > kept {
            // Too late to be sure that nobody removed anything before the
            // pins were there to see.
            for index in &context.indexes {
                self.inner.metastore.refresh(&index.name).await?;
            }
            self.held_parts(context).await?;
        }
        Ok(())
    }

    async fn pin(&self, index: &HeldIndex, until: u64, first: bool) -> Result<u64> {
        match first {
            true => self.inner.metastore.pin_first(&index.name, index.version, until).await,
            false => self.inner.metastore.pin(&index.name, index.version, until).await,
        }
    }

    /// The indexes of a context as they were when it was opened.
    async fn held_parts(&self, context: &Context) -> Result<Vec<Part>> {
        let closed = matches!(self.inner.contexts_seen.get(&context.key), Some(Remembered::Closed));
        if closed || context.until < now_ms() {
            return Err(context.missing());
        }
        let parts: Vec<_> = context.indexes.iter().map(|index| self.held_part(context, index)).collect();
        futures::stream::iter(parts).buffered(CONCURRENCY).try_collect().await
    }

    async fn held_part(&self, context: &Context, index: &HeldIndex) -> Result<Part> {
        let metastore = &self.inner.metastore;
        let current = match metastore.manifest(&index.name, self.inner.config.manifest_staleness).await {
            Ok(manifest) if manifest.uuid == index.uuid => manifest,
            Ok(_) | Err(Error::NotFound(_)) => return Err(context.missing()),
            Err(e) => return Err(e),
        };
        current.check(Access::Read)?;
        let manifest = match current.version == index.version {
            true => current,
            false => {
                let held = metastore.manifest_at(&index.name, &index.uuid, index.version).await?;
                held.filter(|held| is_complete(held, &current)).ok_or_else(|| context.missing())?
            }
        };
        Ok(Part { manifest, filter: index.filter.clone().map(Arc::new) })
    }

    /// Searches the indexes of a point in time.
    pub(super) async fn search_at(
        &self,
        pit: &PointInTime,
        request: &SearchRequest,
    ) -> Result<SearchResponse> {
        let secret = self.secret().await?;
        let mut context = Context::from_id(&pit.id, &secret)?;
        let parts = self.held_parts(&context).await?;
        if pit.keep_alive.is_some() {
            self.extend(&mut context, pit.keep_alive).await?;
        }
        let mut request = request.clone();
        // Hits that rank the same go by where they are, unless the client
        // goes on from values that do not say where.
        let given = request.search_after.as_ref().map(Vec::len);
        if !request.sort.is_empty()
            && given != Some(request.sort.len())
            && !request.sort.iter().any(|key| key.field == "_shard_doc")
        {
            request.sort.push(SortKey::by("_shard_doc", false));
        }
        self.make_comparable(&parts, &mut request.sort)?;
        if let Some(looked_up) = self.looked_up(&request, Expand::DOCUMENTS).await? {
            request = looked_up;
        }
        let mut response = self.search_in(&parts, &request, Moment::begin()).await?;
        response.point_in_time = Some(context.to_id(&secret)?);
        Ok(response)
    }

    /// Runs a search and returns its first page, with an id to ask for the
    /// next one by. `body` and `params` are what `request` was read from.
    pub async fn open_scroll(
        &self,
        scope: impl Into<Scope<'_>>,
        request: &SearchRequest,
        body: &Value,
        params: &Params,
    ) -> Result<SearchResponse> {
        request.validate()?;
        let scope = scope.into();
        let secret = &self.secret().await?;
        // Later pages are to be near the same.
        let looked_up = self.body_looked_up(body, scope.expand).await?;
        let filled = match &looked_up {
            Some(body) => {
                let SearchRequest { query, knn, post_filter, rescore, .. } = SearchRequest::from_json(body)?;
                Some(SearchRequest { query, knn, post_filter, rescore, ..request.clone() })
            }
            None => None,
        };
        let (request, body) = (filled.as_ref().unwrap_or(request), looked_up.as_ref().unwrap_or(body));
        self.settled(scope, || async {
            let begun = now_ms();
            let moment = Moment::begin();
            let parts = self.parts(scope).await?;
            let mut scroll = Scroll {
                context: self.hold(&parts, begun, request.scroll.flatten()).await?,
                now: i64::try_from(moment.now).map_err(Error::internal)?,
                body: body.clone(),
                params: params.clone(),
                total: 0,
                max_score: None,
                pages: 0,
                after: None,
            };
            let mut pages = Pages::of(request.clone());
            pages.request.track_total = TrackTotal::Exact;
            self.make_comparable(&parts, &mut pages.request.sort)?;
            let mut response = self.search_in(&parts, &pages.request, moment).await?;
            pages.restore(&mut response.hits);
            if response.total > 0 {
                response.max_score = pages.score().or(response.max_score);
            }
            (scroll.total, scroll.max_score) = (response.total, response.max_score);
            self.turn_page(&mut scroll, &mut response, Some(secret))?;
            Ok(response)
        })
        .await
    }

    /// The next page of a scroll, and the last one if nothing is said about
    /// how long to wait for another.
    pub async fn scroll(&self, id: &str, keep_alive: Option<Option<Duration>>) -> Result<SearchResponse> {
        let secret = self.secret().await?;
        let goes_on = keep_alive.map(|_| &secret);
        let mut scroll = Scroll::from_id(id, &secret)?;
        if let Some(Remembered::At(seen)) = self.inner.contexts_seen.get(&scroll.context.key)
            && seen.pages > scroll.pages
        {
            (scroll.pages, scroll.after) = (seen.pages, seen.after.clone());
            let context = &mut scroll.context;
            context.until = context.until.max(seen.until);
            context.pinned = context.pinned.max(seen.pinned);
        }
        let parts = self.held_parts(&scroll.context).await?;
        if let Some(keep_alive) = keep_alive {
            self.extend(&mut scroll.context, keep_alive).await?;
        }
        let Some(after) = scroll.after.clone() else {
            let mut response = SearchResponse {
                indexes: parts.len(),
                total: scroll.total,
                max_score: scroll.max_score,
                ..SearchResponse::default()
            };
            self.turn_page(&mut scroll, &mut response, goes_on)?;
            return Ok(response);
        };
        let mut request = SearchRequest::from_json(&scroll.body)?;
        request.apply(&scroll.params)?;
        request.validate()?;
        let mut pages = Pages::of(request).later();
        self.make_comparable(&parts, &mut pages.request.sort)?;
        let moment = Moment { now: scroll.now.into(), after: Some(&after), ..Moment::begin() };
        let mut response = self.search_in(&parts, &pages.request, moment).await?;
        pages.restore(&mut response.hits);
        (response.total, response.max_score) = (scroll.total, scroll.max_score);
        (response.total_untracked, response.total_is_lower_bound) = (false, false);
        self.turn_page(&mut scroll, &mut response, goes_on)?;
        Ok(response)
    }

    /// Notes how far a scroll has come, or that it is over: then there is
    /// nothing to sign an id with.
    fn turn_page(
        &self,
        scroll: &mut Scroll,
        response: &mut SearchResponse,
        goes_on: Option<&Secret>,
    ) -> Result<()> {
        let key = scroll.context.key.clone();
        let Some(secret) = goes_on else {
            self.inner.contexts_seen.insert(key, Remembered::Closed);
            return Ok(());
        };
        scroll.pages += 1;
        scroll.after = response.last.take();
        response.scroll = Some(scroll.to_id(secret)?);
        let Context { until, pinned, .. } = scroll.context;
        let position = Position { pages: scroll.pages, after: scroll.after.clone(), until, pinned };
        self.inner.contexts_seen.insert(key, Remembered::At(Arc::new(position)));
        Ok(())
    }

    /// Sorts whole numbers of one index and fractions of another both as
    /// fractions, so that the last value of a page means the same to each.
    fn make_comparable(&self, parts: &[Part], sort: &mut [SortKey]) -> Result<()> {
        if parts.len() < 2 {
            return Ok(());
        }
        for key in sort.iter_mut().filter(|key| key.numeric_type.is_none()) {
            let mut kinds = HashSet::new();
            for part in parts {
                let ctx = self.context(&part.manifest)?;
                kinds.extend(ctx.builder.mapper().mapped(&key.field).and_then(crate::ranking::is_fraction));
            }
            if kinds.len() > 1 {
                key.numeric_type = Some(crate::request::NumericType::Double);
            }
        }
        Ok(())
    }
}

/// Whether everything an earlier version refers to is still there.
fn is_complete(held: &Manifest, current: &Manifest) -> bool {
    let live = current.splits.iter().flat_map(|split| std::iter::once(&split.id).chain(split.lists()));
    let retired = current.retired.iter().chain(&current.retired_deletes).map(|retired| &retired.id);
    let there: HashSet<&String> = live.chain(retired).collect();
    let all_of = |split: &SplitMeta| there.contains(&split.id) && split.lists().all(|id| there.contains(id));
    held.splits.iter().all(all_of)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_in_words() {
        for (millis, words) in
            [(172_800_000, "2d"), (86_400_000, "1d"), (129_600_000, "1.5d"), (90_000, "1.5m"), (0, "0ms")]
        {
            assert_eq!(in_words(Duration::from_millis(millis)), words);
        }
    }

    #[test]
    fn keeping_contexts_has_a_limit() {
        assert_eq!(allowed(None), Ok(KEEP_ALIVE));
        assert_eq!(allowed(Some(MAX_KEEP_ALIVE)), Ok(MAX_KEEP_ALIVE));
        assert!(allowed(Some(MAX_KEEP_ALIVE * 2)).unwrap_err().reason.contains("(2d) is too large"));
    }
}
