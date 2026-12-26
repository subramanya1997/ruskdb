//! Finding the documents nearest to a vector, and whatever else a query has
//! to know about all of an index, ahead of the search that is about them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, TryStreamExt};
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::SplitMeta;
use serde_json::{Value, json};
use tantivy::index::SegmentId;
use tantivy::query::Query;

use super::failures::Stop;
use super::gather::overlaps;
use super::lookups::{self, Taken};
use super::{Moment, OpenSplit, Part, QueryContext, Scope, SearchService, join_err};
use crate::describe::Described;
use crate::features::{Ask, Tally};
use crate::highlight::HighlightSpec;
use crate::knn::{self, Best, Findings, Found, Given, Knn, Lookup, Nearest, Needs, Place, Sought, Unit};
use crate::limits;
use crate::profile::Effort;
use crate::query::in_time::InTime;
use crate::query::mishap::{Abandoned, Mishap};
use crate::query::wrapper::unwrap_all;
use crate::query::{Built, Clauses, Occasion, calls_stored_scripts, in_filter, narrowed};
use crate::request::{FieldAsked, Rescore, Retriever, SearchRequest};
use crate::response::Hit;
use crate::together::Together;
use crate::turn;

/// Bytes of vectors compared in one turn at a core, or read from the bucket
/// at once.
const UNIT: usize = 32 << 20;
const REMOTE_UNIT: usize = 4 << 20;
/// Units read from the bucket at once for one search.
const REMOTE_UNITS: usize = 8;
/// Documents one search may ask to be found, however many there are.
const MAX_FOUND: usize = 1_000_000;
/// The type of the error if what is to be looked up is not there.
pub(super) const LOOKUP_FAILED: &str = "status_exception";

/// What the `knn` sections of a request have found in one index: documents,
/// also where the vectors are in nested objects.
#[derive(Clone, Default)]
pub(super) struct Sections {
    pub found: Vec<Arc<Nearest>>,
    /// What the filters of each can be built with.
    pub clauses: Vec<Clauses>,
    /// The only splits that have any of it, by number, if nothing else counts
    /// either.
    pub only: Option<HashSet<usize>>,
    /// What searches found that led to this, by their names.
    pub named: Vec<(String, Arc<Nearest>)>,
    /// What each has taken, if that is asked for.
    pub efforts: Vec<(Described, Effort)>,
    pub timed_out: bool,
}

/// A search for the nearest in one index.
pub(super) struct Hunt<'a> {
    pub service: &'a SearchService,
    pub part: &'a Part,
    pub ctx: &'a Arc<QueryContext>,
    /// Knows nothing about `knn` clauses yet.
    pub occasion: &'a Occasion,
    /// How many hits the request wants.
    pub size: usize,
}

/// A segment, and the one of the documents that its objects are in. For
/// documents it is the same.
type Home = (SegmentId, SegmentId);

/// The nearest of an index, and the segments their numbers stand for.
#[derive(Default)]
struct Hits {
    found: Vec<Found>,
    segments: HashMap<(u32, u32), Home>,
    clauses: Clauses,
    effort: Effort,
    timed_out: bool,
}

impl Hits {
    fn home(&self, found: &Found) -> Option<Home> {
        self.segments.get(&(found.split, found.segment)).copied()
    }

    fn nearest(&self) -> Nearest {
        Nearest::of(self.found.iter().filter_map(|found| Some((self.home(found)?.0, found.doc, found.score))))
    }

    /// The documents of some that stand for one each.
    fn documents(&self, found: impl IntoIterator<Item = Found>) -> Nearest {
        let documents = found.into_iter();
        Nearest::of(documents.filter_map(|found| Some((self.home(&found)?.1, found.group, found.score))))
    }
}

/// What a filter comes to: the query, and the times it is about.
struct Filter {
    query: Option<Box<dyn Query>>,
    bounds: (Option<i64>, Option<i64>),
    /// The splits it is run on, once they are open.
    together: Arc<Together>,
    clauses: Clauses,
}

/// Builds what has queries in it, and has no use for the result.
type Trial<'a> = dyn Fn(&Occasion) -> Result<(), Stop> + Sync + 'a;

