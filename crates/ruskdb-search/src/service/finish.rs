//! Putting together what the indexes of a search have found.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use ruskdb_common::{Error, FailedShard, Kind, Problem, Result, Routing};
use ruskdb_split::SplitNumbers;
use serde_json::{Value, json};

use super::everywhere::Everywhere;
use super::failures::{self, Stop};
use super::gather::{Gathered, Outcome, max_of, place_of};
use super::nearest::Sections;
use super::{Moment, OpenSplit, Part, QueryContext, SearchService, join_err};
use crate::aggs;
use crate::fetch::{Fetcher, Opened};
use crate::profile::Step;
use crate::query::Occasion;
use crate::query::mishap::{Abandoned, Mishap};
use crate::ranking::{PLACE_BITS, Ranking, SortValue, is_fraction};
use crate::request::{NumericType, SearchRequest, TrackTotal};
use crate::response::{Hit, SearchResponse, SearchStats};
use crate::top::{self, Candidate};

/// A hit of the page: the index it is in, its split there, and the rest.
type Placed = (usize, (usize, Candidate));

/// What the indexes have found, and which of them failed. Or the response,
/// if one could give it at once.
pub(super) enum All {
    Done(Box<SearchResponse>),
    Gathered(Vec<Gathered>, Vec<FailedShard>),
}

impl SearchService {
    /// Searches indexes in the state given.
    pub(super) async fn search_in(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        let aggs = request.aggs.as_ref().map(aggs::Request::parse).transpose()?.map(Arc::new);
        let rules = self.aggregation_rules(aggs.as_ref()).await?;
        self.search_with(parts, request, aggs.as_ref(), Moment { rules, ..moment }).await
    }

    /// The same with the aggregations of the request.
    pub(super) async fn search_with(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        aggs: Option<&Arc<aggs::Request>>,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        if let Some(routing) = &request.routing {
            for part in parts {
                Routing::of(&part.manifest.config).check_search(Some(routing))?;
            }
        }
        if let Some(retriever) = &request.retriever {
            // Boxed, as it makes such searches itself.
            return Box::pin(self.retrieve(parts, request, retriever, aggs, moment)).await;
        }
        if parts.len() > 1 && in_order(request, moment) {
            return self.search_in_turn(parts, request, moment).await;
        }
        let request = &*self.comparable(parts, request, moment).await?;
        let everywhere = Everywhere::new(parts, request, moment);
        // A search within another goes by what that goes by.
        let across = (request.weighs_across() && parts.len() > 1).then_some(&everywhere);
        let others = match aggs {
            Some(aggs) if aggs.fills_in && parts.len() > 1 => self.contexts(parts, request).await,
            _ => Vec::new(),
        };
        let moment = Moment { everywhere: moment.everywhere.or(across), others: &others, ..moment };
        let (found, failures) = match self.gather_all(parts, request, aggs, moment).await? {
            All::Done(response) => return Ok(*response),
            All::Gathered(found, failures) => (found, failures),
        };
        let mut response = self.finish(parts, found, request, aggs, moment).await?;
        response.failures.extend(failures);
        response.took = moment.started.elapsed();
        Ok(response)
    }

    /// Has each index search on its own, and tells which could not.
    pub(super) async fn gather_all(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        aggs: Option<&Arc<aggs::Request>>,
        moment: Moment<'_>,
    ) -> Result<All> {
        let single = parts.len() == 1;
        let nearest = self.sections(parts, request, moment).await?;
        let numbered = parts.iter().enumerate().zip(nearest);
        let searches = numbered.map(|(part, nearest)| async move {
            self.gather(part, request, nearest?, aggs, single, moment).await
        });
        let (mut found, mut failures) = (Vec::with_capacity(parts.len()), Vec::new());
        for (outcome, part) in futures::future::join_all(searches).await.into_iter().zip(parts) {
            let late = self.is_too_late(&outcome, request).await?;
            if let Some(response) = sort_out(outcome, part, late, &mut found, &mut failures)? {
                return Ok(All::Done(response));
            }
        }
        self.check_failures(&failures, parts.len(), request).await?;
        Ok(All::Gathered(found, failures))
    }

