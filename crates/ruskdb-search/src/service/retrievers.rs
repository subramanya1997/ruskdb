//! Searching with a retriever that has parts.
//!
//! What finds documents to begin with is a search of its own, and so is each
//! part that scores them once more. Where the lists of several retrievers
//! become one, each of those has such a search. What they come to is a list of
//! documents with scores, and the search that was asked for then runs like any
//! other, with that list in the place of its query. The total and the
//! aggregations are not about the list but about everything the first searches
//! have found.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, TryStreamExt};
use ruskdb_common::{Error, FailedShard, Problem, Result};
use ruskdb_split::SegmentVectors;
use ruskdb_vector::Numbers;
use serde_json::{Value, json};
use tantivy::DocAddress;

use super::everywhere::Everywhere;
use super::failures;
use super::finish::{All, limit_total};
use super::gather::{either, place_of};
use super::{Moment, OpenSplit, Part, SearchService, join_err};
use crate::aggs;
use crate::knn::{Knn, Known, Nearest, VectorReader, Vectors, choose};
use crate::query::mishap::{Abandoned, Mishap};
use crate::request::{
    Action, Diversify, Fusion, Pin, Retriever, SearchRequest, Source, Step, TrackTotal, window,
};
use crate::response::SearchResponse;
use crate::top;
use crate::turn::{self, Pace};

/// Bytes of vectors that are compared with each other.
const MAX_COMPARED: usize = 128 << 20;
/// Numbers that are multiplied to compare them, which takes some seconds.
const MAX_PRODUCTS: usize = 16 << 30;
/// Documents whose vectors are read one after another, where each may take a
/// request to the bucket.
const READ_TOGETHER: usize = 16;
/// The least score of a document that is pinned is just above this, two to the
/// power of 127. Nothing below a pin counts for more.
const BELOW_PINS: f32 = f32::from_bits(0x7f00_0000);
/// Documents that may be pinned, in all indexes together.
const MAX_FOUND: usize = 10_000;
/// Retrievers that search at the same time, of those whose lists are merged.
const TOGETHER: usize = 4;

/// A document and the score it has so far.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    part: usize,
    split: usize,
    doc: DocAddress,
    score: f32,
}

impl Place {
    /// The document it is, whatever its score.
    fn address(&self) -> (usize, usize, DocAddress) {
        (self.part, self.split, self.doc)
    }
}

/// What a search comes to that is a part of another.
#[derive(Default)]
struct Found {
    /// The best first.
    best: Vec<Place>,
    /// The times that were looked at in each index, all if there is nothing
    /// for it.
    within: Vec<Times>,
    total: u64,
    capped: bool,
}

/// From when until when, where either end may be open.
type Times = (Option<i64>, Option<i64>);

/// What a retriever comes to.
struct Outcome {
    /// The best first.
    best: Vec<Place>,
    all: Extent,
    /// The times at which all of it was looked for in each index.
    within: Vec<Times>,
    /// The queries it began with, as they were asked, and the filters of
    /// those that looked for vectors.
    asked: Vec<Value>,
    /// How many documents its searches were to return, at most.
    size: usize,
}

/// All that a retriever finds, of which the best may only be a part.
enum Extent {
    /// There are no more than the best.
    Best,
    /// What any of the queries matches, and documents that are known.
    Matching {
        queries: Vec<Value>,
        known: Vec<Place>,
        /// How many that is, and whether it is only counted so far, if a
        /// search has counted them.
        counted: Option<(u64, bool)>,
    },
}

/// A search with a retriever, as far as it has come.
struct Course<'a> {
    service: &'a SearchService,
    parts: &'a [Part],
    request: &'a SearchRequest,
    moment: Moment<'a>,
    /// The splits of what has been found, by the numbers of the index and the
    /// split.
    open: HashMap<(usize, usize), OpenSplit>,
    /// What was found by those parts that have a name.
    named: Vec<(String, Vec<Place>)>,
    failures: Vec<FailedShard>,
    timed_out: bool,
}