impl Hunt<'_> {
    /// Finds out what clauses in these queries, and in those that a trial
    /// builds, have to know, and returns what they can be built with. There
    /// may be more such clauses in the filter of each.
    pub async fn known(&self, queries: &[&Value], trial: Option<&Trial<'_>>) -> Result<Occasion, Stop> {
        let mut known = self.findings(&Place::default(), queries).await?;
        if let Some(trial) = trial {
            let (listed, occasion) = self.listing();
            trial(&occasion)?;
            let needed = std::mem::take(&mut *listed.lock());
            self.find_out(needed, &mut known).await?;
        }
        Ok(self.with(known))
    }

    fn with(&self, known: Findings) -> Occasion {
        Occasion { nearest: Clauses::Known(Arc::new(known)), ..self.occasion.clone() }
    }

    /// One with which such clauses are only listed.
    fn listing(&self) -> (Arc<Mutex<Needs>>, Occasion) {
        let listed: Arc<Mutex<Needs>> = Arc::default();
        let nearest = Clauses::Listed(Arc::clone(&listed));
        (listed, Occasion { nearest, ..self.occasion.clone() })
    }

    fn findings<'a>(
        &'a self,
        place: &'a Place,
        queries: &'a [&'a Value],
    ) -> BoxFuture<'a, Result<Findings, Stop>> {
        async move {
            let mut known = Findings { size: self.size, ..Findings::default() };
            for dsl in queries.iter().filter(|dsl| knn::mentions(dsl)) {
                let (listed, occasion) = self.listing();
                self.built(dsl, place, &occasion).await?;
                let needed = std::mem::take(&mut *listed.lock());
                self.find_out(needed, &mut known).await?;
            }
            Ok(known)
        }
        .boxed()
    }

    async fn find_out(&self, needed: Needs, known: &mut Findings) -> Result<(), Stop> {
        for ask in needed.tallies {
            if known.tally(&ask).is_none() {
                let tally = self.tally(&ask).await?;
                known.tallies.push((ask, tally));
            }
        }
        for (knn, place) in needed.nearest {
            if known.nearest(&knn, &place).is_some() {
                continue;
            }
            let wanted = known.wanted(&knn).map_err(Stop::of_query)?;
            let nearest = self.nearest(&knn, &place, wanted).await?.nearest();
            known.found.push((knn, place, Arc::new(nearest)));
        }
        Ok(())
    }

    /// What the index says about tokens.
    async fn tally(&self, ask: &Ask) -> Result<Tally, Stop> {
        let splits = futures::stream::iter(self.part.manifest.splits.iter().cloned());
        let concurrency = self.service.inner.config.split_concurrency.max(1);
        let mut asked = splits.map(|split| self.tally_of(split, ask.clone())).buffer_unordered(concurrency);
        let mut tally = Tally::default();
        while let Some(of_split) = asked.try_next().await? {
            tally.add(&of_split);
        }
        Ok(tally)
    }

    async fn tally_of(&self, split: SplitMeta, ask: Ask) -> Result<Tally> {
        let mishap = &self.occasion.mishap;
        mishap.look_at(Instant::now());
        if mishap.is_set() {
            return Ok(Tally::default());
        }
        let (service, ctx) = (self.service, self.ctx.clone());
        let index = &self.part.manifest.config.name;
        let open = service.reader(index, &split, ctx.builder.mapper(), &AtomicUsize::new(0)).await?;
        if open.directory.is_local() {
            let work = move || Tally::of(open.stats.split(), ctx.builder.mapper(), &ask, None);
            return service.compute(work).await?;
        }
        let turn = service.remote_turn().await?;
        let inner = service.inner.clone();
        let tally = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            Tally::of(open.stats.split(), ctx.builder.mapper(), &ask, Some(&inner.io_pool))
        });
        tally.await.map_err(join_err)?
    }

    async fn built(&self, dsl: &Value, place: &Place, occasion: &Occasion) -> Result<Built, Stop> {
        if !limits::takes_a_while(dsl) {
            return self.ctx.builder.build_filter(dsl, place, occasion).map_err(Stop::of_query);
        }
        // Among themselves they queue; other searches go ahead.
        let _turn = self.service.inner.slow_builds.acquire().await.map_err(Error::internal)?;
        let (ctx, dsl, place, occasion) = (self.ctx.clone(), dsl.clone(), place.clone(), occasion.clone());
        let built = tokio::task::spawn_blocking(move || ctx.builder.build_filter(&dsl, &place, &occasion));
        built.await.map_err(join_err)?.map_err(Stop::of_query)
    }

    /// The documents that count: those that match the filters of a clause
    /// and that an alias lets through.
    async fn filter(&self, knn: &Knn, place: &Place) -> Result<Filter, Stop> {
        let mut query: Option<Box<dyn Query>> = None;
        let mut clauses = Clauses::default();
        let mut both: Vec<Value> = Vec::new();
        // The filter chooses its words among the splits it is run on.
        let together = Arc::<Together>::default();
        for (filters, own) in [
            (&knn.filter[..], true),
            (self.part.filter.as_deref().map_or(&[][..], std::slice::from_ref), false),
        ] {
            if filters.is_empty() {
                continue;
            }
            let dsl = json!({ "bool": { "filter": filters } });
            let occasion = match own {
                true => self.with(self.findings(place, &filters.iter().collect::<Vec<_>>()).await?),
                false => self.occasion.clone(),
            };
            if own {
                clauses = occasion.nearest.clone();
            }
            let occasion = Occasion { together: together.clone(), ..occasion };
            let Built { query: built, .. } =
                self.built(&dsl, place, &occasion).await.map_err(|stop| match stop {
                    Stop::Request(error) if own => Stop::Request(in_filter(error)),
                    stop => stop,
                })?;
            query = Some(match query {
                Some(query) => narrowed(query, built),
                None => built,
            });
            both.push(dsl);
        }
        let bounds = match &self.ctx.config.timestamp_field {
            Some(field) if !both.is_empty() => {
                let both = json!({ "bool": { "filter": both } });
                self.ctx.builder.time_bounds(&both, field, self.occasion.now)
            }
            _ => (None, None),
        };
        Ok(Filter { query, bounds, together, clauses })
    }

    /// The `wanted` documents or objects of the index that are nearest, the
    /// best first.
    async fn nearest(&self, knn: &Knn, place: &Place, wanted: usize) -> Result<Hits, Stop> {
        let Self { service, part, ctx, occasion, .. } = self;
        let mishap = &occasion.mishap;
        let manifest = &part.manifest;
        let started = Instant::now();
        let sought = ctx.builder.of_place(place).map(|builder| builder.sought(knn)).transpose();
        let sought = sought.map_err(Stop::of_query)?.flatten();
        let filter = self.filter(knn, place).await?;
        let wanted = match place.around {
            None => wanted.min(manifest.num_docs() as usize),
            // Nobody has counted these.
            Some(_) => wanted,
        };
        let Some(sought) = sought.filter(|_| wanted > 0) else {
            return Ok(Hits { clauses: filter.clauses, ..Hits::default() });
        };
        if wanted > MAX_FOUND {
            let why = format!("[k] of more than {MAX_FOUND} is not supported yet");
            return Err(Stop::Index(Problem::bad("illegal_argument_exception", why)));
        }
        let chase = Arc::new(Chase {
            service: (*service).clone(),
            index: manifest.config.name.clone(),
            ctx: (*ctx).clone(),
            sought,
            place: place.clone(),
            filter: filter.query.map(|query| InTime::around(query, &occasion.mishap)),
            wanted,
            occasion: (*occasion).clone(),
        });
        let concurrency = service.inner.config.split_concurrency.max(1);
        let mut splits: Vec<(u32, SplitMeta)> = (0..).zip(manifest.splits.iter().cloned()).collect();
        splits.retain(|(_, split)| overlaps(split.time_range, filter.bounds));
        if filter.together.is_needed() {
            let mapper = ctx.builder.mapper();
            let (index, opened) = (&manifest.config.name, AtomicUsize::new(0));
            let opening = splits.iter().map(|(_, split)| service.reader(index, split, mapper, &opened));
            let open: Vec<OpenSplit> = futures::stream::iter(opening.collect::<Vec<_>>())
                .buffered(concurrency)
                .try_collect()
                .await?;
            let is_local = open.iter().all(|open| open.directory.is_local());
            let pool = if is_local { &service.inner.pool } else { &service.inner.io_pool };
            let open = open.iter().map(|open| open.stats.split().clone()).collect();
            service.open_together(&filter.together, open, Vec::new(), pool, mishap).await?;
        }
        let mut effort = Effort { planning: started.elapsed(), ..Effort::default() };
        let started = Instant::now();
        let mut best = Best::new(wanted, place);
        let mut segments = HashMap::new();
        let mut units = Vec::new();
        let mut opened = futures::stream::iter(splits)
            .map(|(number, split)| {
                let chase = chase.clone();
                async move { chase.open(number, &split).await }
            })
            .buffer_unordered(concurrency);
        while let Some(Opened { segments: of_split, found, rest, effort: of_opening }) =
            opened.try_next().await?
        {
            effort.add(of_opening);
            segments.extend(of_split);
            found.into_iter().for_each(|found| best.push(found));
            units.extend(rest);
        }
        mishap.check().map_err(Stop::Index)?;
        let (local, remote): (Vec<_>, Vec<_>) = units.into_iter().partition(|(is_local, _)| *is_local);
        for (units, concurrency) in [(local, concurrency), (remote, REMOTE_UNITS)] {
            let mut compared = futures::stream::iter(units)
                .map(|(is_local, unit)| chase.clone().compare(is_local, unit))
                .buffer_unordered(concurrency);
            while let Some((found, of_unit)) = compared.try_next().await? {
                effort.add(of_unit);
                found.into_iter().for_each(|found| best.push(found));
            }
        }
        let (found, clauses) = (best.into_sorted(), filter.clauses);
        effort.searching = started.elapsed();
        Ok(Hits { found, segments, clauses, effort, timed_out: mishap.is_set() })
    }
}

