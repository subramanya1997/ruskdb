//! Scrolls and points in time: searches of indexes as they were.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, IndexConfig, Problem, Result};
use ruskdb_metastore::{Access, Manifest, Pin, SplitMeta, end_of_pin, now_ms};
use serde_json::Value;

use super::failures::Stop;
use super::{Moment, Part, Scope, SearchService};
use crate::context::{Context, HeldIndex, MISSING, Pages, Scroll, Secret};
use crate::ranking::SortValue;
use crate::request::{Params, PointInTime, SearchRequest, SortKey, TrackTotal};
use crate::response::SearchResponse;

/// The longest a context stays without being used. Elasticsearch's limit.
pub const LONGEST_KEPT: Duration = Duration::from_secs(24 * 3600);
/// The longest it stays however often it is used: what it is about is kept
/// from being removed all the while.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// How long contexts stay without being used.
#[derive(Debug, Clone, Copy)]
pub struct KeepAlive {
    /// For who does not say how long.
    pub usual: Duration,
    /// For who does.
    pub longest: Duration,
}

impl Default for KeepAlive {
    fn default() -> Self {
        Self { usual: Duration::from_secs(300), longest: LONGEST_KEPT }
    }
}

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
    /// How long a point in time stays.
    Kept(Kept),
    /// How far a scroll has come.
    At(Arc<Position>),
}

pub(super) struct Position {
    pages: u64,
    after: Option<Vec<SortValue>>,
    kept: Kept,
    /// What has to be let go of at the end, if there is anything.
    pinned: Option<Context>,
}

/// How long a context stays, and how long what it is about does.
#[derive(Clone, Copy)]
pub(super) struct Kept {
    until: u64,
    pinned: u64,
}

impl Kept {
    fn of(context: &Context) -> Self {
        Self { until: context.until, pinned: context.pinned }
    }
}

/// Who holds on to what a context is about.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Holder {
    /// A client, who may forget to let go. There can be only so many.
    Client,
    /// An operation of this node, which is to come to its end.
    Operation,
}

impl Remembered {
    /// Roughly how much memory it takes.
    fn weight(&self) -> u32 {
        let Self::At(position) = self else { return 160 };
        let value = |value: &SortValue| match value {
            SortValue::Text(text) => text.len() + 32,
            SortValue::Version(version) => 3 * version.text.len() + 64,
            _ => 32,
        };
        let after: usize = position.after.iter().flatten().map(value).sum();
        let index = |index: &HeldIndex| index.name.len() + index.uuid.len() + 100;
        let pinned: usize = position.pinned.iter().flat_map(|context| &context.indexes).map(index).sum();
        u32::try_from(200 + after + pinned).unwrap_or(u32::MAX)
    }