impl SearchService {
    /// Searches with a retriever that has parts.
    pub(super) async fn retrieve(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        retriever: &Retriever,
        aggs: Option<&Arc<aggs::Request>>,
        moment: Moment<'_>,
    ) -> Result<SearchResponse> {
        let wants_total = request.track_total != TrackTotal::No;
        // Only what has been ranked is there at all, if scores decide.
        let least = request.min_score.filter(|least| *least > 0.0);
        let is_narrowed = request.post_filter.is_some() || request.slice.is_some();
        let counts = wants_total && least.is_none() && aggs.is_none() && !is_narrowed;

        let mut course = Course {
            service: self,
            parts,
            request,
            moment: Moment { after: None, ..moment },
            open: HashMap::new(),
            named: Vec::new(),
            failures: Vec::new(),
            timed_out: false,
        };
        let Outcome { best, all, within, asked, size } =
            course.run(retriever, request.size.max(1), counts).await?;
        let all = if least.is_some() { Extent::Best } else { all };
        let only_ranked = matches!(all, Extent::Best);

        let named = std::mem::take(&mut course.named);
        let found_by = any_of(asked);
        let ranked = SearchRequest {
            retriever: None,
            knn: vec![course.known(&best, &within, named)],
            found_by: found_by.clone(),
            nearest: Some(size),
            min_score: least,
            aggs: request.aggs.clone().filter(|_| only_ranked),
            track_total: TrackTotal::Exact,
            // There is little left to do, and it would be a pity not to show
            // what has been found in time.
            timeout: None,
            ..request.clone()
        };
        let mut counted = None;
        let everything = match all {
            Extent::Matching { counted: found @ Some(_), .. } if counts => {
                counted = found;
                None
            }
            Extent::Matching { queries, mut known, .. } if aggs.is_some() || wants_total => {
                let mut query = any_of(queries);
                if aggs.is_some_and(|aggs| aggs.may_score) {
                    // Only what has been ranked has a score.
                    query = query.map(|query| json!({ "bool": { "filter": [query] } }));
                    let ranked: HashSet<_> = best.iter().map(Place::address).collect();
                    known.retain(|place| !ranked.contains(&place.address()));
                    known.iter_mut().for_each(|place| place.score = 0.0);
                    known.extend(&best);
                }
                Some(SearchRequest {
                    // Without a query it is about these, even if there are
                    // none.
                    knn: match query.is_some() && known.is_empty() {
                        true => Vec::new(),
                        false => vec![course.known(&known, &within, Vec::new())],
                    },
                    query,
                    found_by,
                    nearest: Some(size),
                    size: 0,
                    post_filter: request.post_filter.clone(),
                    slice: request.slice.clone(),
                    aggs: request.aggs.clone(),
                    fields: request.fields.clone(),
                    typed_keys: request.typed_keys,
                    track_total: request.track_total,
                    ..course.common()
                })
            }
            _ => None,
        };
        // Boxed, as these are searches within a search.
        let moment = course.moment;
        let about_all = async {
            match &everything {
                Some(all) => Box::pin(self.search_with(parts, all, aggs, moment)).await.map(Some),
                None => Ok(None),
            }
        };
        let ranked_aggs = aggs.filter(|_| only_ranked);
        let ranked = Box::pin(self.search_with(parts, &ranked, ranked_aggs, moment));
        let (mut response, about_all) = futures::try_join!(ranked, about_all)?;
        match about_all {
            Some(all) => {
                response.total = all.total;
                response.total_is_lower_bound = all.total_is_lower_bound;
                response.total_untracked = all.total_untracked;
                response.aggregations = all.aggregations;
                response.timed_out |= all.timed_out;
                response.failures.extend(all.failures);
            }
            None => {
                response.total = counted.map_or(response.total, |(total, _)| total);
                response.total_is_lower_bound = false;
                limit_total(&mut response, request, counted.is_some_and(|(_, capped)| capped));
            }
        }
        response.timed_out |= course.timed_out;
        response.failures.append(&mut course.failures);
        // Each search may have failed for the same index.
        let mut told: Vec<FailedShard> = Vec::new();
        for failure in response.failures.drain(..) {
            if !told.contains(&failure) {
                told.push(failure);
            }
        }
        response.failures = told;
        response.took = moment.started.elapsed();
        Ok(response)
    }
}

/// What any of these queries finds.
fn any_of(mut queries: Vec<Value>) -> Option<Value> {
    match queries.len() {
        0 | 1 => queries.pop(),
        _ => Some(json!({ "bool": { "should": queries } })),
    }
}

/// The best first, and of those as good as each other the first one.
fn sort(places: &mut [Place]) {
    places.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.address().cmp(&b.address())));
}