/// One vector being looked for in one index.
struct Chase {
    service: SearchService,
    index: String,
    ctx: Arc<QueryContext>,
    sought: Sought,
    place: Place,
    filter: Option<Box<dyn Query>>,
    wanted: usize,
    occasion: Occasion,
}

/// What there is to do about a split.
#[derive(Default)]
struct Opened {
    segments: Vec<((u32, u32), Home)>,
    found: Vec<Found>,
    /// What is too much to be done at once, and whether it is on this
    /// machine.
    rest: Vec<(bool, Unit)>,
    effort: Effort,
}

impl Chase {
    fn is_late(&self) -> bool {
        self.occasion.mishap.look_at(Instant::now());
        self.occasion.mishap.is_set()
    }

    /// Finds out what there is to compare in a split, and does it if that is
    /// little.
    async fn open(self: Arc<Self>, number: u32, split: &SplitMeta) -> Result<Opened> {
        if self.is_late() {
            return Ok(Opened::default());
        }
        let mapper = self.ctx.builder.mapper();
        let started = Instant::now();
        let open: OpenSplit = self.service.reader(&self.index, split, mapper, &AtomicUsize::new(0)).await?;
        let mut effort = Effort { opening: started.elapsed(), splits: 1, ..Effort::default() };
        let id = split.id.clone();
        let chase = self.clone();
        let opened = self.service.compute(move || {
            if chase.is_late() {
                return Ok(Opened::default());
            }
            if chase.occasion.mishap.has_scripts() {
                chase.occasion.splits.add(&open.searcher);
                turn::may_take_long();
            }
            let is_local = open.directory.is_local();
            let filter = chase.filter.as_deref();
            let levels = open.stats.levels().filter(|_| chase.place.level.is_some());
            let objects = match (chase.place.level, &levels) {
                (None, _) => None,
                (Some(level), Some(levels)) => match levels.level(level)? {
                    Some(objects) => Some((level, objects)),
                    None => return Ok(Opened::default()),
                },
                (Some(_), None) => return Ok(Opened::default()),
            };
            let searcher = objects.map_or(&open.searcher, |(_, objects)| objects.stats.searcher());
            if let Some(filter) = filter {
                let id = match chase.place.level {
                    Some(level) => format!("{id}/{level}"),
                    None => id,
                };
                chase.service.warm(&open, searcher, &id, filter);
            }
            let size = if is_local { UNIT } else { REMOTE_UNIT };
            let started = Instant::now();
            let place = (levels.as_deref(), &chase.place);
            let units = Unit::divide(number, searcher, place, &chase.sought, filter, size)?;
            effort.choosing = started.elapsed();
            effort.vectors = units.iter().map(Unit::len).sum();
            let mut segments = Vec::new();
            for (at, segment) in (0..).zip(searcher.segment_readers()) {
                let home = match (&levels, objects) {
                    (Some(levels), Some((level, _))) => levels
                        .home(level, at)?
                        .map(|(home, _)| open.searcher.segment_reader(home).segment_id()),
                    _ => Some(segment.segment_id()),
                };
                segments.extend(home.map(|home| ((number, at), (segment.segment_id(), home))));
            }
            if units.iter().map(Unit::size).sum::<usize>() > size {
                let rest = units.into_iter().map(|unit| (is_local, unit)).collect();
                return Ok(Opened { segments, found: Vec::new(), rest, effort });
            }
            let started = Instant::now();
            let mut best = Best::new(chase.wanted, &chase.place);
            for unit in &units {
                effort.compared += unit.compare(&chase.sought, &mut best)?;
            }
            let found = best.into_sorted();
            effort.comparing = started.elapsed();
            Ok(Opened { segments, found, rest: Vec::new(), effort })
        });
        opened.await?
    }