    pub(super) fn cache() -> moka::sync::Cache<String, Self> {
        moka::sync::Cache::builder()
            .max_capacity(32 << 20)
            .weigher(|_: &String, seen: &Self| seen.weight())
            .time_to_live(LONGEST_KEPT)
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

impl KeepAlive {
    /// How long to keep a context that is to be kept for so long.
    fn allow(self, asked: Option<Duration>) -> Result<Duration, Problem> {
        let longest = self.longest.min(LONGEST_KEPT);
        match asked {
            None | Some(Duration::ZERO) => Ok(self.usual.min(longest)),
            Some(time) if time > longest => Err(Problem::bad(
                "illegal_argument_exception",
                format!(
                    "Keep alive for request ({}) is too large. It must be less than ({}). This limit can be set \
                     by changing the [search.max_keep_alive] cluster level setting.",
                    in_words(time),
                    in_words(longest)
                ),
            )),
            Some(time) => Ok(time),
        }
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
        let scope = scope.into();
        let mut parts = self.parts(scope).await?;
        if let Some(filter) = filter {
            let looked_up = self.body_looked_up(filter, scope).await?;
            parts = self.possible(parts, looked_up.as_ref().unwrap_or(filter), None).await?;
        }
        let context = self.hold(&parts, begun, keep_alive, Holder::Client).await?;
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
        self.close(Context::from_id(id, &self.secret().await?)?).await
    }

    /// The same for scrolls: for all of them, or for none if one of the ids
    /// is none.
    pub async fn close_scrolls(&self, ids: &[&str]) -> Result<usize> {
        let secret = &self.secret().await?;
        let scrolls: Vec<Scroll> = ids.iter().map(|id| Scroll::from_id(id, secret)).collect::<Result<_>>()?;
        let mut freed = 0;
        for scroll in scrolls {
            freed += self.close(scroll.context).await?;
        }
        Ok(freed)
    }

    /// Ends every scroll that this node knows of.
    pub async fn close_every_scroll(&self) -> usize {
        let contexts = &self.inner.contexts_seen;
        let mut open = Vec::new();
        for (key, seen) in contexts {
            if let Remembered::At(position) = seen {
                open.push((key, position));
            }
        }
        for (key, _) in &open {
            contexts.insert(key.to_string(), Remembered::Closed);
        }
        let pinned: Vec<_> = open
            .iter()
            .filter_map(|(_, at)| at.pinned.as_ref())
            .map(|context| self.let_go(context))
            .collect();
        futures::stream::iter(pinned).buffer_unordered(CONCURRENCY).for_each(async |()| {}).await;
        open.len()
    }

    async fn close(&self, mut context: Context) -> Result<usize> {
        let open = self.recall(&mut context);
        if !open || context.until < now_ms() {
            return Ok(0);
        }
        self.inner.contexts_seen.insert(context.key.clone(), Remembered::Closed);
        self.let_go(&context).await;
        Ok(context.indexes.len())
    }

    /// Fills in how long this node knows a context to stay, if it has been
    /// used since it was given out. Returns whether it is still open, as far
    /// as this node knows.
    fn recall(&self, context: &mut Context) -> bool {
        let kept = match self.inner.contexts_seen.get(&context.key) {
            None => return true,
            Some(Remembered::Closed) => return false,
            Some(Remembered::Kept(kept)) => kept,
            Some(Remembered::At(position)) => position.kept,
        };
        context.until = context.until.max(kept.until);
        context.pinned = context.pinned.max(kept.pinned);
        true
    }

    /// Removes the pins of a context. Those that stay end by themselves.
    async fn let_go(&self, context: &Context) {
        if context.pinned == 0 {
            return;
        }
        let removals: Vec<_> = context
            .indexes
            .iter()
            .map(|index| async move {
                let pin = Pin { version: index.version, until: context.pinned, holder: &context.key };
                if let Err(error) = self.inner.metastore.unpin(&index.name, &pin).await {
                    tracing::warn!(index = index.name, %error, "could not remove a pin");
                }
            })
            .collect();
        futures::stream::iter(removals).buffer_unordered(CONCURRENCY).for_each(async |()| {}).await;
    }

    /// `begun` is when finding the parts was begun.
    pub(super) async fn hold(
        &self,
        parts: &[Part],
        begun: u64,
        keep_alive: Option<Duration>,
        holder: Holder,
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
        let expired = self.inner.metastore.expired(self.inner.config.manifest_staleness).await?;
        // An index that its data stream has given up is kept for those who
        // began before that, not for those who come now.
        let unpinned = match context.indexes.iter().any(|it| expired.of(&it.name, &it.uuid).is_some()) {
            true => 0,
            false => self.unpinned(&context),
        };
        self.extend_beyond(unpinned, &mut context, parts, keep_alive, holder).await?;
        Ok(context)
    }

    /// Until when a context can do without pins. Whatever its indexes have
    /// replaced since stays for a while, and so does an index that its data
    /// stream has given up.
    fn unpinned(&self, context: &Context) -> u64 {
        context.opened + millis(self.inner.config.retired_grace.saturating_sub(MARGIN))
    }

    /// Makes a context last for this long from now, if it does not anyway.
    /// `parts` are its indexes.
    pub(super) async fn extend(
        &self,
        context: &mut Context,
        parts: &[Part],
        keep_alive: Option<Duration>,
        holder: Holder,
    ) -> Result<()> {
        self.extend_beyond(self.unpinned(context), context, parts, keep_alive, holder).await
    }

    async fn extend_beyond(
        &self,
        unpinned: u64,
        context: &mut Context,
        parts: &[Part],
        keep_alive: Option<Duration>,
        holder: Holder,
    ) -> Result<()> {
        let limits = match self.inner.keep_alive_rule.get() {
            Some(rule) if holder == Holder::Client => rule().await?,
            _ => KeepAlive::default(),
        };
        let keep_alive = limits.allow(keep_alive).map_err(|problem| match context.indexes.first() {
            Some(index) => problem.in_search(&index.name, &index.uuid),
            None => problem,
        })?;
        let now = now_ms();
        let latest = context.opened + millis(MAX_AGE);
        context.until = context.until.max(now + millis(keep_alive)).min(latest);
        let kept = unpinned.max(context.pinned);
        if context.until <= kept {
            return Ok(());
        }
        let before = context.clone();
        context.pinned = end_of_pin(now, context.until.max(now + millis(RESERVE)).min(latest));
        // Nothing can be kept of what has gone.
        let there: Vec<&HeldIndex> = (context.indexes.iter().zip(parts))
            .filter(|(_, part)| part.gone.is_none())
            .map(|(index, _)| index)
            .collect();
        let limited = holder == Holder::Client && before.pinned == 0;
        let pins: Vec<_> = there.iter().map(|index| self.pin(context, index, limited)).collect();
        let pinned: Result<()> =
            futures::stream::iter(pins).buffer_unordered(CONCURRENCY).try_collect().await;
        if let Err(error) = pinned {
            self.let_go(context).await;
            return Err(error);
        }
        self.let_go(&before).await;
        if now_ms() > kept {
            // Too late to be sure that nobody removed anything before the
            // pins were there to see.
            for index in &there {
                match self.inner.metastore.refresh(&index.name).await {
                    Ok(_) | Err(Error::NotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            let now = self.held_parts(context).await?;
            let expired = self.inner.metastore.expired(Duration::ZERO).await?;
            let is_sealed = |it: &HeldIndex| expired.of(&it.name, &it.uuid).is_some_and(|it| it.sealed);
            if now.iter().zip(parts).any(|(now, part)| now.gone.is_some() && part.gone.is_none())
                || there.iter().any(|index| is_sealed(index))
            {
                self.let_go(context).await;
                return Err(context.missing());
            }
        }
        Ok(())
    }

    async fn pin(&self, context: &Context, index: &HeldIndex, limited: bool) -> Result<()> {
        let pin = Pin { version: index.version, until: context.pinned, holder: &context.key };
        match limited {
            true => self.inner.metastore.pin_first(&index.name, &pin).await,
            false => self.inner.metastore.pin(&index.name, &pin).await,
        }
    }

    /// The indexes of a context as they were when it was opened. Those that
    /// cannot be searched any more say why. It is an error if none can.
    async fn held_parts(&self, context: &Context) -> Result<Vec<Part>> {
        if context.until < now_ms() {
            return Err(context.missing());
        }
        let parts: Vec<_> = context.indexes.iter().map(|index| self.held_part(context, index)).collect();
        let parts: Vec<Part> = futures::stream::iter(parts).buffered(CONCURRENCY).try_collect().await?;
        if parts.iter().any(|part| part.gone.is_none()) {
            return Ok(parts);
        }
        match parts.first().and_then(|part| part.gone.clone()) {
            None => Ok(parts),
            Some(gone) if gone.kind == MISSING => Err(context.missing()),
            Some(closed) => Err(closed.into()),
        }
    }

    async fn held_part(&self, context: &Context, index: &HeldIndex) -> Result<Part> {
        let metastore = &self.inner.metastore;
        let known = metastore.manifest(&index.name, self.inner.config.manifest_staleness).await;
        if let Some(part) = self.as_held(known, index).await? {
            return Ok(part);
        }
        // What this node knows may be older than the context, which another
        // node has opened.
        let current = metastore.refresh(&index.name).await;
        if let Some(part) = self.as_held(current, index).await? {
            return Ok(part);
        }
        let config = IndexConfig { name: index.name.clone(), ..IndexConfig::default() };
        let nothing =
            Manifest { config, uuid: index.uuid.clone(), version: index.version, ..Manifest::default() };
        Ok(Part { manifest: Arc::new(nothing), filter: None, gone: Some(context.gone()) })
    }

    /// An index the way a context holds it, if that can still be read, given
    /// how it is now.
    async fn as_held(&self, current: Result<Arc<Manifest>>, index: &HeldIndex) -> Result<Option<Part>> {
        let current = match current {
            Ok(manifest) if manifest.uuid == index.uuid => manifest,
            Ok(_) | Err(Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let gone = match current.check(Access::Read).map_err(Stop::from) {
            Ok(()) => None,
            Err(Stop::Index(closed)) => Some(closed),
            Err(Stop::Request(error)) => return Err(error),
        };
        let manifest = match current.version == index.version {
            true => current,
            false => {
                let held = self.inner.metastore.manifest_at(&index.name, &index.uuid, index.version).await?;
                let Some(held) = held.filter(|held| is_complete(held, &current)) else { return Ok(None) };
                held
            }
        };
        Ok(Some(Part { manifest, filter: index.filter.clone().map(Arc::new), gone }))
    }

    /// Searches the indexes of a point in time.
    pub(super) async fn search_at(
        &self,
        pit: &PointInTime,
        request: &SearchRequest,
    ) -> Result<SearchResponse> {
        let secret = self.secret().await?;
        let mut context = Context::from_id(&pit.id, &secret)?;
        if !self.recall(&mut context) {
            return Err(context.missing());
        }
        let parts = self.held_parts(&context).await?;
        if pit.keep_alive.is_some() {
            self.extend(&mut context, &parts, pit.keep_alive, Holder::Client).await?;
            self.inner.contexts_seen.insert(context.key.clone(), Remembered::Kept(Kept::of(&context)));
        }
        let mut request = request.clone();
        if request.sorts_by_score {
            // Here the values matter, as the next page goes on from them.
            request.sort = vec![SortKey::by("_score", true)];
        }
        // Hits that rank the same go by where they are, unless the client
        // goes on from values that do not say where.
        let given = request.search_after.as_ref().map(Vec::len);
        if !request.sort.is_empty()
            && given != Some(request.sort.len())
            && !request.sort.iter().any(|key| key.field == "_shard_doc")
        {
            request.sort.push(SortKey::by("_shard_doc", false));
        }
        let mut indexes: Vec<&str> = parts.iter().map(|part| part.manifest.config.name.as_str()).collect();
        indexes.dedup();
        let indexes = indexes.join(",");
        if let Some(looked_up) = self.looked_up(&request, Scope::from(&indexes)).await? {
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
        let request = &*request.unwrapped();
        let boosted = self.boosted(scope.expand, request).await?;
        let request = boosted.as_ref().unwrap_or(request);
        let secret = &self.secret().await?;
        // Later pages are to be near the same.
        let looked_up = self.body_looked_up(body, scope).await?;
        let filled = match &looked_up {
            Some(body) => {
                let read = SearchRequest::from_json(body)?.unwrapped().into_owned();
                let SearchRequest { query, knn, post_filter, rescore, aggs, highlight, .. } = read;
                Some(SearchRequest { query, knn, post_filter, rescore, aggs, highlight, ..request.clone() })
            }
            None => None,
        };
        let (request, body) = (filled.as_ref().unwrap_or(request), looked_up.as_ref().unwrap_or(body));
        self.settled(scope, || async {
            let begun = now_ms();
            let moment = Moment::begin();
            let parts = self.parts(scope).await?;
            let mut scroll = Scroll {
                context: self.hold(&parts, begun, request.scroll.flatten(), Holder::Client).await?,
                now: i64::try_from(moment.now).map_err(Error::internal)?,
                body: body.clone(),
                params: params.clone(),
                indices_boost: request.indices_boost.clone(),
                total: 0,
                max_score: None,
                pages: 0,
                after: None,
            };
            let mut pages = Pages::of(request.clone());
            pages.request.track_total = TrackTotal::Exact;
            let mut response = self.search_in(&parts, &pages.request, moment).await?;
            pages.restore(&mut response.hits);
            if response.total > 0 {
                response.max_score = pages.score().or(response.max_score);
            }
            (scroll.total, scroll.max_score) = (response.total, response.max_score);
            self.turn_page(&mut scroll, &mut response, Some(secret)).await?;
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
        if !self.recall(&mut scroll.context) {
            return Err(scroll.context.missing());
        }
        if let Some(Remembered::At(seen)) = self.inner.contexts_seen.get(&scroll.context.key)
            && seen.pages > scroll.pages
        {
            (scroll.pages, scroll.after) = (seen.pages, seen.after.clone());
        }
        let parts = self.held_parts(&scroll.context).await?;
        if let Some(keep_alive) = keep_alive {
            self.extend(&mut scroll.context, &parts, keep_alive, Holder::Client).await?;
        }
        let Some(after) = scroll.after.clone() else {
            let mut response = SearchResponse {
                indexes: parts.len(),
                total: scroll.total,
                max_score: scroll.max_score,
                failures: parts.iter().filter_map(Part::failure).collect(),
                ..SearchResponse::default()
            };
            self.turn_page(&mut scroll, &mut response, goes_on).await?;
            return Ok(response);
        };
        let mut request = SearchRequest::from_json(&scroll.body)?;
        request.apply(&scroll.params)?;
        request.scroll = Some(keep_alive.flatten());
        request.validate()?;
        let mut request = request.unwrapped().into_owned();
        // What the names stood for when it began.
        request.indices_boost = scroll.indices_boost.clone();
        let pages = Pages::of(request).later();
        let moment = Moment { now: scroll.now.into(), after: Some(&after), ..Moment::begin() };
        let mut response = self.search_in(&parts, &pages.request, moment).await?;
        pages.restore(&mut response.hits);
        (response.total, response.max_score) = (scroll.total, scroll.max_score);
        (response.total_untracked, response.total_is_lower_bound) = (false, false);
        self.turn_page(&mut scroll, &mut response, goes_on).await?;
        Ok(response)
    }

    /// Notes how far a scroll has come, or that it is over: then there is
    /// nothing to sign an id with.
    async fn turn_page(
        &self,
        scroll: &mut Scroll,
        response: &mut SearchResponse,
        goes_on: Option<&Secret>,
    ) -> Result<()> {
        let key = scroll.context.key.clone();
        let Some(secret) = goes_on else {
            self.inner.contexts_seen.insert(key, Remembered::Closed);
            self.let_go(&scroll.context).await;
            return Ok(());
        };
        scroll.pages += 1;
        scroll.after = response.last.take();
        response.scroll = Some(scroll.to_id(secret)?);
        let position = Position {
            pages: scroll.pages,
            after: scroll.after.clone(),
            kept: Kept::of(&scroll.context),
            pinned: (scroll.context.pinned > 0).then(|| scroll.context.clone()),
        };
        self.inner.contexts_seen.insert(key, Remembered::At(Arc::new(position)));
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
        let (minute, limits) = (Duration::from_secs(60), KeepAlive::default());
        assert_eq!(limits.allow(None), Ok(5 * minute));
        assert_eq!(limits.allow(Some(LONGEST_KEPT)), Ok(LONGEST_KEPT));
        assert!(limits.allow(Some(LONGEST_KEPT * 2)).unwrap_err().reason.contains("(2d) is too large"));
        let short = KeepAlive { usual: minute, longest: minute };
        assert_eq!(short.allow(Some(Duration::ZERO)), Ok(minute));
        assert!(short.allow(Some(2 * minute)).unwrap_err().reason.contains("(2m) is too large"));
    }
}