    /// Whether an index that has run out of time counts as one that failed.
    async fn is_too_late(&self, outcome: &Result<Outcome, Stop>, request: &SearchRequest) -> Result<bool> {
        match outcome {
            Ok(Outcome::Gathered(gathered)) if gathered.timed_out => self.wants_all(request).await,
            _ => Ok(false),
        }
    }

    /// Makes the searches that aggregations need before they can be
    /// finished, in the indexes that `gathered` is from.
    async fn compare(
        &self,
        parts: &[Part],
        gathered: &[Gathered],
        request: &SearchRequest,
        lookups: Vec<aggs::Lookup>,
        moment: Moment<'_>,
    ) -> Result<aggs::Comparison> {
        let mut comparison = aggs::Comparison::default();
        if lookups.is_empty() {
            return Ok(comparison);
        }
        let there: HashSet<&str> = gathered.iter().map(|found| found.fetcher.index()).collect();
        let has_answered = |part: &&Part| there.contains(part.manifest.config.name.as_str());
        let parts = &parts.iter().filter(has_answered).cloned().collect::<Vec<_>>()[..];
        for lookup in lookups {
            let search = SearchRequest {
                size: 0,
                query: lookup.query.clone(),
                runtime_mappings: request.runtime_mappings.clone(),
                timeout: request.timeout,
                all_or_nothing: request.all_or_nothing,
                ..SearchRequest::default()
            };
            let searching =
                self.gather_all(parts, &search, Some(&lookup.request), Moment { after: None, ..moment });
            if let All::Gathered(found, _) = Box::pin(searching).await? {
                comparison.add(&lookup, found.into_iter().map(|found| found.parts).collect())?;
            }
        }
        Ok(comparison)
    }