    async fn compare(self: Arc<Self>, is_local: bool, unit: Unit) -> Result<(Vec<Found>, Effort)> {
        let chase = self.clone();
        let work = move || {
            let mut best = Best::new(chase.wanted, &chase.place);
            let (started, mut effort) = (Instant::now(), Effort::default());
            if !chase.is_late() {
                effort.compared = unit.compare(&chase.sought, &mut best)?;
            }
            let found = best.into_sorted();
            effort.comparing = started.elapsed();
            Ok((found, effort))
        };
        if is_local {
            return self.service.compute(work).await?;
        }
        // What has to be read first waits for the bucket, not for a core.
        let turn = self.service.remote_turn().await?;
        let found = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        found.await.map_err(join_err)?
    }
}

impl SearchService {
    /// What the `knn` sections of a request find in each index. The nearest
    /// count that are so in all of them together.
    pub(super) async fn sections(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        Moment { started, now, .. }: Moment<'_>,
    ) -> Result<Vec<Result<Sections, Stop>>> {
        let empty = |part: &Part| match &part.gone {
            Some(gone) => Err(Stop::Index(gone.clone())),
            None => Ok(Sections::default()),
        };
        let mut out: Vec<Result<Sections, Stop>> = parts.iter().map(empty).collect();
        let own = request.knn.iter().flat_map(|knn| &knn.filter);
        let filters = own.chain(parts.iter().filter_map(|part| part.filter.as_deref()));
        let may_call = !request.knn.is_empty() && { filters }.any(calls_stored_scripts);
        let scripts = &self.scripts_if(may_call).await?;
        let deadline = request.timeout.map(|timeout| started + timeout);
        for knn in &request.knn {
            if let Given::Known(known) = &knn.vector {
                let alone = request.query.is_none() && request.knn.len() == 1;
                for (part, out) in out.iter_mut().enumerate() {
                    let Ok(sections) = out else { continue };
                    sections.found.push(known.nearest[part].clone());
                    sections.clauses.push(Clauses::default());
                    sections.only = alone.then(|| known.splits[part].clone());
                    let named = known.named.iter().map(|(name, found)| (name.clone(), found[part].clone()));
                    sections.named.extend(named);
                }
                continue;
            }
            let k = knn.k.unwrap_or(request.size);
            let searches = parts.iter().map(|part| async move {
                if part.gone.is_some() {
                    return Ok(Hits::default());
                }
                let ctx = &self.context_with(&part.manifest, request.runtime_mappings.as_ref()).await?;
                let (scripts, mishap) = (scripts.clone(), Mishap::with_deadline(deadline));
                let _work = Abandoned(mishap.clone());
                let filters = knn.filter.iter().chain(part.filter.as_deref());
                let other_names = self.other_names(&part.manifest, filters).await?;
                let occasion = &Occasion { now, scripts, mishap, other_names, ..Occasion::default() };
                Hunt { service: self, part, ctx, occasion, size: request.nearest_size() }
                    .nearest(knn, &ctx.builder.place_of(&knn.field), k)
                    .await
            });
            let hits: Vec<Option<Hits>> = futures::future::join_all(searches)
                .await
                .into_iter()
                .zip(&mut out)
                .map(|(hits, out)| match (hits, &out) {
                    (Ok(hits), Ok(_)) => Some(hits),
                    (Err(stop), Ok(_)) => {
                        *out = Err(stop);
                        None
                    }
                    _ => None,
                })
                .collect();
            let started = Instant::now();
            let mut all: Vec<(usize, Found)> = Vec::new();
            for (part, hits) in hits.iter().enumerate() {
                all.extend(hits.iter().flat_map(|hits| &hits.found).map(|found| (part, *found)));
            }
            all.sort_by(|(part, a), (other, b)| {
                b.score.total_cmp(&a.score).then(part.cmp(other)).then_with(|| a.order(b))
            });
            all.truncate(k);
            for (part, (hits, out)) in hits.iter().zip(&mut out).enumerate() {
                if let (Some(hits), Ok(sections)) = (hits, out) {
                    let own = all.iter().filter(|(of, _)| *of == part).map(|(_, found)| *found);
                    sections.found.push(Arc::new(hits.documents(own)));
                    sections.clauses.push(hits.clauses.clone());
                    sections.timed_out |= hits.timed_out;
                    if request.profile {
                        let query = Described::of_nearest(&knn.field);
                        sections.efforts.push((query, Effort { keeping: started.elapsed(), ..hits.effort }));
                    }
                }
            }
        }
        Ok(out)
    }