/// The error of a part that could not do its work because the one before it
/// has failed in every index. What is wrong with the request says so itself.
fn in_child(kind: &str, child: &str, error: Error) -> Error {
    match error {
        Error::Problem(problem) if problem.kind == "search_phase_execution_exception" => {
            let reason =
                format!("[{kind}] search failed - retrievers '[{child}]' returned errors, see [suppressed]");
            Problem::new(problem.status, "status_exception", reason).with_suppressed(vec![*problem]).into()
        }
        other => other,
    }
}

impl<'a> Course<'a> {
    /// Another one that begins in the same place.
    fn beside(&self) -> Self {
        Self { open: HashMap::new(), named: Vec::new(), failures: Vec::new(), timed_out: false, ..*self }
    }

    /// Runs a retriever that is one of several. Boxed, as it may be made of
    /// several itself.
    fn run_apart<'b>(
        mut self,
        retriever: &'b Retriever,
        size: usize,
    ) -> BoxFuture<'b, (Self, Result<Outcome>)>
    where
        'a: 'b,
    {
        async move {
            let outcome = self.run(retriever, size, false).await;
            (self, outcome)
        }
        .boxed()
    }

    /// What a retriever comes to, of which `size` documents are wanted if it
    /// does not say itself how many. If `counts` is set, its search is asked
    /// how many there are in all.
    async fn run(&mut self, retriever: &Retriever, size: usize, counts: bool) -> Result<Outcome> {
        let mut steps = &retriever.steps[..];
        let mut child = retriever.source_kind();
        // Whether a score is needed to be found at all.
        let mut is_scored = false;
        let mut outcome = match &retriever.source {
            Source::Fusion(fusion) => self.fused(fusion).await?,
            Source::Search(base) => {
                let first = steps.first();
                let has_pins = steps.iter().any(|step| matches!(step.action, Action::Pin(_)));
                is_scored = base.min_score.is_some_and(|least| least > 0.0);
                let size = first.map_or(size, |step| step.action.window());
                let counts = counts && !has_pins && !(is_scored && first.is_some());
                let mut search = SearchRequest { size, ..base.as_ref().clone() };
                // Both are one search.
                if let Some(Step { action: Action::Rescore(passes), .. }) = first {
                    search.rescore = passes.clone();
                    steps = &steps[1..];
                }
                let found = self.found(search, counts).await;
                found.map_err(|error| match first {
                    Some(step) => in_child(step.action.kind(), child, error),
                    None => error,
                })?
            }
        };
        let Outcome { best, all, within, .. } = &mut outcome;
        let name = retriever.source_name();
        self.named.extend(name.map(|name| (name.clone(), best.clone())));
        if steps.len() < retriever.steps.len() {
            let Step { name, action } = &retriever.steps[0];
            child = action.kind();
            self.named.extend(name.clone().map(|name| (name, best.clone())));
            if is_scored {
                *all = Extent::Best;
            }
        }
        for Step { name, action } in steps {
            let kind = action.kind();
            let before = std::mem::take(best);
            *best = match action {
                Action::Rescore(passes) => {
                    let again = SearchRequest {
                        knn: vec![self.known(&before, within, Vec::new())],
                        size: window(passes),
                        rescore: passes.clone(),
                        ..self.common()
                    };
                    let again = self.search(self.parts, &again).await;
                    again.map_err(|error| in_child(kind, child, error))?.best
                }
                Action::Diversify(diversify) => self.diversified(diversify, child, before).await?,
                Action::Pin(pin) => {
                    let pinned = self.pinned(pin).await?;
                    // Those may be of any time.
                    within.clear();
                    if let Extent::Matching { known, counted, .. } = all {
                        known.retain(|place| !pinned.iter().any(|pin| pin.address() == place.address()));
                        known.extend(&pinned);
                        *counted = None;
                    }
                    let mut there: HashSet<_> = pinned.iter().map(Place::address).collect();
                    let mut together = pinned;
                    let others = before.into_iter().filter(|place| there.insert(place.address()));
                    together
                        .extend(others.map(|place| Place { score: place.score.min(BELOW_PINS), ..place }));
                    sort(&mut together);
                    together.truncate(pin.window);
                    together
                }
            };
            if is_scored && !matches!(action, Action::Pin(_)) {
                *all = Extent::Best;
            }
            self.named.extend(name.clone().map(|name| (name, best.clone())));
            child = kind;
        }
        Ok(outcome)
    }

    /// What the search of a retriever finds.
    async fn found(&mut self, base: SearchRequest, counts: bool) -> Result<Outcome> {
        let SearchRequest { query, knn, sort, min_score, collapse, rescore, size, .. } = base;
        let mut asked: Vec<Value> = query.iter().cloned().collect();
        let filters = knn.iter().filter(|knn| !knn.filter.is_empty());
        asked.extend(filters.map(|knn| json!({ "bool": { "filter": knn.filter } })));
        let by_vector = !knn.is_empty();
        let search = SearchRequest {
            query,
            knn,
            sort,
            min_score,
            collapse,
            rescore,
            size,
            track_total: if counts && !by_vector { self.request.track_total } else { TrackTotal::No },
            ..self.common()
        };
        let Found { best, within, total, capped } = self.search(self.parts, &search).await?;
        let all = if by_vector {
            let counted = Some((best.len() as u64, false));
            Extent::Matching { queries: Vec::new(), known: best.clone(), counted }
        } else {
            let mut query = asked.first().cloned().unwrap_or_else(|| json!({ "match_all": {} }));
            if let Some(least) = min_score.filter(|least| *least > 0.0) {
                query = json!({ "function_score": { "query": query, "min_score": least } });
            }
            Extent::Matching {
                queries: vec![query],
                known: Vec::new(),
                counted: counts.then_some((total, capped)),
            }
        };
        Ok(Outcome { best, all, within, asked, size })
    }

    /// What several retrievers find, as one list.
    async fn fused(&mut self, fusion: &Fusion) -> Result<Outcome> {
        let mut runs = Vec::new();
        for child in &fusion.children {
            runs.push(self.beside().run_apart(&child.retriever, fusion.window));
        }
        let runs: Vec<(Self, Result<Outcome>)> =
            futures::stream::iter(runs).buffered(TOGETHER).collect().await;
        let mut merged: HashMap<(usize, usize, DocAddress), Place> = HashMap::new();
        let (mut queries, mut known, mut asked) = (Vec::new(), Vec::new(), Vec::new());
        let mut size = fusion.window;
        let mut within: Vec<Option<Times>> = vec![None; self.parts.len()];
        for (child, (course, outcome)) in fusion.children.iter().zip(runs) {
            let mut outcome =
                outcome.map_err(|error| in_child(fusion.kind(), child.retriever.kind(), error))?;
            self.open.extend(course.open);
            self.named.extend(course.named);
            self.failures.extend(course.failures);
            self.timed_out |= course.timed_out;
            asked.append(&mut outcome.asked);
            size = size.max(outcome.size);
            for (part, times) in within.iter_mut().enumerate() {
                let own = outcome.within.get(part).copied().unwrap_or_default();
                *times = Some(times.map_or(own, |times| either(times, own)));
            }
            match outcome.all {
                Extent::Best => known.extend(&outcome.best),
                Extent::Matching { queries: some, known: more, .. } => {
                    queries.extend(some);
                    known.extend(more);
                }
            }
            outcome.best.truncate(fusion.window);
            let scores = outcome.best.iter().map(|place| place.score).collect();
            let shares = fusion.merge.shares(scores, child.normalizer, child.weight);
            for (place, share) in outcome.best.iter().zip(shares) {
                let sum = merged.entry(place.address()).or_insert(Place { score: 0.0, ..*place });
                sum.score = (sum.score + share).clamp(f32::MIN, f32::MAX);
            }
        }
        let mut best: Vec<Place> = merged.into_values().collect();
        if let Some(least) = fusion.least {
            best.retain(|place| place.score >= least);
        }
        sort(&mut best);
        best.truncate(fusion.window);
        let within = within.into_iter().map(Option::unwrap_or_default).collect();
        let all = match fusion.least.is_some_and(|least| least > 0.0) {
            true => Extent::Best,
            false => {
                let mut there = HashSet::new();
                known.retain(|place| there.insert(place.address()));
                let counted = queries.is_empty().then_some((known.len() as u64, false));
                Extent::Matching { queries, known, counted }
            }
        };
        Ok(Outcome { best, all, within, asked, size })
    }

    /// What all searches have in common that this one is made of.
    fn common(&self) -> SearchRequest {
        SearchRequest {
            track_scores: true,
            track_total: TrackTotal::No,
            include_source: false,
            timeout: self.request.timeout,
            all_or_nothing: self.request.all_or_nothing,
            scores_across: self.request.scores_across,
            total_as_int: self.request.total_as_int,
            runtime_mappings: self.request.runtime_mappings.clone(),
            ..SearchRequest::default()
        }
    }

    /// Documents that have been found, as something to search by.
    fn known(&self, best: &[Place], within: &[Times], named: Vec<(String, Vec<Place>)>) -> Knn {
        let mut splits = vec![HashSet::new(); self.parts.len()];
        for place in best {
            splits[place.part].insert(place.split);
        }
        let named = named.into_iter().map(|(name, best)| (name, self.by_part(&best))).collect();
        Knn::of_known(Known { nearest: self.by_part(best), splits, within: within.to_vec(), named })
    }

    fn by_part(&self, best: &[Place]) -> Vec<Arc<Nearest>> {
        let of_part = |part: usize| {
            let own = best.iter().filter(move |place| place.part == part);
            own.filter_map(|place| {
                let open = self.open.get(&(place.part, place.split))?;
                let segment = open.searcher.segment_reader(place.doc.segment_ord).segment_id();
                Some((segment, place.doc.doc_id, place.score))
            })
        };
        (0..self.parts.len()).map(|part| Arc::new(Nearest::of(of_part(part)))).collect()
    }

    /// The best of a search in some of the indexes, without a look at what
    /// they are.
    async fn search(&mut self, parts: &[Part], request: &SearchRequest) -> Result<Found> {
        let service = self.service;
        let request = &*service.comparable(parts, request, self.moment).await?;
        let everywhere = Everywhere::new(parts, request, self.moment);
        let across = (request.weighs_across() && parts.len() > 1).then_some(&everywhere);
        let moment = Moment { everywhere: self.moment.everywhere.or(across), ..self.moment };
        let gathering = Box::pin(service.gather_all(parts, request, None, moment)).await?;
        let All::Gathered(mut gathered, failures) = gathering else { return Ok(Found::default()) };
        self.failures.extend(failures);
        let Some(first) = gathered.first() else { return Ok(Found::default()) };
        let ranking = first.ranking.clone();
        for other in &gathered[1..] {
            ranking.goes_with(&other.ranking).map_err(failures::in_fetch)?;
        }
        let mut found = Found { within: vec![Times::default(); self.parts.len()], ..Found::default() };
        let mut candidates = Vec::new();
        for of_index in &mut gathered {
            // Some may be missing among them.
            let name = of_index.fetcher.index();
            let named = |part: &Part| part.manifest.config.name == name;
            let Some(part) = self.parts.iter().position(named) else { continue };
            found.within[part] = of_index.within;
            found.total += of_index.total;
            found.capped |= of_index.capped;
            self.timed_out |= of_index.timed_out;
            candidates.extend(of_index.candidates.drain(..).map(|candidate| (part, candidate)));
            self.open.extend(of_index.splits.drain().map(|(split, open)| ((part, split), open)));
        }
        let candidates = top::merge(
            &ranking,
            candidates,
            request.size,
            |(_, (_, hit))| hit,
            |(part, hit)| place_of(*part, hit),
        );
        let place = |(part, (split, hit)): (usize, (usize, top::Candidate))| Place {
            part,
            split,
            doc: hit.doc,
            score: hit.score.unwrap_or(0.0),
        };
        found.best = candidates.into_iter().map(place).collect();
        Ok(found)
    }

    /// The documents to put first, each with a score that no query gives.
    async fn pinned(&mut self, Pin { docs, .. }: &Pin) -> Result<Vec<Place>> {
        // A step for each.
        let score = |at: usize| f32::from_bits(BELOW_PINS.to_bits() + 1 + (docs.len() - at) as u32);
        let mut names: Vec<Arc<[(String, bool)]>> = Vec::new();
        if docs.iter().any(|doc| doc.index.is_some()) {
            for part in self.parts {
                names.push(self.service.names_beside(&part.manifest).await?);
            }
        }
        let called = |name: Option<&str>| -> Vec<Part> {
            let Some(name) = name.filter(|name| *name != "_all") else { return self.parts.to_vec() };
            let has_name = |(part, others): &(&Part, &Arc<[(String, bool)]>)| {
                part.manifest.config.name == name || others.iter().any(|(other, _)| other == name)
            };
            self.parts.iter().zip(&names).filter(has_name).map(|(part, _)| part.clone()).collect()
        };
        // Those that are looked for in the same indexes, with these.
        let mut sought: Vec<(Vec<Part>, Vec<Value>)> = Vec::new();
        let mut numbers: HashMap<Option<&str>, usize> = HashMap::new();
        for (at, doc) in docs.iter().enumerate() {
            let only = json!({ "ids": { "values": [doc.id] } });
            let clause = json!({ "constant_score": { "filter": only, "boost": score(at) } });
            let number = match numbers.entry(doc.index.as_deref()) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(new) => {
                    sought.push((called(*new.key()), Vec::new()));
                    *new.insert(sought.len() - 1)
                }
            };
            sought[number].1.push(clause);
        }
        let mut all: Vec<Place> = Vec::new();
        for (parts, clauses) in sought {
            if parts.is_empty() {
                continue;
            }
            let wanted = (clauses.len() * parts.len()).min(MAX_FOUND);
            let search = SearchRequest {
                size: wanted,
                query: Some(json!({ "bool": { "should": clauses } })),
                // As many as there are ids, whatever a page may hold.
                about: true,
                ..self.common()
            };
            all.extend(self.search(&parts, &search).await?.best);
        }
        sort(&mut all);
        // One may have been named with its index and without.
        let mut there = HashSet::new();
        all.retain(|place| there.insert(place.address()));
        Ok(all)
    }

    /// Those of the best that are not much like something better.
    async fn diversified(
        &mut self,
        asked: &Diversify,
        child: &str,
        mut best: Vec<Place>,
    ) -> Result<Vec<Place>> {
        best.truncate(asked.window());
        let query = asked.vector()?;
        let kind = "diversify";
        let (places, vectors) =
            self.vectors(asked, best).await.map_err(|error| in_child(kind, child, error))?;
        if let Some(query) = query.as_ref().filter(|query| !places.is_empty() && query.len() != vectors.dims)
        {
            let reason = format!("vector dimensions differ: {}!={}", vectors.dims, query.len());
            let cause = Problem::bad("illegal_argument_exception", reason);
            let reason =
                format!("[{kind}] search failed - retrievers '[{kind}]' returned errors, see [suppressed]");
            return Err(Problem::bad("status_exception", reason).with_suppressed(vec![cause]).into());
        }
        let deadline = self.request.timeout.map(|timeout| self.moment.started + timeout);
        let mishap = Mishap::with_deadline(deadline);
        let _work = Abandoned(mishap.clone());
        let (lambda, size, watched) = (asked.lambda(), asked.size(), mishap.clone());
        let chosen = self.service.compute(move || {
            turn::may_take_long();
            let mut pace = Pace::new();
            choose(&vectors, query.as_deref(), lambda, size, || {
                pace.step(&watched);
                !watched.is_set()
            })
        });
        let chosen = chosen.await?;
        self.timed_out |= mishap.is_set();
        let mut chosen: Vec<Place> = chosen.into_iter().map(|at| places[at]).collect();
        // They were chosen in another order.
        sort(&mut chosen);
        Ok(chosen)
    }

    /// The vectors that documents have in a field, and the documents, but for
    /// those without one.
    async fn vectors(&self, asked: &Diversify, best: Vec<Place>) -> Result<(Vec<Place>, Vectors)> {
        let mut fields: HashMap<usize, Option<(Arc<str>, usize)>> = HashMap::new();
        for place in &best {
            if let Entry::Vacant(unknown) = fields.entry(place.part) {
                unknown.insert(self.field(asked, &self.parts[place.part]).await?);
            }
        }
        let field = |place: &Place| fields.get(&place.part)?.clone();
        let best: Vec<(Place, Arc<str>, usize)> = best
            .into_iter()
            .filter_map(|place| field(&place).map(|(name, dims)| (place, name, dims)))
            .collect();
        let dims = best.first().map_or(0, |(.., dims)| *dims);
        if let Some((.., other)) = best.iter().find(|(.., other)| *other != dims) {
            return Err(Error::invalid(format!("vector dimensions differ: {dims}!={other}")));
        }
        let numbers = best.len().saturating_mul(dims);
        if numbers > MAX_COMPARED / size_of::<f32>()
            || numbers.saturating_mul(asked.size().min(best.len())) > MAX_PRODUCTS
        {
            return Err(Error::invalid(format!(
                "[diversify] cannot compare [{}] vectors of [{dims}] numbers with each other, use a smaller \
                 [size] or [rank_window_size]",
                best.len()
            )));
        }
        // By where they are, so that those next to each other are read
        // together.
        let mut order: Vec<usize> = (0..best.len()).collect();
        order.sort_unstable_by_key(|at| best[*at].0.address());
        let mut reads = Vec::new();
        for of_split in order.chunk_by(|a, b| {
            let (a, b) = (&best[*a].0, &best[*b].0);
            (a.part, a.split) == (b.part, b.split)
        }) {
            let (place, name, _) = &best[of_split[0]];
            let Some(open) = self.open.get(&(place.part, place.split)) else { continue };
            let together = if open.directory.is_local() { of_split.len() } else { READ_TOGETHER };
            for some in of_split.chunks(together) {
                let docs: Vec<_> = some.iter().map(|at| (*at, best[*at].0.doc)).collect();
                reads.push(read(self.service.clone(), open.clone(), name.clone(), docs));
            }
        }
        let concurrency = self.service.inner.config.split_concurrency.max(1);
        let found: Vec<Vec<(usize, Vec<f32>)>> =
            futures::stream::iter(reads).buffer_unordered(concurrency).try_collect().await?;
        let mut found: Vec<(usize, Vec<f32>)> = found.into_iter().flatten().collect();
        found.sort_unstable_by_key(|(at, _)| *at);
        let mut vectors = Vectors { dims, numbers: Vec::with_capacity(found.len() * dims) };
        let mut places = Vec::with_capacity(found.len());
        for (at, numbers) in found {
            vectors.numbers.extend(numbers);
            places.push(best[at].0);
        }
        Ok((places, vectors))
    }

    /// The field of an index with the vectors to compare, and how many
    /// numbers they have. `None` if there are none.
    async fn field(&self, asked: &Diversify, part: &Part) -> Result<Option<(Arc<str>, usize)>> {
        let ctx = self.service.context(&part.manifest).await?;
        let mapper = ctx.builder.mapper();
        if let Some(field) = mapper.vector(&asked.field) {
            // Bits are taken as numbers of eight each.
            let numbers = |space: ruskdb_vector::Space| match space.element {
                ruskdb_vector::Element::Bit => space.dims / 8,
                _ => space.dims,
            };
            return Ok(field.vector.space().map(|space| (field.name.clone(), numbers(space))));
        }
        let kind = mapper.special(&asked.field).or_else(|| Some(mapper.mapped(&asked.field)?.kind));
        let Some(kind) = kind else { return Ok(None) };
        let reason = format!(
            "Field [{}] of type [{}] does not support [dense_vector] embeddings",
            asked.field,
            kind.name()
        );
        let failed = part.failed(Problem::bad("illegal_argument_exception", reason));
        Err(Problem::of_shards(vec![failed], "query", "all shards failed").into())
    }
}