    /// The request with whole numbers of one index and fractions of another
    /// both sorted by as fractions, so that the last value of a page means the
    /// same to each.
    pub(super) async fn comparable<'a>(
        &self,
        parts: &[Part],
        request: &'a SearchRequest,
        moment: Moment<'_>,
    ) -> Result<Cow<'a, SearchRequest>> {
        let mut request = Cow::Borrowed(request);
        if parts.len() < 2 {
            return Ok(request);
        }
        for at in 0..request.sort.len() {
            let key = &request.sort[at];
            if key.numeric_type.is_some() {
                continue;
            }
            let mut kinds = HashSet::new();
            for ctx in self.contexts(parts, &request).await {
                let kind = match ctx.builder.holding(&key.field).mapper().mapped(&key.field) {
                    Some(field) => Some(field.kind),
                    None => key.unmapped_type.as_deref().and_then(Kind::parse),
                };
                kinds.extend(kind.and_then(is_fraction));
            }
            // An index with fractions may have gone since the last page.
            if !kinds.is_empty()
                && matches!(moment.after.and_then(|after| after.get(at)), Some(SortValue::Double(_)))
            {
                kinds.insert(true);
            }
            if kinds.len() > 1 {
                request.to_mut().sort[at].numeric_type = Some(NumericType::Double);
            }
        }
        Ok(request)
    }

    /// What queries go by in each index. One that cannot be made sense of is
    /// left out: its own search reports it.
    async fn contexts(&self, parts: &[Part], request: &SearchRequest) -> Vec<Arc<QueryContext>> {
        let mut contexts = Vec::with_capacity(parts.len());
        for part in parts.iter().filter(|part| part.gone.is_none()) {
            contexts.extend(self.context_with(&part.manifest, request.runtime_mappings.as_ref()).await);
        }
        contexts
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
        let (mut found, mut failures) = (Vec::new(), Vec::new());
        let enough = request.from + request.size;
        let after = match (moment.after, request.search_after.as_deref()) {
            (Some([SortValue::Long(after)]), _) => *after,
            (_, Some([after])) => after.as_i64().unwrap_or(0),
            _ => 0,
        };
        let first = (after >> PLACE_BITS).max(0) as usize;
        for (number, part) in parts.iter().enumerate() {
            let hits: usize = found.iter().map(|found: &Gathered| found.candidates.len()).sum();
            if number < first || hits >= enough {
                // Nothing is wanted of it, and nobody should think that it
                // is there.
                failures.extend(part.failure());
                continue;
            }
            let outcome =
                self.gather((number, part), request, Sections::default(), None, false, moment).await;
            let late = self.is_too_late(&outcome, request).await?;
            if let Some(response) = sort_out(outcome, part, late, &mut found, &mut failures)? {
                return Ok(*response);
            }
        }
        self.check_failures(&failures, parts.len(), request).await?;
        let mut response = self.finish(parts, found, request, None, moment).await?;
        response.failures = failures;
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
        aggs: Option<&Arc<aggs::Request>>,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        let mut response = SearchResponse {
            indexes: parts.len(),
            terminated_early: request.terminate_after.map(|_| false),
            ..SearchResponse::default()
        };
        let Some(first) = gathered.first() else {
            // The expression named no index: nothing matches.
            limit_total(&mut response, request, false);
            return Ok(response);
        };
        let ranking = first.ranking.clone();
        let collapse = first.collapse.clone();
        for other in &gathered[1..] {
            ranking.goes_with(&other.ranking).map_err(failures::in_fetch)?;
        }
        let mut stats = SearchStats::default();
        let mut capped = false;
        let mut suggested = Vec::new();
        let mut contributed: Vec<Vec<aggs::Partial>> = Vec::new();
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
            if let Some(aggs) = aggs {
                let mut own = std::mem::take(&mut found.parts);
                aggs.stamp_index(&mut own, at as u32);
                contributed.push(own);
            }
            candidates.extend(found.candidates.drain(..).map(|candidate| (at, candidate)));
        }
        if let Some(asked) = request.suggest.as_ref().filter(|_| !suggested.is_empty()) {
            let merged = asked.merge(suggested)?;
            let documents = merged.documents().map(|(index, split, doc, score)| {
                let (keys, rescored) = (Vec::new(), Vec::new());
                (index, (split, Candidate { keys, score: Some(score), doc, group: None, rescored }))
            });
            let documents: Vec<Placed> = documents.collect();
            let hits = self.fetch_page(&gathered, &documents, None, |found| &found.fetcher).await?;
            response.suggest = Some(merged.show(hits, request.typed_keys)?);
        }
        response.stats = stats;
        // Ties break on index, split and document order, so paging is stable.
        let depth = if request.size == 0 { 0 } else { request.from + request.size };
        let candidates =
            top::merge(&ranking, candidates, depth, |(_, (_, hit))| hit, |(at, hit)| place_of(*at, hit));
        let mut page: Vec<Placed> = candidates.into_iter().skip(request.from).collect();

        response.hits = self.fetch_page(&gathered, &page, request.page_bytes, |found| &found.fetcher).await?;
        page.truncate(response.hits.len());
        let failed = failed_since(&gathered, parts);
        if !failed.is_empty() {
            response.failures = failed.iter().map(|(_, failure)| failure.clone()).collect();
            self.check_failures(&response.failures, gathered.len(), request).await?;
            let is_whole = |(at, _): &Placed| !failed.iter().any(|(failed, _)| failed == at);
            let mut each = page.iter().map(is_whole);
            response.hits.retain(|_| each.next().unwrap_or(false));
            page.retain(is_whole);
        }
        self.fill_lookups(&mut response.hits, moment.behind).await?;
        response.last = page.last().map(|(_, (_, hit))| hit.keys.clone());
        let rankings: Vec<&Ranking> = gathered.iter().map(|found| &found.ranking).collect();
        show_sort_values(&rankings, &page, &mut response.hits);
        if request.profile && !request.only_suggests() {
            let node = &self.inner.config.node;
            let of_index = |found: &Gathered| {
                let (profile, fetcher) = (found.profile.as_ref()?, &found.fetcher);
                let mut shard = profile.show(node, fetcher.index(), fetcher.clock.as_ref());
                if let Some(aggs) = &found.aggs {
                    shard["aggregations"] = aggs.measured();
                }
                Some(shard)
            };
            response.profile =
                Some(json!({ "shards": gathered.iter().filter_map(of_index).collect::<Value>() }));
        }
        if let (Some(collapse), Some(asked)) = (&collapse, &request.collapse) {
            for (hit, (_, (_, candidate))) in response.hits.iter_mut().zip(&page) {
                let group = candidate.group.as_ref().map(|group| collapse.show(group)).unwrap_or_default();
                if !group.is_null() {
                    hit.fields.insert(asked.field.clone(), json!([group]));
                }
            }
            if !asked.inner_hits.is_empty() {
                self.fill_groups(parts, request, asked, moment, &mut response.hits).await?;
            }
        }

        if let Some(aggs) = aggs {
            let bound: Vec<Arc<aggs::Bound>> =
                gathered.iter().filter_map(|found| found.aggs.clone()).collect();
            let merged = aggs.merge(contributed).map_err(failures::in_reduction)?;
            let mut comparison =
                self.compare(parts, &gathered, request, aggs.lookups(&merged)?, moment).await?;
            self.load_found(aggs.read_first(&merged)?, &mut comparison.loaded, &gathered).await?;
            let loaded = comparison.loaded.clone();
            let most_buckets = moment.rules.most_buckets;
            let mut answers = match aggs.has_scripts {
                true => self.finish_with_scripts(aggs, merged, bound, comparison, most_buckets).await,
                false => aggs.finish(merged, &bound, &comparison, &Occasion::default(), most_buckets),
            }
            .map_err(failures::in_reduction)?;
            self.fetch_for(&mut answers, loaded, &gathered).await?;
            if let Some((_, failure)) = failed_since(&gathered, parts).into_iter().next() {
                return Err(failures::failed(vec![failure], true));
            }
            let style = aggs::Style { typed: request.typed_keys, total_as_int: request.total_as_int };
            response.aggregations = Some(answers.render(&style));
        }

        limit_total(&mut response, request, capped);
        Ok(response)
    }

    /// Finishes aggregations with scripts, which may take a while.
    async fn finish_with_scripts(
        &self,
        aggs: &Arc<aggs::Request>,
        parts: Vec<aggs::Partial>,
        bound: Vec<Arc<aggs::Bound>>,
        comparison: aggs::Comparison,
        most_buckets: usize,
    ) -> Result<aggs::Answers> {
        let mishap = Mishap::with_deadline(Some(aggs::deadline()));
        let _work = Abandoned(mishap.clone());
        let scripts = self.scripts_if(aggs.calls_scripts).await?;
        let (aggs, occasion) = (aggs.clone(), Occasion { scripts, mishap, ..Occasion::default() });
        self.compute(move || aggs.finish(parts, &bound, &comparison, &occasion, most_buckets)).await?
    }

    /// Loads the hits of the final page only, each with the mapping of its
    /// own index. Once their sources have `most` bytes the rest is left out.
    async fn fetch_page(
        &self,
        gathered: &[Gathered],
        page: &[Placed],
        most: Option<usize>,
        fetcher: impl Fn(&Gathered) -> &Arc<Fetcher>,
    ) -> Result<Vec<Hit>> {
        if page.is_empty() {
            return Ok(Vec::new());
        }
        let room = Room { most: most.unwrap_or(usize::MAX), used: AtomicUsize::new(0) };
        let targets = page.iter().map(|(at, (split, hit))| {
            let found = &gathered[*at];
            let fetcher = fetcher(found).clone();
            let place = (*at, *split);
            async move {
                let open = found.splits[split].clone();
                self.number_scripts(fetcher.ctx(), &found.work.0, &open).await?;
                // Read once for each split, and kept.
                let numbers = match fetcher.needs_numbers() {
                    true => {
                        let started = Instant::now();
                        let numbers = self.numbers(fetcher.index(), &open).await?;
                        if let Some(clock) = &fetcher.clock {
                            clock.add(Step::Numbers, started.elapsed(), 1);
                            clock.add(Step::Whole, started.elapsed(), 0);
                        }
                        Some(numbers)
                    }
                    false => None,
                };
                Ok::<_, Error>(Target { place, fetcher, open, numbers, hit: hit.clone() })
            }
        });
        let targets = futures::future::try_join_all(targets).await?;
        let accounts = targets.iter().any(|target| target.fetcher.accounts());
        if targets.iter().all(|target| target.open.directory.is_local()) {
            // Everything is in local memory: one hop, no waiting on anything.
            let pool = self.inner.pool.clone();
            let load = move || {
                let mut opened = Opened::default();
                let mut hits = Vec::with_capacity(targets.len());
                for (at, target) in targets.iter().enumerate() {
                    match room.load(target, at == 0, &mut opened)? {
                        Some(hit) => hits.push(hit),
                        None => break,
                    }
                }
                if accounts { account(&targets, hits, &pool) } else { Ok(hits) }
            };
            return self.compute(load).await?;
        }
        // Each load is an independent read from the split, so on a cold cache
        // they wait on the bucket concurrently instead of one after another,
        // as many as may. Of a larger page, documents near each other share a
        // task. They finish in any order, and a page has no gaps: it ends at
        // the first that found no room, even if later ones did. After a very
        // large source that may leave a single hit, which is enough to go on
        // from.
        let mut order: Vec<usize> = (0..targets.len()).collect();
        order.sort_unstable_by_key(|at| (targets[*at].place, targets[*at].hit.doc));
        let share = targets.len().div_ceil(self.inner.config.max_remote_fetches.max(1));
        let (targets, room) = (Arc::new(targets), Arc::new(room));
        let fetches = order.chunks(share).map(|some| {
            let (targets, room, some) = (targets.clone(), room.clone(), some.to_vec());
            async move {
                let turn = self.remote_turn().await?;
                tokio::task::spawn_blocking(move || {
                    let _turn = turn;
                    let mut opened = Opened::default();
                    let load = |at: usize| Ok((at, room.load(&targets[at], at == 0, &mut opened)?));
                    some.into_iter().map(load).collect::<Result<Vec<_>>>()
                })
                .await
                .map_err(join_err)?
            }
        });
        let hits = futures::future::try_join_all(fetches).await?;
        let mut hits: Vec<_> = hits.into_iter().flatten().collect();
        hits.sort_unstable_by_key(|(at, _)| *at);
        let hits = hits.into_iter().map_while(|(_, hit)| hit).collect();
        if !accounts {
            return Ok(hits);
        }
        let pool = self.inner.pool.clone();
        self.compute(move || account(&targets, hits, &pool)).await?
    }

    /// Loads the documents that are part of aggregations, but for those that
    /// are `loaded`.
    async fn fetch_for(
        &self,
        answers: &mut aggs::Answers,
        mut loaded: aggs::Loaded,
        gathered: &[Gathered],
    ) -> Result<()> {
        // By aggregation, as that decides how documents are shown.
        let mut wanted: BTreeMap<usize, Vec<aggs::Found>> = BTreeMap::new();
        answers.each_hits(&mut |hits| {
            let missing = hits.list.iter().filter(|(_, hit)| hit.is_none());
            wanted.entry(hits.number).or_default().extend(missing.map(|(found, _)| found.clone()));
        });
        self.load_found(wanted, &mut loaded, gathered).await?;
        let mut shown = 0;
        answers.each_hits(&mut |hits| {
            for (found, hit) in &mut hits.list {
                let Some((json, size)) = loaded.hits.get(&(hits.number, found.address)) else { continue };
                shown += size;
                *hit = Some(json.clone());
            }
        });
        match shown > MAX_AGGREGATED_BYTES {
            true => Err(too_many(format!("[{shown}] bytes of documents"))),
            false => Ok(()),
        }
    }

    /// Loads documents for aggregations, each one once, whatever number of
    /// buckets it is in.
    async fn load_found(
        &self,
        wanted: BTreeMap<usize, Vec<aggs::Found>>,
        loaded: &mut aggs::Loaded,
        gathered: &[Gathered],
    ) -> Result<()> {
        let count: usize = wanted.values().map(Vec::len).sum();
        if count > MAX_AGGREGATED_HITS {
            return Err(too_many(format!("[{count}] documents")));
        }
        for (number, mut wanted) in wanted.into_iter().filter(|(_, wanted)| !wanted.is_empty()) {
            wanted.sort_unstable_by_key(|found| found.address);
            wanted.dedup_by_key(|found| found.address);
            let rankings: Vec<&Ranking> =
                gathered.iter().filter_map(|found| found.aggs.as_ref()?.ranking(number)).collect();
            for pair in rankings.windows(2) {
                pair[0].goes_with(pair[1]).map_err(failures::in_fetch)?;
            }
            for some in wanted.chunks(HITS_AT_ONCE) {
                let page: Vec<Placed> = some.iter().map(|found| found.candidate()).collect();
                let most = Some(MAX_AGGREGATED_BYTES.saturating_sub(loaded.held));
                let mut hits =
                    self.fetch_page(gathered, &page, most, |found| &found.sections[&number]).await?;
                if hits.len() < page.len() {
                    return Err(too_many(format!("more than [{MAX_AGGREGATED_BYTES}] bytes of documents")));
                }
                show_sort_values(&rankings, &page, &mut hits);
                for (found, hit) in some.iter().zip(hits) {
                    let size = hit.source.as_ref().map_or(0, |source| source.get().len());
                    loaded.held += size;
                    let json = Arc::new(aggs::hit_json(&hit)?);
                    loaded.hits.insert((number, found.address), (json, size));
                }
            }
        }
        Ok(())
    }
}

