//! Searching the splits of one index.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::SplitMeta;
use ruskdb_script::Asked;
use ruskdb_split::DocMapper;
use serde_json::{Value, json};
use tantivy::query::Query;
use tantivy::{DocAddress, Searcher};

use super::everywhere::Everywhere;
use super::failures::Stop;
use super::finish::limit_total;
use super::nearest::{Hunt, Sections};
use super::vocabulary::TermsFromDictionary;
use super::{Moment, OpenSplit, Part, QueryContext, SearchService, join_err};
use crate::aggs;
use crate::describe::describe;
use crate::fetch::Fetcher;
use crate::highlight::HighlightSpec;
use crate::knn::{self, NearestQuery, RankedQuery};
use crate::leaf::{self, CountPlan, Known, LeafRequest, LeafResponse, Limits, Separate};
use crate::nested::inner::Shown;
use crate::nested::query::NestedQuery;
use crate::profile::{Profile, Times};
use crate::query::guarded::union;
use crate::query::mishap::{Abandoned, Mishap};
use crate::query::telling::Boosted;
use crate::query::{
    Built, Occasion, boosted, calls_stored_scripts, everything_scored, has_fleeting_fields, narrowed,
    shown_twice,
};
use crate::ranking::{Absent, By, Held, Key, Ranking, SortValue};
use crate::request::{Rescore, SearchRequest, Slice, TrackTotal};
use crate::rescore::{self, Pass, Scoring};
use crate::response::{SearchResponse, SearchStats};
use crate::restrict::{IdHashes, Share, ShareBy};
use crate::suggesters::Suggested;
use crate::together::{Split, Together};
use crate::top::{self, Candidate};
use crate::turn;

/// Hits a page may reach down to, unless the index says otherwise.
const MAX_RESULT_WINDOW: u64 = 10_000;

/// Slices of a scroll, unless the index says otherwise.
const MAX_SLICES: u64 = 1024;

/// What one index contributes to a search before hits are fetched.
pub(super) struct Gathered {
    /// Ends what is still running when nobody waits for it any more.
    pub work: Abandoned,
    pub fetcher: Arc<Fetcher>,
    pub ranking: Ranking,
    pub collapse: Option<Key>,
    pub aggs: Option<Arc<aggs::Bound>>,
    /// What loads the documents that aggregations return, by number of the
    /// aggregation.
    pub sections: HashMap<usize, Arc<Fetcher>>,
    /// Its best candidates, the best first, with the split they are in.
    pub candidates: Vec<(usize, Candidate)>,
    pub splits: HashMap<usize, OpenSplit>,
    /// The times it has looked at.
    pub within: (Option<i64>, Option<i64>),
    /// What its splits contribute to the aggregations.
    pub parts: Vec<aggs::Partial>,
    pub total: u64,
    pub capped: bool,
    pub max_score: Option<f32>,
    pub cut_short: bool,
    pub suggested: Option<Suggested>,
    /// What it spent its time on, if the request wants to know.
    pub profile: Option<Profile>,
    pub timed_out: bool,
    pub stats: SearchStats,
}

pub(super) enum Outcome {
    /// Answered without searching; only for a single index.
    Done(Box<SearchResponse>),
    Gathered(Box<Gathered>),
}

fn illegal(reason: String) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// What a request multiplies the scores of an index with.
fn boost_of(request: &SearchRequest, index: &str) -> Option<f32> {
    request.indices_boost.iter().find(|(name, _)| name == index).map(|(_, boost)| *boost)
}

/// Refuses pages that would keep too much in memory.
fn check_windows(ctx: &QueryContext, request: &SearchRequest) -> Result<(), Problem> {
    let limit = ctx.number_setting("max_result_window", MAX_RESULT_WINDOW);
    let window = (request.from + request.size) as u64;
    let bounded = request.page_bytes.is_some() && request.scroll.is_none();
    if window > limit && !bounded {
        return Err(illegal(match request.scroll.is_some() {
            true => format!(
                "Batch size is too large, size must be less than or equal to: [{limit}] but was [{window}]. The \
                 limit is the [index.max_result_window] index level setting."
            ),
            false => format!(
                "Result window is too large, from + size must be less than or equal to: [{limit}] but was \
                 [{window}]. See the scroll api for a more efficient way to request large data sets. This limit \
                 can be set by changing the [index.max_result_window] index level setting."
            ),
        }));
    }
    if let (Some(slice), Some(_)) = (&request.slice, &request.scroll) {
        let limit = ctx.number_setting("max_slices_per_scroll", MAX_SLICES);
        if u64::from(slice.max) > limit {
            return Err(illegal(format!(
                "The number of slices [{}] is too large. It must be less than [{limit}]. This limit can be set by \
                 changing the [index.max_slices_per_scroll] index level setting.",
                slice.max
            )));
        }
    }
    let limit = ctx.number_setting("max_rescore_window", limit);
    match request.rescore.iter().find(|pass| pass.window as u64 > limit) {
        Some(pass) => Err(illegal(format!(
            "Rescore window [{}] is too large. It must be less than [{limit}]. This limit can be set by changing \
             the [index.max_rescore_window] index level setting.",
            pass.window
        ))),
        None => Ok(()),
    }
}

/// The part of all places in an index that belongs to a slice.
fn places(slice: &Slice, all: u64) -> Range<u64> {
    let at = |n: u32| (u128::from(all) * u128::from(n) / u128::from(slice.max)) as u64;
    at(slice.id)..at(slice.id + 1)
}

/// The share of a slice by a field. Without one, or by the place in the order
/// of writes, slices are of places, which go together only if they are of the
/// same state of the index.
fn share(slice: &Slice, mapper: &DocMapper, hashes: &IdHashes) -> Result<Option<Share>, Problem> {
    let share = |by| Share { by, id: slice.id, max: slice.max };
    let field = match slice.field.as_deref() {
        None | Some("_seq_no") => return Ok(None),
        Some("_id") => return Ok(Some(share(ShareBy::Id(hashes.clone())))),
        Some(field) => field,
    };
    match mapper.holder(field).map(|(field, _)| field) {
        None => Err(illegal(format!("field {field} not found"))),
        Some(mapped)
            if mapped.fast && mapped.runtime.is_none() && Held::of(mapped).is_some_and(Held::is_number) =>
        {
            Ok(Some(share(ShareBy::Column(mapped.name.clone()))))
        }
        Some(_) => Err(illegal(format!("cannot load numeric doc values on {field}"))),
    }
}

/// The first and last value a split may have in its timestamp column.
fn span(split: &SplitMeta, held: Held) -> Option<(i64, i64)> {
    let (min, max) = split.time_range?;
    Some(match held {
        Held::Nanos => (min.saturating_mul(1000), max.saturating_mul(1000).saturating_add(999)),
        _ => (min.div_euclid(1000), max.div_euclid(1000)),
    })
}