/// The vectors of documents in one split, with the numbers they came with.
async fn read(
    service: SearchService,
    open: OpenSplit,
    field: Arc<str>,
    docs: Vec<(usize, DocAddress)>,
) -> Result<Vec<(usize, Vec<f32>)>> {
    let is_local = open.directory.is_local();
    let work = move || {
        let mut found = Vec::with_capacity(docs.len());
        for of_segment in docs.chunk_by(|(_, a), (_, b)| a.segment_ord == b.segment_ord) {
            let segment = open.searcher.segment_reader(of_segment[0].1.segment_ord);
            let directory = open.searcher.index().directory();
            let vectors = SegmentVectors::open(directory, &segment.segment_id().uuid_string())?;
            let Some(vectors) = vectors.field(&field) else { continue };
            let mut vectors = VectorReader::new(vectors.clone())?;
            for (at, doc) in of_segment {
                match vectors.of(doc.doc_id)?.map(|vector| vector.numbers) {
                    Some(Numbers::Floats(numbers)) => found.push((*at, numbers)),
                    Some(Numbers::Bytes(numbers)) => {
                        found.push((*at, numbers.into_iter().map(f32::from).collect()));
                    }
                    None => {}
                }
            }
        }
        Ok(found)
    };
    if is_local {
        return service.compute(work).await?;
    }
    let turn = service.remote_turn().await?;
    let found = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        work()
    });
    found.await.map_err(join_err)?
}
