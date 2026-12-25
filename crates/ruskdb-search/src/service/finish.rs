//! Putting together what the indexes of a search have found.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use ruskdb_common::{Error, FailedShard, Problem, Result};
use ruskdb_split::SplitNumbers;
use serde_json::{Value, json};
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;

use super::failures::{self, Stop};
use super::gather::{Gathered, Outcome, max_of, place_of};
use super::{Moment, OpenSplit, Part, SearchService, join_err};
use crate::fetch::{Fetcher, Opened};
use crate::leaf;
use crate::profile::Step;
use crate::ranking::{PLACE_BITS, Ranking, SortValue};
use crate::request::{SearchRequest, TrackTotal};
use crate::response::{Hit, SearchResponse, SearchStats};
use crate::top::{self, Candidate};

/// A hit of the page: the index it is in, its split there, and the rest.
type Placed = (usize, (usize, Candidate));

impl SearchService {
    /// Searches indexes in the state given.
    pub(super) async fn search_in(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        if parts.len() > 1 && in_order(request, moment) {
            return self.search_in_turn(parts, request, moment).await;
        }
        let single = parts.len() == 1;
        let numbered = parts.iter().enumerate();
        let searches = numbered.map(|(number, part)| self.gather((number, part), request, single, moment));
        let mut found = Vec::with_capacity(parts.len());
        let mut failures = Vec::new();
        for (outcome, part) in futures::future::join_all(searches).await.into_iter().zip(parts) {
            match outcome {
                Ok(Outcome::Done(response)) => return Ok(*response),
                Ok(Outcome::Gathered(gathered)) => {
                    if gathered.timed_out && request.all_or_nothing {
                        let late = Problem::new(429, "search_timeout_exception", "Time exceeded");
                        let index = &part.manifest.config.name;
                        failures.push(FailedShard::new(late, index, &part.manifest.uuid));
                    }
                    found.push(*gathered);
                }
                Err(Stop::Request(error)) => return Err(error),
                Err(Stop::Index(problem)) => {
                    let index = &part.manifest.config.name;
                    failures.push(FailedShard::new(problem, index, &part.manifest.uuid));
                }
            }
        }
        failures::check(&failures, parts.len(), request.all_or_nothing)?;
        let mut response = self.finish(parts, found, request, moment).await?;
        response.failures = failures;
        response.took = moment.started.elapsed();
        Ok(response)
    }

    /// The same for hits that are wanted in the order in which documents are
    /// held, without a total: one index after the other, until there are
    /// enough.
    async fn search_in_turn(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        let mut found = Vec::new();
        let mut enough = request.from + request.size;
        let after = match (moment.after, request.search_after.as_deref()) {
            (Some([SortValue::Long(after)]), _) => *after,
            (_, Some([after])) => after.as_i64().unwrap_or(0),
            _ => 0,
        };
        for (number, part) in parts.iter().enumerate().skip((after >> PLACE_BITS).max(0) as usize) {
            match self.gather((number, part), request, false, moment).await {
                Ok(Outcome::Done(response)) => return Ok(*response),
                Ok(Outcome::Gathered(gathered)) => {
                    enough = enough.saturating_sub(gathered.candidates.len());
                    found.push(*gathered);
                }
                Err(Stop::Request(error)) => return Err(error),
                Err(Stop::Index(problem)) => {
                    let manifest = &part.manifest;
                    let failure = FailedShard::new(problem, &manifest.config.name, &manifest.uuid);
                    failures::check(&[failure], 1, true)?;
                }
            }
            if enough == 0 {
                break;
            }
        }
        let mut response = self.finish(parts, found, request, moment).await?;
        response.took = moment.started.elapsed();
        Ok(response)
    }