/// The queries of a request, made for one index.
struct Queries {
    query: Box<dyn Query>,
    post_filter: Option<Box<dyn Query>>,
    passes: Vec<Pass>,
    named: Vec<(String, Box<dyn Query>)>,
    shown: Vec<Shown>,
    nested: Vec<NestedQuery>,
}

impl Queries {
    /// The parts of a request they are made of.
    fn sources(request: &SearchRequest) -> impl Iterator<Item = &Value> {
        let rescoring = request.rescore.iter().filter_map(Rescore::query);
        request.query.iter().chain(&request.post_filter).chain(rescoring).chain(request.told_by())
    }

    /// All parts of a request that have queries in them, also those that
    /// have no say in what is found.
    fn all_sources(request: &SearchRequest) -> impl Iterator<Item = &Value> {
        let marking = request.highlight.iter().flat_map(HighlightSpec::queries);
        let marked = request.found_by.iter().filter(|_| request.highlight.is_some());
        Self::sources(request).chain(&request.aggs).chain(marking).chain(marked)
    }

    fn build(
        ctx: &QueryContext,
        request: &SearchRequest,
        nearest: &Sections,
        occasion: &Occasion,
    ) -> Result<Self> {
        let build = |dsl: &Value| ctx.builder.build_on(dsl, occasion);
        let asked = request.query.as_ref().map(build).transpose()?;
        let Built { query, mut named, mut shown, mut nested } = match request.knn.is_empty() {
            true => asked.unwrap_or_else(Built::everything),
            false => {
                let by = request.told_by().map(build).transpose()?;
                joined(ctx, asked, request, nearest, by, occasion)?
            }
        };
        let post_filter = request.post_filter.as_ref().map(build).transpose()?;
        if let Some(built) = &post_filter {
            let is_known = |new: &&Shown| shown.iter().any(|known| known.name == new.name);
            if let Some(twice) = built.shown.iter().find(is_known) {
                return Err(shown_twice(&twice.name));
            }
        }
        let post_filter = post_filter.map(|built| {
            named.extend(built.named);
            shown.extend(built.shown);
            nested.extend(built.nested);
            built.query
        });
        let passes = rescore::passes(&request.rescore, &ctx.builder, occasion, &mut named)?;
        Ok(Self { query, post_filter, passes, named, shown, nested })
    }
}

/// What a request comes to in one index.
struct Plan {
    query: Box<dyn Query>,
    hits_query: Option<Box<dyn Query>>,
    ranking: Ranking,
    collapse: Option<Key>,
    passes: Arc<Vec<Pass>>,
    /// The clauses that have a name, in all of the queries.
    named: Vec<(String, Box<dyn Query>)>,
    /// Those that want to have nested objects shown.
    shown: Vec<Shown>,
    /// All that are about nested objects.
    nested: Vec<NestedQuery>,
}

/// A search that finds only what an alias lets through. Scores stay the
/// same.
pub(super) fn filtered(request: &SearchRequest, filter: &Value) -> SearchRequest {
    if request.query.is_none() && !request.knn.is_empty() {
        // What its sections find has been let through already.
        return request.clone();
    }
    let query = request.query.clone().unwrap_or_else(|| json!({ "match_all": {} }));
    let query = json!({ "bool": { "must": [query], "filter": [filter] } });
    SearchRequest { query: Some(query), ..request.clone() }
}

/// What the query of a request finds, if it has one, and what its `knn`
/// sections have found, each with the sum of its scores. `by` is what others
/// have found that by.
fn joined(
    ctx: &QueryContext,
    asked: Option<Built>,
    request: &SearchRequest,
    nearest: &Sections,
    by: Option<Built>,
    occasion: &Occasion,
) -> Result<Built> {
    let mut any: Vec<Box<dyn Query>> = Vec::new();
    let (mut named, mut shown, mut nested): (_, Vec<Shown>, Vec<_>) = Default::default();
    if let Some(asked) = asked {
        any.push(everything_scored(asked.query));
        (named, shown, nested) = (asked.named, asked.shown, asked.nested);
    }
    let mut by = by.map(|by| {
        shown.extend(by.shown);
        nested.extend(by.nested);
        by.query
    });
    by = by.filter(|_| request.explain);
    for ((knn, found), clauses) in request.knn.iter().zip(&nearest.found).zip(&nearest.clauses) {
        if let Some(objects) = ctx.builder.shown_by(knn, clauses, occasion)? {
            if shown.iter().any(|known| known.name == objects.name) {
                return Err(shown_twice(&objects.name));
            }
            shown.push(objects);
        }
        let found = NearestQuery(found.clone());
        let query: Box<dyn Query> = match by.take() {
            Some(by) => Box::new(RankedQuery { ranked: found, by }),
            None => boosted(Box::new(found), knn.boost),
        };
        // It is nested objects that match where these have the vectors.
        let name = knn.name.clone().filter(|_| ctx.builder.place_of(&knn.field).level.is_none());
        named.extend(name.map(|name| (name, query.box_clone())));
        any.push(query);
    }
    let found = nearest.named.iter().map(|(name, found)| (name.clone(), NearestQuery(found.clone())));
    named.extend(found.map(|(name, found)| (name, Box::new(found) as Box<dyn Query>)));
    Ok(Built { query: union(any), named, shown, nested })
}

/// Where aggregations are made ready.
struct Around<'a> {
    ctx: &'a Arc<QueryContext>,
    number: usize,
    /// What an alias lets through.
    filter: Option<&'a Value>,
    others: &'a [Arc<QueryContext>],
}

impl Around<'_> {
    fn bind(
        &self,
        aggs: &Arc<aggs::Request>,
        occasion: &Occasion,
        meters: Option<&Arc<aggs::Meters>>,
        only_index: bool,
    ) -> Result<aggs::Bound> {
        let &Self { ctx, number, filter, others } = self;
        let (index, root, needs) = (ctx.config.name.as_str(), ctx, &Default::default());
        let number = number as u64;
        let binding = aggs::Binding { index, number, root, ctx, filter, occasion, meters, needs, others };
        aggs.bind(&binding, only_index)
    }
}

/// What a search is made ready from, in one index.
#[derive(Clone, Copy)]
struct Job<'a> {
    ctx: &'a Arc<QueryContext>,
    /// Which of the indexes it is.
    number: usize,
    /// As it was sent, and the same with what an alias lets through.
    asked: &'a SearchRequest,
    request: &'a SearchRequest,
    filter: Option<&'a Value>,
    aggs: Option<&'a Arc<aggs::Request>>,
    after: Option<&'a [SortValue]>,
    only_index: bool,
    /// What its `knn` sections have found.
    nearest: &'a Sections,
    occasion: &'a Occasion,
    /// The same for aggregations.
    beside: &'a Occasion,
    others: &'a [Arc<QueryContext>],
}