    /// The request with the vectors and terms in place that it wants to be
    /// taken from documents, if there are any such. `scope` is what it searches.
    pub(super) async fn looked_up(
        &self,
        request: &SearchRequest,
        scope: Scope<'_>,
    ) -> Result<Option<SearchRequest>> {
        let taken = &mut Taken::nothing();
        let mut filled = self.sections_looked_up(request, scope, taken).await?;
        if let Some(retriever) = &request.retriever {
            let mut retriever = Retriever::clone(retriever);
            let (searches, passes) = retriever.searches();
            for search in searches {
                if let Some(filled) = self.sections_looked_up(search, scope, taken).await? {
                    *search = filled;
                }
            }
            for dsl in passes.into_iter().filter_map(Rescore::query_mut) {
                self.fill_in(dsl, scope, taken).await?;
            }
            filled.get_or_insert_with(|| request.clone()).retriever = Some(Arc::new(retriever));
        }
        Ok(filled)
    }

    /// The same without a look into a retriever.
    async fn sections_looked_up(
        &self,
        request: &SearchRequest,
        scope: Scope<'_>,
        taken: &mut Taken,
    ) -> Result<Option<SearchRequest>> {
        let asks = |dsl: &Option<Value>| dsl.as_ref().is_some_and(lookups::asks);
        let in_sections = request
            .knn
            .iter()
            .any(|knn| matches!(knn.vector, Given::Lookup(_)) || knn.filter.iter().any(lookups::asks));
        let in_rescore = request.rescore.iter().filter_map(Rescore::query).any(lookups::asks);
        let in_query = asks(&request.query) || asks(&request.post_filter) || asks(&request.aggs);
        let in_highlight = request.highlight.iter().flat_map(HighlightSpec::queries).any(lookups::asks);
        if !in_sections && !in_rescore && !in_query && !in_highlight {
            return Ok(None);
        }
        let mut request = request.clone();
        for knn in &mut request.knn {
            if let Given::Lookup(lookup) = &knn.vector {
                knn.vector = Given::Vector(self.look_up(lookup, taken).await?);
            }
        }
        let filters = request.knn.iter_mut().flat_map(|knn| &mut knn.filter);
        let queries = request.query.iter_mut().chain(&mut request.post_filter).chain(&mut request.aggs);
        let passes = request.rescore.iter_mut().filter_map(Rescore::query_mut);
        let marked = request.highlight.iter_mut().flat_map(HighlightSpec::queries_mut);
        for dsl in filters.chain(queries).chain(passes).chain(marked) {
            self.fill_in(dsl, scope, taken).await?;
        }
        Ok(Some(request))
    }