    /// Ranks the candidates of every index together, fetches the page and
    /// finishes the aggregations.
    async fn finish(
        &self,
        parts: &[Part],
        mut gathered: Vec<Gathered>,
        request: &SearchRequest,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        let mut response = SearchResponse {
            indexes: parts.len(),
            terminated_early: request.terminate_after.map(|_| false),
            ..SearchResponse::default()
        };
        let Some(first) = gathered.first() else {
            // The expression named no index: nothing matches.
            response.aggregations = request.aggs.as_ref().map(|_| json!({}));
            limit_total(&mut response, request, false);
            return Ok(response);
        };
        let ranking = first.ranking.clone();
        let collapse = first.collapse.clone();
        let aggs = first.aggs.clone();
        for other in &gathered[1..] {
            ranking.goes_with(&other.ranking).map_err(failures::in_fetch)?;
        }
        let mut stats = SearchStats::default();
        let mut capped = false;
        let mut suggested = Vec::new();
        let mut merged_aggs: Option<IntermediateAggregationResults> = None;
        let mut candidates: Vec<Placed> = Vec::new();
        for (at, found) in gathered.iter_mut().enumerate() {
            response.total += found.total;
            capped |= found.capped;
            response.timed_out |= found.timed_out;
            response.max_score = max_of(response.max_score, found.max_score);
            if found.cut_short {
                response.terminated_early = Some(true);
            }
            suggested.extend(found.suggested.take());
            stats.splits_total += found.stats.splits_total;
            stats.splits_pruned += found.stats.splits_pruned;
            stats.splits_searched += found.stats.splits_searched;
            stats.splits_opened += found.stats.splits_opened;
            if let Some(index_aggs) = found.merged_aggs.take() {
                match &mut merged_aggs {
                    None => merged_aggs = Some(index_aggs),
                    Some(all) => {
                        all.merge_fruits(index_aggs).map_err(|e| Error::InvalidRequest(e.to_string()))?
                    }
                }
            }
            candidates.extend(found.candidates.drain(..).map(|candidate| (at, candidate)));
        }
        if let Some(asked) = request.suggest.as_ref().filter(|_| !suggested.is_empty()) {
            response.suggest = Some(asked.finish(suggested, request.typed_keys)?);
        }
        response.stats = stats;
        // Ties break on index, split and document order, so paging is stable.
        let depth = if request.size == 0 { 0 } else { request.from + request.size };
        let candidates =
            top::merge(&ranking, candidates, depth, |(_, (_, hit))| hit, |(at, hit)| place_of(*at, hit));
        let mut page: Vec<Placed> = candidates.into_iter().skip(request.from).collect();

        response.hits = self.fetch_page(&gathered, &page, request.page_bytes).await?;
        page.truncate(response.hits.len());
        response.last = page.last().map(|(_, (_, hit))| hit.keys.clone());
        show_sort_values(&gathered, &page, &mut response.hits);
        if request.profile && !request.only_suggests() {
            let node = &self.inner.config.node;
            let of_index = |found: &Gathered| {
                let (profile, fetcher) = (found.profile.as_ref()?, &found.fetcher);
                Some(profile.show(node, fetcher.index(), fetcher.clock.as_ref()))
            };
            response.profile =
                Some(json!({ "shards": gathered.iter().filter_map(of_index).collect::<Value>() }));
        }
        if let (Some(collapse), Some(asked)) = (&collapse, &request.collapse) {
            for (hit, (_, (_, candidate))) in response.hits.iter_mut().zip(&page) {
                let group = candidate.group.as_ref().map(|group| collapse.show(group)).unwrap_or_default();
                if !group.is_null() {
                    hit.fields.insert(collapse.field.clone(), json!([group]));
                }
            }
            if !asked.inner_hits.is_empty() {
                self.fill_groups(parts, request, asked, moment, &mut response.hits).await?;
            }
        }

        response.aggregations = match (merged_aggs, aggs) {
            (Some(merged), Some(aggs)) => {
                let result = merged
                    .into_final_result(aggs, leaf::agg_limits())
                    .map_err(|e| Error::InvalidRequest(e.to_string()))?;
                Some(serde_json::to_value(result).map_err(Error::internal)?)
            }
            // No split was searched: an aggregation over nothing.
            (None, Some(_)) => Some(json!({})),
            _ => None,
        };

        limit_total(&mut response, request, capped);
        Ok(response)
    }

    /// Loads the hits of the final page only, each with the mapping of its
    /// own index. Once their sources have `most` bytes the rest is left out.
    async fn fetch_page(
        &self,
        gathered: &[Gathered],
        page: &[Placed],
        most: Option<usize>,
    ) -> Result<Vec<Hit>> {
        if page.is_empty() {
            return Ok(Vec::new());
        }
        let room = Room { most: most.unwrap_or(usize::MAX), used: AtomicUsize::new(0) };
        let targets = page.iter().map(|(at, (split, hit))| async move {
            let found = &gathered[*at];
            let open = found.splits[split].clone();
            // Read once for each split, and kept.
            let numbers = match found.fetcher.needs_numbers() {
                true => {
                    let started = Instant::now();
                    let numbers = self.numbers(found.fetcher.index(), &open).await?;
                    if let Some(clock) = &found.fetcher.clock {
                        clock.add(Step::Numbers, started.elapsed(), 1);
                        clock.add(Step::Whole, started.elapsed(), 0);
                    }
                    Some(numbers)
                }
                false => None,
            };
            let place = (*at, *split);
            Ok::<_, Error>(Target { place, fetcher: found.fetcher.clone(), open, numbers, hit: hit.clone() })
        });
        let targets = futures::future::try_join_all(targets).await?;
        let accounts = targets.iter().any(|target| target.fetcher.accounts());
        if targets.iter().all(|target| target.open.directory.is_local()) {
            // Everything is in local memory: one hop, no waiting on anything.
            let _turn = self.inner.cores.acquire().await.map_err(Error::internal)?;
            return tokio::task::spawn_blocking(move || {
                let mut opened = Opened::default();
                let mut hits = Vec::with_capacity(targets.len());
                for (at, target) in targets.iter().enumerate() {
                    match room.load(target, at == 0, &mut opened)? {
                        Some(hit) => hits.push(hit),
                        None => break,
                    }
                }
                if accounts { account(&targets, hits) } else { Ok(hits) }
            })
            .await
            .map_err(join_err)?;
        }
        // One task per document: each load is an independent read from the
        // split, so on a cold cache they wait on the bucket concurrently
        // instead of one after another.
        let (targets, room) = (Arc::new(targets), Arc::new(room));
        let fetches = (0..targets.len()).map(|at| {
            let (targets, room) = (targets.clone(), room.clone());
            async move {
                let turn = self.remote_turn().await?;
                tokio::task::spawn_blocking(move || {
                    let _turn = turn;
                    room.load(&targets[at], at == 0, &mut Opened::default())
                })
                .await
                .map_err(join_err)?
            }
        });
        let hits = futures::future::try_join_all(fetches).await?;
        let hits = hits.into_iter().map_while(|hit| hit).collect();
        if !accounts {
            return Ok(hits);
        }
        let _turn = self.inner.cores.acquire().await.map_err(Error::internal)?;
        tokio::task::spawn_blocking(move || account(&targets, hits)).await.map_err(join_err)?
    }
}