/// All that depends on a mapping and not yet on a split.
struct Prepared {
    plan: Plan,
    fetcher: Arc<Fetcher>,
    /// For the documents that are part of aggregations.
    sections: HashMap<usize, Arc<Fetcher>>,
    aggs: Option<Arc<aggs::Bound>>,
}

impl Job<'_> {
    /// Whether to do it aside, as it may take longer than anything should
    /// that others wait for.
    fn takes_a_while(&self) -> bool {
        self.request.scripts().next().is_some()
            || Queries::all_sources(self.request).any(crate::limits::takes_a_while)
    }

    /// Checks a request against the mapping, before touching a split: a bad
    /// request fails the same way on an empty index as on a full one.
    fn prepare(self) -> Result<Prepared, Stop> {
        let Job { ctx, asked, occasion, .. } = self;
        let mut plan = self.plan()?;
        let index = ctx.config.name.as_str();
        let scoring = |passes| Scoring { query: plan.query.box_clone(), passes };
        let explain = asked.explain.then(|| scoring(plan.passes.clone()));
        let bound = match self.aggs {
            Some(aggs) => {
                let meters = self.request.profile.then(|| aggs.meters());
                let around = Around { ctx, number: self.number, filter: self.filter, others: self.others };
                Some(Arc::new(around.bind(aggs, self.beside, meters.as_ref(), self.only_index)?))
            }
            None => None,
        };
        let mut sections = HashMap::new();
        for (number, section) in self.aggs.into_iter().flat_map(|aggs| aggs.sections()) {
            // `fields` is the one option that these take over from the search.
            let fields = if section.fields.is_empty() { &asked.fields } else { &section.fields };
            let section = SearchRequest {
                query: asked.query.clone(),
                found_by: asked.found_by.clone(),
                knn: asked.knn.clone(),
                named_scores: asked.named_scores,
                fields: fields.clone(),
                ..section.clone()
            };
            if let Some(level) = bound.as_ref().and_then(|bound| bound.level(number)) {
                let queries = asked.query.iter().chain(&asked.post_filter);
                let named = queries.flat_map(|dsl| ctx.builder.names_among(level, dsl, occasion)).collect();
                let fetcher = Fetcher::of_objects_alone(ctx, level, index, &section, named, occasion)?;
                sections.insert(number, Arc::new(fetcher));
                continue;
            }
            let named = plan.named.iter().map(|(name, query)| (name.clone(), query.box_clone())).collect();
            let explain = section.explain.then(|| scoring(Arc::default()));
            let fetcher = Fetcher::new(ctx, index, &section, explain, named, Vec::new(), occasion)?;
            sections.insert(number, Arc::new(fetcher));
        }
        // What an alias hides is no reason to highlight anything.
        let (named, shown) = (std::mem::take(&mut plan.named), std::mem::take(&mut plan.shown));
        let fetcher = Arc::new(Fetcher::new(ctx, index, asked, explain, named, shown, occasion)?);
        Ok(Prepared { plan, fetcher, sections, aggs: bound })
    }

    fn plan(self) -> Result<Plan, Stop> {
        let Job { ctx, number, request, .. } = self;
        let index = ctx.config.name.as_str();
        let queries = Queries::build(ctx, request, self.nearest, self.occasion);
        let Queries { mut query, post_filter, passes, named, shown, nested } =
            queries.map_err(Stop::of_query)?;
        if let Some(boost) = boost_of(request, index) {
            query = Boosted::boxed(query, boost);
        }
        let hits_query = post_filter.map(|filter| narrowed(query.box_clone(), filter));
        // Documents asked for by id are as many as there are ids.
        if !request.about || request.page_bytes.is_some() {
            check_windows(ctx, request).map_err(Stop::Index)?;
        }
        let mapper = ctx.builder.mapper();
        let after = request.search_after.as_deref();
        let mut ranking = Ranking::resolve(
            &request.sort,
            after,
            request.track_scores,
            &ctx.builder,
            self.occasion,
            number as u64,
        )?;
        let collapse = match &request.collapse {
            Some(collapse) if collapse.field.is_empty() => {
                return Err(Stop::Index(illegal("no collapse field specified".into())));
            }
            Some(collapse) => {
                if after.is_some() && !matches!(&request.sort[..], [key] if key.field == collapse.field) {
                    return Err(Stop::Index(illegal(
                        "Cannot use [collapse] in conjunction with [search_after] unless the search is sorted on \
                         the same field. Multiple sort fields are not allowed."
                            .into(),
                    )));
                }
                Some(Key::of_groups(&collapse.field, mapper)?)
            }
            None => None,
        };
        if !request.rescore.is_empty() && !request.sort.is_empty() {
            let reason = "Cannot use [sort] option in conjunction with [rescore].";
            return Err(Stop::Index(illegal(reason.into())));
        }
        if let Some(after) = self.after {
            ranking.after = Some(after.to_vec());
        }
        Ok(Plan { query, hits_query, ranking, collapse, passes: Arc::new(passes), named, shown, nested })
    }
}

impl SearchService {
    /// Reads from the bucket what a query needs of a split, or of nested
    /// objects in it.
    pub(super) fn warm(&self, open: &OpenSplit, searcher: &Searcher, id: &str, query: &dyn Query) {
        if open.directory.is_local() {
            return;
        }
        leaf::warm_up(searcher, query, &self.inner.io_pool, &|term, positions| {
            let key = (id.to_string(), term.clone(), positions);
            if self.inner.warmed.contains_key(&key) {
                return false;
            }
            self.inner.warmed.insert(key, ());
            true
        });
    }

    async fn prepare(&self, job: Job<'_>) -> Result<Prepared, Stop> {
        if !job.takes_a_while() {
            return job.prepare();
        }
        // Among themselves they queue; other searches go ahead.
        let _turn = self.inner.slow_builds.acquire().await.map_err(Error::internal)?;
        let Job { number, only_index, .. } = job;
        let (ctx, asked, request) = (job.ctx.clone(), job.asked.clone(), job.request.clone());
        let (filter, aggs, nearest) = (job.filter.cloned(), job.aggs.cloned(), job.nearest.clone());
        let (occasion, beside) = (job.occasion.clone(), job.beside.clone());
        let after = job.after.map(<[SortValue]>::to_vec);
        let others = job.others.to_vec();
        let prepared = tokio::task::spawn_blocking(move || {
            let (ctx, asked, request, nearest) = (&ctx, &asked, &request, &nearest);
            let (filter, aggs, after) = (filter.as_ref(), aggs.as_ref(), after.as_deref());
            let (occasion, beside, others) = (&occasion, &beside, &others);
            let job = Job {
                ctx,
                number,
                asked,
                request,
                filter,
                aggs,
                after,
                only_index,
                nearest,
                occasion,
                beside,
                others,
            };
            job.prepare()
        });
        prepared.await.map_err(join_err)?
    }

