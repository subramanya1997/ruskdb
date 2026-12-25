//! Putting together what the indexes of a search have found.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use ruskdb_common::{Error, FailedShard, Result};
use ruskdb_split::SplitNumbers;
use serde_json::{Value, json};
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;

use super::failures::{self, Stop};
use super::gather::{Gathered, Outcome, max_of, place_of};
use super::{Moment, OpenSplit, Part, SearchService, join_err};
use crate::fetch::{Fetcher, Opened};
use crate::leaf;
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
                Ok(Outcome::Gathered(gathered)) => found.push(*gathered),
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
            total_untracked: request.track_total == TrackTotal::No,
            total_as_int: request.total_as_int,
            terminated_early: request.terminate_after.map(|_| false),
            ..SearchResponse::default()
        };
        let Some(first) = gathered.first() else {
            // The expression named no index: nothing matches.
            response.aggregations = request.aggs.as_ref().map(|_| json!({}));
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

        // Counting stopped once the splits together had counted the limit.
        // Report the limit itself, as Elasticsearch does: "at least 10,000".
        if let Some(limit) = request.track_total.limit()
            && (capped || (matches!(request.track_total, TrackTotal::UpTo(_)) && response.total > limit))
        {
            response.total = limit.max(if request.track_total == TrackTotal::Enough {
                response.hits.len() as u64
            } else {
                0
            });
            response.total_is_lower_bound = true;
        }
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
        struct Target {
            fetcher: Arc<Fetcher>,
            open: OpenSplit,
            numbers: Option<Arc<SplitNumbers>>,
            hit: Candidate,
        }
        impl Target {
            fn load(&self, opened: &mut Opened) -> Result<Hit> {
                self.fetcher.load(&self.open.stats, self.numbers.as_deref(), &self.hit, opened)
            }

            /// `None` if there is no room for it. There is for the first.
            fn load_into(&self, room: &Room, first: bool, opened: &mut Opened) -> Result<Option<Hit>> {
                if room.used.load(Relaxed) >= room.most && !first {
                    return Ok(None);
                }
                let hit = self.load(opened)?;
                room.used.fetch_add(hit.source.as_ref().map_or(0, |source| source.get().len()), Relaxed);
                Ok(Some(hit))
            }
        }
        struct Room {
            most: usize,
            used: AtomicUsize,
        }
        let room = Room { most: most.unwrap_or(usize::MAX), used: AtomicUsize::new(0) };
        if page.is_empty() {
            return Ok(Vec::new());
        }
        let targets = page.iter().map(|(at, (split, hit))| async move {
            let found = &gathered[*at];
            let open = found.splits[split].clone();
            // Read once for each split, and kept.
            let numbers = match found.fetcher.needs_numbers() {
                true => Some(self.numbers(found.fetcher.index(), &open).await?),
                false => None,
            };
            Ok::<_, Error>(Target { fetcher: found.fetcher.clone(), open, numbers, hit: hit.clone() })
        });
        let targets = futures::future::try_join_all(targets).await?;
        if targets.iter().all(|target| target.open.directory.is_local()) {
            // Everything is in local memory: one hop, no waiting on anything.
            let _turn = self.inner.cores.acquire().await.map_err(Error::internal)?;
            return tokio::task::spawn_blocking(move || {
                let mut opened = Opened::default();
                let mut hits = Vec::with_capacity(targets.len());
                for (n, target) in targets.iter().enumerate() {
                    match target.load_into(&room, n == 0, &mut opened)? {
                        Some(hit) => hits.push(hit),
                        None => break,
                    }
                }
                Ok(hits)
            })
            .await
            .map_err(join_err)?;
        }
        // One task per document: each load is an independent read from the
        // split, so on a cold cache they wait on the bucket concurrently
        // instead of one after another.
        let room = Arc::new(room);
        let fetches = targets.into_iter().enumerate().map(|(n, target)| {
            let room = room.clone();
            async move {
                let turn = self.remote_turn().await?;
                tokio::task::spawn_blocking(move || {
                    let _turn = turn;
                    target.load_into(&room, n == 0, &mut Opened::default())
                })
                .await
                .map_err(join_err)?
            }
        });
        let hits = futures::future::try_join_all(fetches).await?;
        Ok(hits.into_iter().map_while(|hit| hit).collect())
    }
}

/// Whether hits come one index after the other, and nothing else is wanted,
/// not even what is left if an index fails.
fn in_order(request: &SearchRequest, moment: Moment<'_>) -> bool {
    (moment.after.is_some() || request.all_or_nothing)
        && request.track_total == TrackTotal::No
        && request.aggs.is_none()
        && matches!(&request.sort[..], [key] if key.field == "_shard_doc" && !key.descending)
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