/// Whether hits come one index after the other, and nothing else is wanted,
/// not even what is left if an index fails.
fn in_order(request: &SearchRequest, moment: Moment<'_>) -> bool {
    (moment.after.is_some() || request.all_or_nothing)
        && request.track_total == TrackTotal::No
        && request.aggs.is_none()
        && request.suggest.is_none()
        && matches!(&request.sort[..], [key] if key.field == "_shard_doc" && !key.descending)
}

/// Reports the total the way it was asked for. Counting stopped once the
/// splits together had counted the limit; then that is the total, as in
/// Elasticsearch: "at least 10,000".
pub(super) fn limit_total(response: &mut SearchResponse, request: &SearchRequest, capped: bool) {
    response.total_untracked = request.track_total == TrackTotal::No;
    response.total_as_int = request.total_as_int;
    if let Some(limit) = request.track_total.limit()
        && (capped || (matches!(request.track_total, TrackTotal::UpTo(_)) && response.total > limit))
    {
        response.total =
            limit.max(if request.track_total == TrackTotal::Enough { response.hits.len() as u64 } else { 0 });
        response.total_is_lower_bound = true;
    }
}

/// A hit to load.
struct Target {
    /// Its index and split, by their numbers.
    place: (usize, usize),
    fetcher: Arc<Fetcher>,
    open: OpenSplit,
    numbers: Option<Arc<SplitNumbers>>,
    hit: Candidate,
}

impl Target {
    fn load(&self, opened: &mut Opened) -> Result<Hit> {
        self.fetcher.load(&self.open.stats, self.numbers.as_deref(), &self.hit, opened)
    }
}

/// How many bytes the sources of a page may have, and have so far.
struct Room {
    most: usize,
    used: AtomicUsize,
}

impl Room {
    /// `None` if there is no room for it. There is for the first.
    fn load(&self, target: &Target, first: bool, opened: &mut Opened) -> Result<Option<Hit>> {
        if self.used.load(Relaxed) >= self.most && !first {
            return Ok(None);
        }
        let hit = target.load(opened)?;
        self.used.fetch_add(hit.source.as_ref().map_or(0, |source| source.get().len()), Relaxed);
        Ok(Some(hit))
    }
}

/// Has every hit tell how it came about.
fn account(targets: &[Target], mut hits: Vec<Hit>) -> Result<Vec<Hit>> {
    let mut each: Vec<(&Target, &mut Hit)> = targets.iter().zip(&mut hits).collect();
    each.sort_by_key(|(target, _)| (target.place, target.hit.doc));
    for of_split in each.chunk_by_mut(|(a, _), (b, _)| a.place == b.place) {
        let first = of_split[0].0;
        let mut of_split: Vec<_> =
            of_split.iter_mut().map(|(target, hit)| (&target.hit, &mut **hit)).collect();
        first.fetcher.account(&first.open.stats, &mut of_split)?;
    }
    Ok(hits)
}

/// Fills in what the hits were ranked by.
fn show_sort_values(gathered: &[Gathered], page: &[Placed], hits: &mut [Hit]) {
    let rankings: Vec<&Ranking> = gathered.iter().map(|found| &found.ranking).collect();
    let widened = Ranking::widen(&rankings);
    for (hit, (at, (_, candidate))) in hits.iter_mut().zip(page) {
        let keys = rankings[*at].keys.iter().zip(&candidate.keys).zip(&widened);
        hit.sort = keys
            .map(|((key, value), widened)| match value {
                SortValue::Long(n) if *widened => Value::from(*n as f64),
                value => key.show(value),
            })
            .collect();
    }
}