    /// Searches the splits of one index and returns its candidates for the
    /// page, unfetched. With `shortcuts`, answers that need no merging with
    /// other indexes are returned finished.
    pub(super) async fn gather(
        &self,
        (number, part): (usize, &Part),
        asked: &SearchRequest,
        nearest: Sections,
        aggs: Option<&Arc<aggs::Request>>,
        shortcuts: bool,
        moment: Moment<'_>,
    ) -> Result<Outcome, Stop> {
        if let Some(gone) = &part.gone {
            return Err(Stop::Index(gone.clone()));
        }
        let inner = &self.inner;
        let Moment { started, now, after, everywhere, others, rules, .. } = moment;
        let manifest = &part.manifest;
        let filtered = part.filter.as_ref().map(|filter| filtered(asked, filter));
        let request = filtered.as_ref().unwrap_or(asked);
        let index = manifest.config.name.as_str();
        let ctx = self.context_with(manifest, request.runtime_mappings.as_ref()).await?;
        let mut stats = SearchStats { splits_total: manifest.splits.len(), ..Default::default() };
        let planning = Instant::now();
        let deadline = request.timeout.map(|timeout| started + timeout);
        let mishap = Mishap::with_deadline(deadline);
        let work = Abandoned(mishap.clone());
        let may_call = Queries::all_sources(request).any(calls_stored_scripts)
            || request.scripts().any(Asked::is_stored);
        let has_metrics = aggs.is_some_and(|aggs| aggs.has_scripted_metrics);
        let together = Arc::<Together>::default();
        let queries = Queries::sources(request).chain(part.filter.as_deref());
        let occasion = Occasion {
            now,
            scripts: self.scripts_if(may_call).await?,
            mishap: mishap.clone(),
            metric_scripts: self.metric_scripts_if(has_metrics).await?,
            together: together.clone(),
            other_names: self.other_names(manifest, queries.chain(&request.aggs)).await?,
            reads_by_id: request.about && request.page_bytes.is_none(),
            ..Occasion::default()
        };
        let hunt = Hunt { service: self, part, ctx: &ctx, occasion: &occasion, size: request.nearest_size() };
        let in_aggs = request.aggs.as_ref().filter(|_| aggs.is_some()).is_some_and(knn::mentions);
        let in_sort = request.sort.iter().filter_map(|key| key.nested.as_deref()).any(|nested| {
            std::iter::successors(Some(nested), |nested| nested.nested.as_deref())
                .filter_map(|nested| nested.filter.as_ref())
                .any(knn::mentions)
        });
        let filter = part.filter.as_deref();
        let trial = |occasion: &Occasion| {
            if in_sort {
                Ranking::resolve(&request.sort, None, false, &ctx.builder, occasion, number as u64)?;
            }
            if let Some(aggs) = aggs.filter(|_| in_aggs) {
                let around = Around { ctx: &ctx, number, filter, others };
                around.bind(aggs, occasion, None, shortcuts)?;
            }
            Ok(())
        };
        let trial = (in_aggs || in_sort).then_some(&trial as _);
        let occasion = &hunt.known(&Queries::sources(request).collect::<Vec<_>>(), trial).await?;
        // Aggregations may look at splits that the query finds nothing in,
        // and that have no say in what it finds and how it scores.
        let beside = match aggs {
            Some(aggs) if aggs.needs_all_splits => Occasion { together: Arc::default(), ..occasion.clone() },
            _ => occasion.clone(),
        };
        let job = Job {
            ctx: &ctx,
            number,
            asked,
            request,
            filter: part.filter.as_deref(),
            aggs,
            after,
            only_index: shortcuts,
            nearest: &nearest,
            occasion,
            beside: &beside,
            others,
        };
        let Prepared { plan, fetcher, sections, aggs } = self.prepare(job).await?;
        let mut profile = request.profile.then(|| {
            let schema = ctx.builder.mapper().schema();
            Profile {
                sections: nearest.efforts.clone(),
                times: Times { planning: planning.elapsed(), ..Times::default() },
                query: describe(plan.hits_query.as_ref().unwrap_or(&plan.query).as_ref(), schema),
                passes: plan.passes.iter().map(|pass| pass.described(schema)).collect(),
                splits: 0,
                matches: 0,
                wants_hits: request.size > 0,
                aggregates: request.aggs.is_some(),
            }
        });
        let Plan { query, hits_query, ranking, collapse, passes, nested, .. } = plan;
        let share = match &request.slice {
            Some(slice) => share(slice, ctx.builder.mapper(), &inner.id_hashes).map_err(Stop::Index)?,
            None => None,
        };
        let limits =
            Limits { places: None, share, min_score: request.min_score, first: request.terminate_after };
        let mut found = Gathered {
            work,
            fetcher,
            ranking: ranking.clone(),
            collapse: collapse.clone(),
            aggs: aggs.clone(),
            sections,
            candidates: Vec::new(),
            splits: HashMap::new(),
            within: (None, None),
            parts: Vec::new(),
            total: 0,
            capped: false,
            max_score: None,
            cut_short: false,
            suggested: None,
            profile: None,
            timed_out: nearest.timed_out,
            stats,
        };

        // Whether everything in the index matches, and counts.
        let match_all = request.is_match_all();
        let everything =
            match_all && hits_query.is_none() && limits.min_score.is_none() && request.slice.is_none();
        if let Some(asked) = request.suggest.as_ref().filter(|asked| !asked.is_empty()) {
            let (suggested, splits) = self.suggested(part, &ctx, asked).await?;
            found.suggested = Some(suggested);
            found.splits = splits;
        }
        if request.only_suggests() {
            found.stats.splits_pruned = stats.splits_total;
            return Ok(Outcome::Gathered(Box::new(found)));
        }
        // Counting everything needs no I/O: the manifest knows.
        if everything && request.size == 0 && aggs.is_none() {
            found.stats.splits_pruned = stats.splits_total;
            found.total = manifest.num_docs();
            found.profile = profile;
            return Ok(Outcome::Gathered(Box::new(found)));
        }
        // Per-term counts over everything come from the term dictionaries.
        if shortcuts
            && rules.reads_counts
            && everything
            && request.size == 0
            && limits.first.is_none()
            && request.suggest.is_none()
            && let Some(aggs_json) = &request.aggs
            && let Some(plan) = TermsFromDictionary::detect(aggs_json, ctx.builder.mapper())
        {
            let typed = request.typed_keys;
            let mut response =
                self.terms_from_dictionary(index, manifest, plan, typed, stats, started).await?;
            limit_total(&mut response, request, false);
            if let Some(profile) = &mut profile {
                profile.times.aggregating = started.elapsed().saturating_sub(profile.times.planning);
                let mut shard = profile.show(&inner.config.node, index, None);
                if let Some(aggs) = &aggs {
                    shard["aggregations"] = aggs.counted_in(profile.times.aggregating);
                }
                response.profile = Some(json!({ "shards": [shard] }));
            }
            return Ok(Outcome::Done(Box::new(response)));
        }

        let bounds = times(&ctx, request, number, now);
        found.within = bounds;
        // Where the documents of each split begin, in the order the index
        // has them.
        let mut end = 0;
        let mut splits: Vec<Placed> = Vec::with_capacity(manifest.splits.len());
        for (number, split) in manifest.splits.iter().enumerate() {
            let base = end;
            end += split.num_docs + split.deletes.as_ref().map_or(0, |deletes| deletes.count);
            splits.push(Placed { number, split: split.clone(), places: base..end });
        }
        let needs_all = aggs.as_ref().is_some_and(|aggs| aggs.request.needs_all_splits);
        let by_place = request.slice.as_ref().filter(|_| limits.share.is_none());
        let limits = Limits { places: by_place.map(|slice| places(slice, end)), ..limits };
        splits.retain(|placed| needs_all || overlaps(placed.split.time_range, bounds));
        // Documents that are known and a slice are parts of the same search,
        // with the same scores.
        let everyone = splits.clone();
        if let Some(only) = nearest.only.as_ref().filter(|_| !needs_all) {
            splits.retain(|placed| only.contains(&placed.number));
        }
        if let Some(slice) = &limits.places {
            splits.retain(|Placed { places, .. }| slice.start < places.end && places.start < slice.end);
        }

        // A rescorer may look further down than the page does.
        let depth = passes_depth(request);
        let top_k = if request.size == 0 { 0 } else { (request.from + request.size).max(depth) };
        let count = match &request.query {
            // Every document matches, so the manifest has the total.
            _ if everything && aggs.is_none() => CountPlan::Skip,
            // Nobody wants to know.
            _ if request.track_total == TrackTotal::No && aggs.is_none() => CountPlan::Skip,
            Some(dsl) if hits_query.is_none() && limits.is_none() && request.knn.is_empty() => {
                ctx.builder.count_plan(dsl)
            }
            _ => CountPlan::Query { separate: Separate::Never },
        };
        let known_total =
            matches!(count, CountPlan::Skip).then(|| splits.iter().map(|s| s.split.num_docs).sum::<u64>());
        // Aggregations over every document of a split depend on nothing
        // but the split, what is deleted from it, and how fields are read
        // and queries understood: computed once, kept.
        let only_split = splits.len() == 1;
        let whole_aggs: Option<String> = match (&request.aggs, &aggs, ctx.number) {
            (Some(json), Some(aggs), Some(number))
                if everything
                    && top_k == 0
                    && limits.is_none()
                    && !aggs.is_fleeting()
                    && !has_fleeting_fields(&ctx.config.mapping)
                    && !request.profile
                    // What such clauses find is up to the other splits.
                    && !in_aggs
                    // Which words count may change with the other splits.
                    && !beside.together.is_needed() =>
            {
                // Aggregations may look at scores.
                let boost = boost_of(request, index).unwrap_or(1.0);
                let others = others.iter().map(|ctx| ctx.number).collect::<Option<Vec<_>>>();
                others.map(|others| format!("{json}{number}{}{boost}{others:?}", shortcuts && only_split))
            }
            _ => None,
        };
        // "Newest N" (or oldest) over everything: the total is known and the
        // manifest says which splits hold the extreme timestamps, so read
        // splits best-first and stop once no remaining split can improve the
        // page. Usually that is one split, however large the index is.
        let time_sorted = match (ranking.keys.first(), &ctx.config.timestamp_field) {
            (Some(key), Some(ts))
                if key.field == *ts
                    && matches!(key.by, By::Column(held) if held.as_read() == key.held)
                    && key.absent == Absent::Last
                    && key.mode.is_none()
                    && known_total.is_some()
                    && !ranking.track_scores
                    && collapse.is_none()
                    && limits.is_none() =>
            {
                Some(TimeOrder { held: key.held, descending: key.descending, after: ranking.after.clone() })
            }
            _ => None,
        };
        let first_come = known_total.is_some() && whole_order(&ranking) && collapse.is_none();
        let weighs_words = request.query.as_ref().is_some_and(|dsl| ctx.builder.weighs_words(dsl));
        let wants_scores = (top_k > 0 && ranking.scores())
            || limits.min_score.is_some()
            || aggs.as_ref().is_some_and(|aggs| aggs.needs_scores());
        let explains = asked.explain
            || asked.named_scores
            || aggs.iter().flat_map(|aggs| aggs.request.sections()).any(|(_, section)| section.explain);
        let weighs_again = |pass: &Rescore| pass.query().is_none_or(|dsl| ctx.builder.weighs_words(dsl));
        let scored = (weighs_words && wants_scores)
            || request.rescore.iter().any(weighs_again)
            || explains
            || (request.size > 0 && found.fetcher.scores_objects());
        let search = Arc::new(SplitSearch {
            service: self.clone(),
            index: index.to_string(),
            ctx: ctx.clone(),
            deadline,
            occasion: occasion.clone(),
            whole_aggs,
            nested,
            opened: AtomicUsize::new(0),
            scored,
            request: LeafRequest {
                query,
                hits_query,
                limits,
                top_k,
                ranking: ranking.clone(),
                collapse,
                aggs: aggs.clone(),
                only_split,
                count,
                counted: Default::default(),
                // Where there is a limit, splits may be searched in vain.
                count_limit: request.track_total.limit().filter(|_| request.terminate_after.is_none()),
                floor: Default::default(),
                mishap: mishap.clone(),
            },
        });
        let opening = Instant::now();
        let late = search.open_together(everyone, bounds, scored, (number, everywhere), &beside).await?;
        if let Some(profile) = &mut profile {
            profile.times.opening += opening.elapsed();
        }
        let (late, splits): (Vec<Placed>, Vec<Placed>) =
            splits.into_iter().partition(|placed| late.contains(&placed.number));
        let mut leaves: Vec<Leaf> = match time_sorted {
            Some(order) => order.search(&search, splits, top_k).await?,
            None if request.terminate_after.is_some() => search_first(&search, splits).await?,
            None if first_come => search_in_place(&search, splits, top_k).await?,
            None => {
                futures::stream::iter(splits)
                    .map(|split| search.clone().run(split))
                    .buffer_unordered(inner.config.split_concurrency.max(1))
                    .try_collect()
                    .await?
            }
        };
        leaves.extend(late.into_iter().map(|placed| Leaf::late(placed.number)));
        found.timed_out |= mishap.found_what_there_is().map_err(Stop::Index)?;
        stats.splits_searched = leaves.iter().filter(|leaf| leaf.found.is_some()).count();
        stats.splits_pruned = stats.splits_total - leaves.len();
        stats.splits_opened = search.opened.load(Relaxed);
        found.stats = stats;

        // Merge: totals add, aggregations merge, hits are re-ranked globally.
        let merging = Instant::now();
        found.total = known_total.unwrap_or(0);
        let mut parts = Vec::new();
        for Leaf { number, found: leaf, times } in leaves {
            if let Some(profile) = &mut profile {
                profile.times.opening += times.opening;
                profile.times.matching += times.matching;
                profile.times.aggregating += times.aggregating;
            }
            let Some((open, leaf)) = leaf else {
                found.timed_out = true;
                continue;
            };
            if known_total.is_none() {
                found.total += leaf.total;
            }
            found.capped |= leaf.total_capped;
            found.cut_short |= leaf.cut_short;
            found.max_score = max_of(found.max_score, leaf.max_score);
            if let (Some(aggs), Some(mut own)) = (&aggs, leaf.aggs) {
                aggs.request.stamp(&mut own, |found| found.address.split = number as u32);
                parts.push(own);
            }
            found.candidates.extend(leaf.hits.into_iter().map(|hit| (number, hit)));
            found.splits.insert(number, open);
        }
        if let Some(aggs) = &aggs {
            found.parts = aggs.request.merge(parts)?;
        }
        // Ties break on split and document order, so paging is stable.
        let place = |(split, hit): &(usize, Candidate)| (0, *split, hit.doc);
        found.candidates =
            top::merge(&ranking, std::mem::take(&mut found.candidates), top_k, |hit| &hit.1, place);
        if let Some(profile) = &mut profile {
            profile.times.merging = merging.elapsed();
            (profile.splits, profile.matches) = (stats.splits_searched, found.total);
        }
        if !passes.is_empty() && !found.candidates.is_empty() {
            let mut candidates = std::mem::take(&mut found.candidates);
            let open = found.splits.clone();
            let rescored = self.compute(move || {
                let times = rescore::rescore(&passes, &mut candidates, |split| &*open[&split].stats)?;
                Ok::<_, Error>((candidates, times))
            });
            let (candidates, times) = rescored.await??;
            mishap.check().map_err(Stop::Index)?;
            found.candidates = candidates;
            if let Some(profile) = &mut profile {
                profile.times.rescoring = times;
            }
        }
        if ranking.keys.is_empty() {
            found.max_score = found.candidates.first().and_then(|(_, hit)| hit.score);
        }
        found.profile = profile;
        Ok(Outcome::Gathered(Box::new(found)))
    }
}