/// Puts what came out of searching an index with what was found, or with the
/// failures, also if it came too `late`. Returns the answer if that is it
/// already.
fn sort_out(
    outcome: Result<Outcome, Stop>,
    part: &Part,
    late: bool,
    found: &mut Vec<Gathered>,
    failures: &mut Vec<FailedShard>,
) -> Result<Option<Box<SearchResponse>>> {
    match outcome {
        Ok(Outcome::Done(response)) => return Ok(Some(response)),
        Ok(Outcome::Gathered(gathered)) => {
            if late {
                let late = Problem::new(429, "search_timeout_exception", "Time exceeded");
                failures.push(part.failed(late));
            }
            found.push(*gathered);
        }
        Err(Stop::Request(error)) => return Err(error),
        Err(Stop::Index(problem)) => failures.push(part.failed(problem)),
    }
    Ok(None)
}

/// Documents the aggregations of one search may return, and the size of
/// their sources together.
const MAX_AGGREGATED_HITS: usize = 100_000;
const MAX_AGGREGATED_BYTES: usize = 128 << 20;

/// Documents of aggregations that are loaded at the same time.
const HITS_AT_ONCE: usize = 1000;

fn too_many(what: String) -> Error {
    let reason = format!("the aggregations would return {what}, which is more than is allowed");
    Problem::bad("illegal_argument_exception", reason).into()
}