    /// The same for the body a request was read from.
    pub async fn body_looked_up(&self, body: &Value, scope: Scope<'_>) -> Result<Option<Value>> {
        if !lookups::asks(body) {
            return Ok(None);
        }
        let mut body = body.clone();
        self.fill_in(&mut body, scope, &mut Taken::nothing()).await?;
        Ok(Some(body))
    }

    async fn fill_in(&self, dsl: &mut Value, scope: Scope<'_>, taken: &mut Taken) -> Result<()> {
        unwrap_all(dsl);
        self.fill_terms(dsl, scope.expand, taken).await?;
        self.fill_shapes(dsl, scope.expand, taken).await?;
        self.fill_liked(dsl, scope, taken).await?;
        // One may be in the filter of another.
        while knn::asks_lookup(dsl) {
            for (clause, lookup) in knn::lookups(dsl)? {
                let vector = self.look_up(&lookup, taken).await?;
                clause.remove("query_vector_builder");
                clause.insert("query_vector".into(), vector);
            }
        }
        Ok(())
    }

    /// The request for something that goes through all it finds, page by page
    /// in a [`Snapshot`](super::Snapshot). Every page is of the same: what
    /// has to be looked up is looked up now, and the size of a page may
    /// change.
    pub async fn for_all_pages(&self, request: &SearchRequest, scope: Scope<'_>) -> Result<SearchRequest> {
        let looked_up = self.looked_up(request, scope).await?;
        let mut request = looked_up.unwrap_or_else(|| request.clone());
        request.nearest = Some(request.nearest_size());
        Ok(request)
    }