pub(super) fn max_of(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn passes_depth(request: &SearchRequest) -> usize {
    request.rescore.iter().map(|pass| pass.window).max().unwrap_or(0)
}

/// A split and where in its index it is.
#[derive(Clone)]
struct Placed {
    number: usize,
    split: SplitMeta,
    places: Range<u64>,
}

/// What came of one split: nothing, if there was no time left for it.
struct Leaf {
    number: usize,
    found: Option<(OpenSplit, LeafResponse)>,
    times: Times,
}

impl Leaf {
    fn late(number: usize) -> Self {
        Self { number, found: None, times: Times::default() }
    }
}

/// Until when splits may be opened, so that there is time left to search
/// them.
pub(super) fn half_way(deadline: Option<Instant>) -> Option<Instant> {
    let now = Instant::now();
    deadline.map(|deadline| now + deadline.saturating_duration_since(now) / 2)
}

/// A search as it is run on every split of an index.
struct SplitSearch {
    service: SearchService,
    index: String,
    ctx: Arc<QueryContext>,
    deadline: Option<Instant>,
    occasion: Occasion,
    whole_aggs: Option<String>,
    nested: Vec<NestedQuery>,
    opened: AtomicUsize,
    /// Whether scores go by how common words are.
    scored: bool,
    request: LeafRequest,
}

impl SplitSearch {
    /// Reads from the bucket what the query needs of a split and of the
    /// nested objects in it. One on this machine has nothing to fetch ahead
    /// of the query.
    fn warm(&self, open: &OpenSplit, id: &str) {
        self.service.warm(open, &open.searcher, id, &*self.request.query);
        self.each_inside(open, &mut |number, objects, split| {
            self.service.warm(open, &split.searcher, &format!("{id}/{number}"), objects);
            Ok(())
        })
        // The query will come across the same and say so.
        .ok();
    }

    fn read_statistics(&self, open: &OpenSplit) -> Result<()> {
        open.stats.split().read_statistics(&*self.request.query).map_err(leaf::err)?;
        self.each_inside(open, &mut |_, objects, split| split.read_statistics(objects).map_err(leaf::err))
    }

    /// Calls `with` for each clause about nested objects, with the number of
    /// their level and those of the split.
    fn each_inside(
        &self,
        open: &OpenSplit,
        with: &mut dyn FnMut(usize, &dyn Query, &Split) -> Result<()>,
    ) -> Result<()> {
        let Some(levels) = open.stats.levels().filter(|_| !open.directory.is_local()) else { return Ok(()) };
        self.nested.iter().try_for_each(|NestedQuery { level, objects, .. }| match levels.level(*level)? {
            Some(held) => with(*level, &**objects, held.stats.split()),
            None => Ok(()),
        })
    }

    fn is_late(&self) -> bool {
        self.occasion.mishap.is_set() || self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Opens splits and makes them known to each other, if a search has to
    /// know: those within the time `bounds` of the query for what it finds and
    /// how it scores, and all for aggregations. With `everywhere` scores go
    /// by the splits of every index, of which this is the one with the given
    /// number. Returns the numbers of those for which there was no time.
    async fn open_together(
        self: &Arc<Self>,
        splits: Vec<Placed>,
        bounds: (Option<i64>, Option<i64>),
        scored: bool,
        (number, everywhere): (usize, Option<&Everywhere<'_>>),
        beside: &Occasion,
    ) -> Result<HashSet<usize>> {
        let inner = &self.service.inner;
        let everywhere = everywhere.filter(|_| scored);
        let is_part = |placed: &Placed| overlaps(placed.split.time_range, bounds);
        let several = splits.iter().filter(|placed| is_part(placed)).nth(1).is_some();
        let for_query = self.occasion.together.is_needed() || everywhere.is_some() || (scored && several);
        let for_aggs = !Arc::ptr_eq(&self.occasion.together, &beside.together) && beside.together.is_needed();
        if !for_query && !for_aggs {
            return Ok(HashSet::new());
        }
        let until = half_way(self.deadline);
        let wanted = splits.into_iter().filter(|placed| for_aggs || is_part(placed));
        let opening = wanted.map(|placed| {
            let (number, is_part) = (placed.number, is_part(&placed));
            async move { Ok::<_, Error>((number, is_part, self.clone().open(placed, until).await?)) }
        });
        let open: Vec<(usize, bool, Option<OpenSplit>)> = futures::stream::iter(opening.collect::<Vec<_>>())
            .buffered(inner.config.split_concurrency.max(1))
            .try_collect()
            .await?;
        let late = open.iter().filter(|(_, _, open)| open.is_none()).map(|(number, ..)| *number).collect();
        let open: Vec<(bool, OpenSplit)> =
            open.into_iter().filter_map(|(_, is_part, open)| Some((is_part, open?))).collect();
        let is_local = open.iter().all(|(_, open)| open.directory.is_local());
        let pool = if is_local { &inner.pool } else { &inner.io_pool };
        let split = |open: &OpenSplit| open.stats.split().clone();
        if for_query {
            let own = open.iter().filter(|(is_part, _)| *is_part).map(|(_, open)| split(open)).collect();
            let (own, others) = match everywhere {
                Some(all) => all.splits(&self.service, number, &self.opened).await?,
                None => (own, Vec::new()),
            };
            let Occasion { together, mishap, .. } = &self.occasion;
            self.service.open_together(together, own, others, pool, mishap).await?;
        }
        if for_aggs {
            let all = open.iter().map(|(_, open)| split(open)).collect();
            let mishap = &self.occasion.mishap;
            self.service.open_together(&beside.together, all, Vec::new(), pool, mishap).await?;
        }
        Ok(late)
    }

    /// An open split with what the query needs from it at hand, unless it is
    /// too late.
    async fn open(self: Arc<Self>, placed: Placed, until: Option<Instant>) -> Result<Option<OpenSplit>> {
        if self.is_late() || until.is_some_and(|until| Instant::now() >= until) {
            return Ok(None);
        }
        let mapper = self.ctx.builder.mapper();
        let open = self.service.reader(&self.index, &placed.split, mapper, &self.opened).await?;
        if !open.directory.is_local() {
            let (search, blocking) = (self.clone(), open.clone());
            let read = move || {
                search.warm(&blocking, &placed.split.id);
                if search.scored { search.read_statistics(&blocking) } else { Ok(()) }
            };
            self.service.compute(read).await??;
        }
        Ok(Some(open))
    }

    async fn run(self: Arc<Self>, placed: Placed) -> Result<Leaf> {
        self.run_first(placed, None).await
    }

    /// Searches a split of which only so many matches count, the first ones.
    async fn run_first(self: Arc<Self>, placed: Placed, first: Option<u64>) -> Result<Leaf> {
        let Placed { number, split, places } = placed;
        if self.is_late() {
            return Ok(Leaf::late(number));
        }
        let started = Instant::now();
        let inner = self.service.inner.clone();
        let mapper = self.ctx.builder.mapper();
        let mut open = self.service.reader(&self.index, &split, mapper, &self.opened).await?;
        open.stats = Arc::new(open.stats.within(&self.occasion.together));
        if self.occasion.mishap.has_scripts() {
            self.occasion.splits.add(&open.searcher);
        }
        let mut times = Times { opening: started.elapsed(), ..Times::default() };
        let single_valued = match &self.request.count {
            CountPlan::TermSum { field, .. } => split.is_single_valued(field),
            _ => false,
        };
        let known = Known { base: places.start, single_valued, first };
        let kept = self.whole_aggs.as_ref().map(|aggs| (split.view(), aggs.clone()));
        if let Some(key) = &kept
            && let Some(aggs) = inner.whole_aggs.get(key)
        {
            let found = LeafResponse {
                total: split.num_docs,
                aggs: Some((*aggs).clone()),
                ..LeafResponse::default()
            };
            return Ok(Leaf { number, found: Some((open, found)), times });
        }
        self.service.number_scripts(&self.ctx, &self.occasion.mishap, &open).await?;
        let (blocking, search) = (open.clone(), self.clone());
        let found = self.service.compute(move || {
            if search.is_late() {
                return Ok(None);
            }
            if search.occasion.mishap.has_scripts() {
                turn::may_take_long();
            }
            let started = Instant::now();
            search.warm(&blocking, &split.id);
            let reading = started.elapsed();
            let found = leaf::search(&blocking.stats, &search.request, &search.service.inner.pool, known)?;
            Ok::<_, Error>(Some((found, reading, started.elapsed() - reading)))
        });
        let Some((mut found, reading, searching)) = found.await?? else {
            return Ok(Leaf { number, found: None, times });
        };
        let mishap = &self.occasion.mishap;
        if mishap.is_set() {
            let segments = open.searcher.segment_readers();
            let id = |hit: &Candidate| segments[hit.doc.segment_ord as usize].segment_id();
            let before = found.hits.len();
            found.hits.retain(|hit| hit.doc.doc_id < mishap.first_missed(id(hit)));
            found.total -= (before - found.hits.len()).min(found.total as usize) as u64;
            // Counting may have begun when the time was up.
            found.total = found.total.max(found.hits.len() as u64);
        }
        times.opening += reading;
        times.aggregating = found.aggregating;
        times.matching = searching.saturating_sub(found.aggregating);
        if let (Some(key), Some(aggs), false) = (kept, &found.aggs, self.occasion.mishap.is_set()) {
            inner.whole_aggs.insert(key, Arc::new(aggs.clone()));
        }
        Ok(Leaf { number, found: Some((open, found)), times })
    }
}

/// Sorting by the timestamp of an index first.
struct TimeOrder {
    held: Held,
    descending: bool,
    after: Option<Vec<SortValue>>,
}

impl TimeOrder {
    /// Whether a split may have something for the page, given the worst
    /// value on it so far.
    fn may_help(&self, split: &SplitMeta, kth: Option<i64>) -> bool {
        let Some((min, max)) = span(split, self.held) else { return true };
        kth.is_none_or(|kth| if self.descending { max >= kth } else { min <= kth })
    }

    /// Whether every value in a split comes before where the page begins.
    /// Documents without a value come last, so there may still be some of
    /// those.
    fn is_behind(&self, split: &SplitMeta) -> bool {
        match (span(split, self.held), self.after.as_ref().and_then(|after| after.first())) {
            (Some((min, _)), Some(SortValue::Long(after))) if self.descending => min > *after,
            (Some((_, max)), Some(SortValue::Long(after))) => max < *after,
            _ => false,
        }
    }

    async fn search(
        &self,
        search: &Arc<SplitSearch>,
        mut splits: Vec<Placed>,
        top_k: usize,
    ) -> Result<Vec<Leaf>> {
        // Best bound first; splits without a recorded range cannot be
        // skipped, so they go first.
        splits.sort_by_key(|placed| match placed.split.time_range {
            None => (0, 0),
            Some((min, max)) => (1, if self.descending { -(max as i128) } else { min as i128 }),
        });
        let (behind, splits): (Vec<Placed>, Vec<Placed>) =
            splits.into_iter().partition(|placed| self.is_behind(&placed.split));
        let mut leaves: Vec<Leaf> = Vec::new();
        let mut kth: Option<i64> = None;
        let mut wave = 1;
        let mut next = 0;
        while next < splits.len() {
            let end = (next + wave).min(splits.len());
            let batch: Vec<Placed> = splits[next..end]
                .iter()
                .filter(|placed| self.may_help(&placed.split, kth))
                .cloned()
                .collect();
            next = end;
            if batch.is_empty() {
                continue;
            }
            wave *= 2;
            let run = batch.into_iter().map(|placed| search.clone().run(placed));
            leaves.extend(futures::future::try_join_all(run).await?);
            // The k-th best timestamp held so far, once k are held.
            let found = leaves.iter().filter_map(|leaf| leaf.found.as_ref());
            let mut values: Vec<i64> = found
                .flat_map(|(_, leaf)| leaf.hits.iter())
                .filter_map(|hit| match hit.keys.first() {
                    Some(SortValue::Long(value)) => Some(*value),
                    _ => None,
                })
                .collect();
            if values.len() >= top_k && top_k > 0 {
                values.sort_unstable();
                kth = Some(if self.descending { values[values.len() - top_k] } else { values[top_k - 1] });
            }
        }
        // Not needed if the page is full of documents that have a value.
        let absent = self.held.extreme(!self.descending);
        if kth.is_none_or(|kth| SortValue::Long(kth) == absent) {
            let run = behind.into_iter().map(|placed| search.clone().run(placed));
            leaves.extend(futures::future::try_join_all(run).await?);
        }
        Ok(leaves)
    }
}

/// Whether hits are wanted in the order in which documents are held.
fn whole_order(ranking: &Ranking) -> bool {
    matches!(&ranking.keys[..], [Key { by: By::Place(_), descending: false, .. }]) && !ranking.scores()
}

/// Searches one split after the other until as many matches have been found
/// as count, and one more.
async fn search_first(search: &Arc<SplitSearch>, splits: Vec<Placed>) -> Result<Vec<Leaf>> {
    let mut left = search.request.limits.first.unwrap_or(u64::MAX);
    let mut leaves: Vec<Leaf> = Vec::new();
    let mut wave = 1;
    let mut splits = splits.into_iter();
    loop {
        let batch: Vec<Placed> = splits.by_ref().take(wave).collect();
        if batch.is_empty() {
            return Ok(leaves);
        }
        wave = (wave * 2).min(search.service.inner.config.split_concurrency.max(1));
        let run = batch.iter().map(|placed| search.clone().run_first(placed.clone(), Some(left)));
        for (placed, leaf) in batch.iter().zip(futures::future::try_join_all(run).await?) {
            let taken = leaf.found.as_ref().map_or(0, |(_, found)| found.taken);
            // Those before it have left it fewer than it was told.
            let leaf = match taken > left {
                true => search.clone().run_first(placed.clone(), Some(left)).await?,
                false => leaf,
            };
            left = left.saturating_sub(taken);
            let cut_short = leaf.found.as_ref().is_some_and(|(_, found)| found.cut_short);
            leaves.push(leaf);
            if cut_short {
                return Ok(leaves);
            }
        }
    }
}

/// Searches one split after the other until there are enough hits.
async fn search_in_place(
    search: &Arc<SplitSearch>,
    mut splits: Vec<Placed>,
    top_k: usize,
) -> Result<Vec<Leaf>> {
    let ranking = &search.request.ranking;
    if let ([Key { by: By::Place(before), .. }], Some([SortValue::Long(after)])) =
        (&ranking.keys[..], ranking.after.as_deref())
    {
        splits.retain(|placed| i128::from(before + placed.places.end) > i128::from(*after) + 1);
    }
    let mut leaves: Vec<Leaf> = Vec::new();
    let mut found = 0;
    let mut wave = 1;
    let mut splits = splits.into_iter();
    loop {
        let batch: Vec<Placed> = splits.by_ref().take(wave).collect();
        if batch.is_empty() || (found >= top_k && !leaves.is_empty()) {
            return Ok(leaves);
        }
        wave = (wave * 2).min(search.service.inner.config.split_concurrency.max(1));
        let run = batch.into_iter().map(|placed| search.clone().run(placed));
        for leaf in futures::future::try_join_all(run).await? {
            found += leaf.found.as_ref().map_or(0, |(_, leaf)| leaf.hits.len());
            leaves.push(leaf);
        }
    }
}

/// The times that a search looks at in the index with this number: those that
/// its query may match, and those at which others have looked for what is
/// known.
pub(super) fn times(
    ctx: &QueryContext,
    request: &SearchRequest,
    number: usize,
    now: i128,
) -> (Option<i64>, Option<i64>) {
    let Some(field) = &ctx.config.timestamp_field else { return (None, None) };
    let of_query = request.query.iter().map(|dsl| ctx.builder.time_bounds(dsl, field, now));
    let of_nearest = request.knn.iter().map(|knn| {
        // Of any time there may be something near.
        knn.known().and_then(|known| known.within.get(number).copied()).unwrap_or_default()
    });
    of_query.chain(of_nearest).reduce(either).unwrap_or_default()
}

/// The time from the beginning of the first to the end of the last.
pub(super) fn either(
    (from, to): (Option<i64>, Option<i64>),
    (other_from, other_to): (Option<i64>, Option<i64>),
) -> (Option<i64>, Option<i64>) {
    (from.zip(other_from).map(|(a, b)| a.min(b)), to.zip(other_to).map(|(a, b)| a.max(b)))
}

/// Whether a split with `range` could hold documents within `bounds`. A split
/// with no recorded range is never pruned.
pub(super) fn overlaps(range: Option<(i64, i64)>, bounds: (Option<i64>, Option<i64>)) -> bool {
    let Some((min, max)) = range else { return true };
    bounds.0.is_none_or(|lo| max >= lo) && bounds.1.is_none_or(|hi| min <= hi)
}

/// Where a candidate is, for ties.
pub(super) fn place_of(index: usize, (split, hit): &(usize, Candidate)) -> (usize, usize, DocAddress) {
    (index, *split, hit.doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_rules() {
        assert!(overlaps(None, (Some(5), Some(6))));
        assert!(overlaps(Some((0, 10)), (None, None)));
        assert!(overlaps(Some((0, 10)), (Some(10), None)));
        assert!(!overlaps(Some((0, 10)), (Some(11), None)));
        assert!(overlaps(Some((0, 10)), (None, Some(0))));
        assert!(!overlaps(Some((5, 10)), (None, Some(4))));
        assert!(overlaps(Some((5, 10)), (Some(7), Some(8))));
    }

    #[test]
    fn slices_cover_everything_once() {
        for all in [0, 1, 7, 1000, u64::from(u32::MAX) * 3] {
            for max in [2, 3, 7] {
                let slices: Vec<_> =
                    (0..max).map(|id| places(&Slice { field: None, id, max }, all)).collect();
                assert_eq!((slices[0].start, slices.last().unwrap().end), (0, all));
                assert!(slices.windows(2).all(|pair| pair[0].end == pair[1].start));
            }
        }
    }
}