/// Those of the indexes, by number, in which something has gone wrong while
/// documents were fetched.
fn failed_since(gathered: &[Gathered], parts: &[Part]) -> Vec<(usize, FailedShard)> {
    let failed = gathered.iter().enumerate().filter_map(|(at, found)| {
        let problem = found.work.0.check().err()?;
        let index = found.fetcher.index();
        let part = parts.iter().find(|part| part.manifest.config.name == index);
        let uuid = part.map(|part| part.manifest.uuid.as_str()).unwrap_or_default();
        Some((at, FailedShard::new(problem, index, uuid)))
    });
    failed.collect()
}

/// Whether hits come one index after the other, and nothing else is wanted,
/// not even what is left if an index fails.
fn in_order(request: &SearchRequest, moment: Moment<'_>) -> bool {
    (moment.after.is_some() || request.all_or_nothing == Some(true))
        && request.track_total == TrackTotal::No
        && request.aggs.is_none()
        && request.suggest.is_none()
        // What sections find is found in all indexes together.
        && request.knn.is_empty()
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
fn account(targets: &[Target], mut hits: Vec<Hit>, pool: &rayon::ThreadPool) -> Result<Vec<Hit>> {
    let mut each: Vec<(&Target, &mut Hit)> = targets.iter().zip(&mut hits).collect();
    each.sort_by_key(|(target, _)| (target.place, target.hit.doc));
    for of_split in each.chunk_by_mut(|(a, _), (b, _)| a.place == b.place) {
        let first = of_split[0].0;
        let mut of_split: Vec<_> =
            of_split.iter_mut().map(|(target, hit)| (&target.hit, &mut **hit)).collect();
        first.fetcher.account(&first.open.stats, first.numbers.as_deref(), &mut of_split, pool)?;
    }
    Ok(hits)
}

/// Fills in what the hits were ranked by.
fn show_sort_values(rankings: &[&Ranking], page: &[Placed], hits: &mut [Hit]) {
    for (hit, (at, (_, candidate))) in hits.iter_mut().zip(page) {
        let keys = rankings[*at].keys.iter().zip(&candidate.keys);
        hit.sort = keys.map(|(key, value)| key.show(value)).collect();
    }
}