    /// The vector a document has in a field, whether or not its source has
    /// it. What the search allows of names of indexes is not about this one.
    async fn look_up(&self, lookup: &Lookup, taken: &mut Taken) -> Result<Value> {
        taken.one_more()?;
        let Lookup { index, id, path, .. } = lookup;
        let missing = |what: String| {
            let reason = format!("{what} for lookup query vector builder.");
            Error::from(Problem::new(404, LOOKUP_FAILED, reason))
        };
        // It is one name, though it may stand for several indexes. The first
        // that has the document counts.
        if index.is_empty() {
            let reason = "Invalid index name [], expression cannot be empty";
            return Err(Problem::bad("invalid_index_name_exception", reason).into());
        }
        if index.contains(',') {
            return Err(Error::NotFound(format!("index [{index}]")));
        }
        self.see_latest(index.into(), taken).await?;
        let hit = self.with_column(Lookup::clone(lookup)).await?;
        let hit =
            hit.ok_or_else(|| missing(format!("Document with id [{id}] not found in index [{index}]")))?;
        match hit.fields.get(path).and_then(|values| values.get(0)) {
            None => Err(missing(format!("Field [{path}] not found in document with id [{id}]"))),
            Some(vector @ Value::Array(_)) => Ok(vector.clone()),
            Some(other) => {
                let reason = format!(
                    "Field [{path}] in document with id [{id}] is of unsupported type [{}] for lookup query \
                     vector builder.",
                    java_type(other)
                );
                Err(Problem::bad("illegal_argument_exception", reason).into())
            }
        }
    }

    /// Makes the searches of a request see the latest of these indexes.
    async fn see_latest(&self, scope: Scope<'_>, taken: &mut Taken) -> Result<()> {
        let mut targets = self.resolve(scope).await?;
        targets.retain(|target| taken.up_to_date.insert(target.index.clone()));
        let (metastore, expand) = (&self.inner.metastore, &scope.expand);
        let asked = targets.into_iter().map(|target| async move {
            metastore.manifest_of(&target, expand, Duration::ZERO).await.map(drop)
        });
        futures::stream::iter(asked).buffer_unordered(REMOTE_UNITS).try_collect().await
    }

    /// A document with the values of the field it is looked up for. Boxed, as
    /// this is a search within a search.
    fn with_column(&self, Lookup { index, id, path, .. }: Lookup) -> BoxFuture<'static, Result<Option<Hit>>> {
        let service = self.clone();
        async move {
            let request = SearchRequest {
                size: 1,
                query: Some(json!({ "ids": { "values": [id] } })),
                include_source: false,
                docvalue_fields: vec![FieldAsked { name: path, format: None, include_unmapped: false }],
                ..SearchRequest::default()
            };
            Ok(service.search(&index, &request).await?.hits.into_iter().next())
        }
        .boxed()
    }
}

fn java_type(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "java.lang.Boolean",
        Value::Number(n) if n.is_f64() => "java.lang.Double",
        Value::Number(_) => "java.lang.Long",
        Value::String(_) => "java.lang.String",
        _ => "java.util.Map",
    }
}
