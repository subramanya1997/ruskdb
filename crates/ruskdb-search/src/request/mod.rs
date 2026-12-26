//! The search request, in Elasticsearch's JSON shape.

mod options;
pub(crate) mod order;
mod params;
pub(crate) mod parse;
mod retriever;
mod sort;

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_script::Asked;
use serde_json::{Map, Value};

pub(crate) use options::MAX_INNER_HITS;
pub(crate) use options::script;
pub use options::{
    Collapse, FieldAsked, InnerHits, PointInTime, Rescore, Rescorer, ScoreMode, ScriptField, Slice,
    StoredFields,
};
pub use order::{read, read_template};
pub use params::Params;
pub use parse::{nanos, time_value};
pub use retriever::Retriever;
pub(crate) use retriever::{Action, Diversify, Fusion, Pin, Source, Step, window};
pub use ruskdb_common::SourceFilter;
pub use sort::{Missing, Mode, NestedSort, NumericType, ScriptKind, SortDistance, SortKey, SortScript};

use crate::knn::Knn;
use parse::{flag, float, int, parsing, token, unknown_key};

pub const DEFAULT_SIZE: usize = 10;

/// Groups one search can be counted in.
const MAX_GROUPS: usize = 32;

/// Elasticsearch's default `track_total_hits`.
pub const DEFAULT_TRACK_TOTAL: u64 = 10_000;

/// How precisely the number of matches must be reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackTotal {
    Exact,
    /// What to do when nothing was said: beyond [`DEFAULT_TRACK_TOTAL`], "at
    /// least this many" will do, but a count that costs nothing extra is
    /// still reported exactly.
    Enough,
    /// Exact up to this many, and never more.
    UpTo(u64),
    /// Not reported at all.
    No,
}

impl TrackTotal {
    /// Matches after which counting may stop.
    pub(crate) fn limit(self) -> Option<u64> {
        match self {
            TrackTotal::Exact => None,
            TrackTotal::Enough => Some(DEFAULT_TRACK_TOTAL),
            TrackTotal::UpTo(limit) => Some(limit),
            TrackTotal::No => Some(0),
        }
    }

    fn of(n: i64) -> Result<Self> {
        match n {
            -1 => Ok(TrackTotal::Exact),
            0.. => Ok(TrackTotal::UpTo(n as u64)),
            _ => Err(Error::invalid(format!(
                "[track_total_hits] parameter must be positive or equals to -1, got {n}"
            ))),
        }
    }
}

/// Definitions of runtime fields, by their names.
pub type RuntimeMappings = Arc<Map<String, Value>>;

#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// Query DSL. `None` means match everything, or what `knn` finds.
    pub query: Option<Value>,
    /// What is nearest to vectors, added to what the query finds.
    pub knn: Vec<Knn>,
    /// What finds documents instead of `query`, `knn` and what else goes with
    /// those.
    pub retriever: Option<Arc<Retriever>>,
    /// The query by which another search has found what `knn` knows already:
    /// its words are marked, its nested objects shown, and its scores
    /// explained.
    pub found_by: Option<Value>,
    /// What a `knn` clause goes by that does not say how many documents it
    /// wants, if that is not `size`.
    pub nearest: Option<usize>,
    pub from: usize,
    pub size: usize,
    /// Empty sorts by relevance score, descending.
    pub sort: Vec<SortKey>,
    /// `sort` is empty because it was to be by score, and not because nothing
    /// was said.
    pub sorts_by_score: bool,
    /// Return only what comes after a hit with these sort values.
    pub search_after: Option<Vec<Value>>,
    /// Report scores even if hits are not ranked by them.
    pub track_scores: bool,
    /// Score by how common words are in all indexes together, not in each.
    pub scores_across: bool,
    pub aggs: Option<Value>,
    pub include_source: bool,
    /// Which fields of `_source` to return; `None` returns it whole.
    pub source_filter: Option<SourceFilter>,
    /// The request says itself whether to return the source.
    pub source_asked: bool,
    pub stored_fields: Option<StoredFields>,
    /// Show sources in the form of synthetic ones, however they are kept.
    pub force_synthetic_source: bool,
    pub fields: Vec<FieldAsked>,
    pub docvalue_fields: Vec<FieldAsked>,
    pub script_fields: Vec<ScriptField>,
    /// Whether to return all that is known about a document besides its JSON,
    /// for reading documents by id.
    pub about: bool,
    /// Fields that are there for this search alone.
    pub runtime_mappings: Option<RuntimeMappings>,
    /// Groups the search is to be counted in.
    pub groups: Vec<String>,
    pub version: bool,
    pub seq_no_primary_term: bool,
    pub explain: bool,
    pub track_total: TrackTotal,
    /// Write totals as plain numbers.
    pub total_as_int: bool,
    /// Fields to return fragments of, with the matched words marked.
    pub highlight: Option<crate::highlight::HighlightSpec>,
    /// Applies to the hits but not to the aggregations.
    pub post_filter: Option<Value>,
    pub min_score: Option<f32>,
    /// Look at this many matches of each split and no more.
    pub terminate_after: Option<u64>,
    /// Answer with what has been found after this long.
    pub timeout: Option<Duration>,
    pub rescore: Vec<Rescore>,
    pub collapse: Option<Collapse>,
    pub slice: Option<Slice>,
    /// Factors for the scores of indexes, by name or pattern.
    pub indices_boost: Vec<(String, f32)>,
    pub suggest: Option<crate::suggesters::SuggestRequest>,
    pub point_in_time: Option<PointInTime>,
    pub profile: bool,
    /// More pages of the same will be asked for. How long to wait for that,
    /// if it was said.
    pub scroll: Option<Option<Duration>>,
    /// The client asked for the answer to be kept.
    pub cacheable: bool,
    /// Tell the score each named query gave, not only which ones matched.
    pub named_scores: bool,
    /// Put the kind of each aggregation and suggestion before its name.
    pub typed_keys: bool,
    /// Fail if any index does, rather than answer from the others. Whoever
    /// does not say so leaves it to the settings of the cluster.
    pub all_or_nothing: Option<bool>,
    /// Where to look, if documents were routed. All of them are looked at
    /// anyway, but some indexes refuse it.
    pub routing: Option<String>,
    /// End the page once its sources have this many bytes, whatever `size`
    /// says, though not before its first hit. What a page may hold is then
    /// not limited by the index.
    pub page_bytes: Option<usize>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: None,
            knn: Vec::new(),
            retriever: None,
            found_by: None,
            nearest: None,
            from: 0,
            size: DEFAULT_SIZE,
            sort: Vec::new(),
            sorts_by_score: false,
            search_after: None,
            track_scores: false,
            scores_across: false,
            aggs: None,
            include_source: true,
            source_filter: None,
            source_asked: false,
            stored_fields: None,
            force_synthetic_source: false,
            fields: Vec::new(),
            docvalue_fields: Vec::new(),
            script_fields: Vec::new(),
            about: false,
            runtime_mappings: None,
            groups: Vec::new(),
            version: false,
            seq_no_primary_term: false,
            explain: false,
            track_total: TrackTotal::Exact,
            total_as_int: false,
            highlight: None,
            post_filter: None,
            min_score: None,
            terminate_after: None,
            timeout: None,
            rescore: Vec::new(),
            collapse: None,
            slice: None,
            indices_boost: Vec::new(),
            suggest: None,
            point_in_time: None,
            profile: false,
            scroll: None,
            cacheable: false,
            named_scores: false,
            typed_keys: false,
            all_or_nothing: None,
            routing: None,
            page_bytes: None,
        }
    }
}

impl SearchRequest {
    pub fn from_json(body: &Value) -> Result<Self> {
        let mut request = Self { track_total: TrackTotal::Enough, ..Self::default() };
        match body {
            Value::Null => {}
            Value::Object(body) => {
                for (key, value) in body {
                    request.read(key, value)?;
                }
                if !body.contains_key("size")
                    && let Some(size) = request.retriever.as_ref().and_then(|retriever| retriever.size())
                {
                    request.size = size;
                }
                let size = request.size;
                request.knn.iter_mut().try_for_each(|knn| knn.settle(size))?;
            }
            other => {
                return Err(parsing(format!("Expected [START_OBJECT] but found [{}]", token(other))));
            }
        }
        Ok(request)
    }

    /// Takes in one section of a search body.
    pub(crate) fn read(&mut self, key: &str, value: &Value) -> Result<()> {
        match (key, value) {
            (_, Value::Null) => return Err(unknown_key(key, value)),
            ("query", Value::Object(_)) => self.query = Some(value.clone()),
            ("knn", Value::Object(_) | Value::Array(_)) => self.knn = Knn::sections(value)?,
            ("post_filter", Value::Object(_)) => self.post_filter = Some(value.clone()),
            ("from", _) => self.from = parse::from(int(key, value)?)?,
            ("size", _) => self.size = parse::size(int(key, value)?)?,
            ("sort", _) => self.sort_by(sort::parse_sort(value)?),
            ("search_after", _) => self.search_after = Some(sort::parse_search_after(value)?),
            ("track_scores", _) => self.track_scores = flag(key, value)?,
            ("aggs" | "aggregations", Value::Object(_)) => self.aggs = Some(value.clone()),
            ("_source", _) => {
                (self.include_source, self.source_filter) = options::source(value)?;
                self.source_asked = true;
            }
            ("stored_fields", _) => {
                self.stored_fields = Some(StoredFields::of(&parse::names(key, value)?)?);
            }
            ("fields", _) => self.fields = options::fields_asked(key, value)?,
            ("docvalue_fields", _) => self.docvalue_fields = options::fields_asked(key, value)?,
            ("version", _) => self.version = flag(key, value)?,
            ("seq_no_primary_term", _) => self.seq_no_primary_term = flag(key, value)?,
            ("explain", _) => self.explain = flag(key, value)?,
            ("profile", _) => self.profile = flag(key, value)?,
            ("track_total_hits", Value::Bool(_)) => self.track(flag(key, value)?),
            ("track_total_hits", Value::String(text)) if matches!(text.as_str(), "true" | "false") => {
                self.track(text == "true");
            }
            ("track_total_hits", _) => self.track_total = TrackTotal::of(int(key, value)?)?,
            ("highlight", Value::Object(_)) => {
                self.highlight = Some(crate::highlight::HighlightSpec::from_json(value)?);
            }
            ("min_score", _) => self.min_score = Some(float(key, value)?),
            ("terminate_after", _) => self.terminate(int(key, value)?)?,
            ("timeout", Value::String(text)) => self.timeout = time_value(key, text)?,
            ("timeout", Value::Number(n)) => self.timeout = time_value(key, &n.to_string())?,
            ("rescore", _) => self.rescore = Rescore::list(value)?,
            ("collapse", _) => self.collapse = Some(Collapse::from_json(value)?),
            ("slice", _) => self.slice = Some(Slice::from_json(value)?),
            ("indices_boost", _) => self.indices_boost = options::indices_boost(value)?,
            ("suggest", Value::Object(_)) => {
                self.suggest = Some(crate::suggesters::SuggestRequest::from_json(value)?);
            }
            ("pit", _) => self.point_in_time = Some(PointInTime::from_json(value)?),
            ("stats", Value::Array(_)) => self.count_in(parse::names(key, value)?)?,
            ("ext", Value::Object(options)) if options.is_empty() => {}
            ("runtime_mappings", Value::Object(fields)) => {
                self.runtime_mappings = Some(Arc::new(fields.clone())).filter(|fields| !fields.is_empty());
            }
            ("script_fields", Value::Object(fields)) => self.script_fields = options::script_fields(fields)?,
            ("retriever", _) => self.retriever = Some(Arc::new(Retriever::from_json(value)?)),
            ("ext" | "rank", Value::Object(_)) => {
                return Err(Error::invalid(format!("[{key}] is not supported yet")));
            }
            _ => return Err(unknown_key(key, value)),
        }
        Ok(())
    }

    fn track(&mut self, all: bool) {
        self.track_total = if all { TrackTotal::Exact } else { TrackTotal::No };
    }

    fn count_in(&mut self, groups: Vec<String>) -> Result<()> {
        if groups.len() > MAX_GROUPS {
            return Err(Error::invalid(format!("[stats] must be a list of at most {MAX_GROUPS} names")));
        }
        self.groups = groups;
        Ok(())
    }

    fn terminate(&mut self, after: i64) -> Result<()> {
        self.terminate_after = match u64::try_from(after) {
            Ok(after) => Some(after).filter(|after| *after > 0),
            Err(_) => return Err(Error::invalid("terminateAfter must be > 0")),
        };
        Ok(())
    }

    /// Checks what no option can tell on its own.
    pub fn validate(&self) -> Result<()> {
        let mut wrong: Vec<Cow<'_, str>> = Vec::new();
        if let Some(retriever) = &self.retriever {
            retriever.check(self, &mut wrong);
        }
        self.unwrapped().check(&mut wrong);
        invalid(&wrong)
    }

    fn check(&self, wrong: &mut Vec<Cow<'_, str>>) {
        if self.search_after.is_some() && self.from > 0 {
            wrong.push("[from] parameter must be set to 0 when [search_after] is used".into());
        }
        if self.stored_fields == Some(StoredFields::None) && self.source_asked && self.include_source {
            wrong.push("[stored_fields] cannot be disabled if [_source] is requested".into());
        }
        if self.scroll.is_some() {
            let tracks = matches!(self.track_total, TrackTotal::Exact | TrackTotal::Enough);
            let not_allowed = [
                (!tracks, "disabling [track_total_hits] is not allowed in a scroll context"),
                (self.from > 0, "using [from] is not allowed in a scroll context"),
                (self.size == 0, "[size] cannot be [0] in a scroll context"),
                (!self.rescore.is_empty(), "using [rescore] is not allowed in a scroll context"),
                (self.search_after.is_some(), "[search_after] cannot be used in a scroll context"),
                (self.collapse.is_some(), "cannot use `collapse` in a scroll context"),
                (self.cacheable, "[request_cache] cannot be used in a scroll context"),
                (self.point_in_time.is_some(), "using [point in time] is not allowed in a scroll context"),
            ];
            wrong.extend(not_allowed.into_iter().filter(|(found, _)| *found).map(|(_, why)| why.into()));
        }
        if self.slice.is_some() && self.point_in_time.is_none() && self.scroll.is_none() {
            wrong.push("[slice] can only be used with [scroll] or [point-in-time] requests".into());
        }
    }

    /// Whether scores go by how common words are in all indexes together. They
    /// do too where the nearest are looked for in all of them.
    pub(crate) fn weighs_across(&self) -> bool {
        self.scores_across || self.knn.iter().any(|knn| knn.known().is_none())
    }

    /// The query that others have found the documents by, if there is more to
    /// tell of it than what it marks.
    pub(crate) fn told_by(&self) -> Option<&Value> {
        fn shows_objects(dsl: &Value) -> bool {
            match dsl {
                Value::Object(clause) => {
                    clause.iter().any(|(key, dsl)| key == "inner_hits" || shows_objects(dsl))
                }
                Value::Array(clauses) => clauses.iter().any(shows_objects),
                _ => false,
            }
        }
        self.found_by.as_ref().filter(|dsl| self.explain || shows_objects(dsl))
    }

    /// True when the query matches every document.
    pub fn is_match_all(&self) -> bool {
        match &self.query {
            _ if !self.knn.is_empty() || self.retriever.is_some() => false,
            None => true,
            Some(q) => q.as_object().is_some_and(|o| {
                o.len() == 1
                    && o.get("match_all")
                        .is_some_and(|options| options.as_object().is_none_or(|o| o.is_empty()))
            }),
        }
    }

    /// Whether hits come with their source. Asking for stored fields or those
    /// of scripts leaves it out unless it is asked for as well.
    pub fn returns_source(&self) -> bool {
        match self.stored_fields {
            None => self.include_source && (self.source_asked || self.script_fields.is_empty()),
            Some(StoredFields::Named { source: true, .. }) => true,
            _ => self.source_asked && self.include_source,
        }
    }

    /// The size `knn` clauses go by.
    pub(crate) fn nearest_size(&self) -> usize {
        self.nearest.unwrap_or(self.size)
    }

    /// The scripts that hits are sorted, scored again or shown by.
    pub(crate) fn scripts(&self) -> impl Iterator<Item = &Asked> {
        let sorting = self.sort.iter().filter_map(|key| Some(&key.script.as_ref()?.script));
        let scoring = self.rescore.iter().filter_map(|pass| match &pass.by {
            Rescorer::Script(script) => Some(script),
            Rescorer::Query { .. } => None,
        });
        self.script_fields.iter().map(|field| &field.script).chain(sorting).chain(scoring)
    }

    /// Whether nothing but suggestions is wanted.
    pub(crate) fn only_suggests(&self) -> bool {
        self.suggest.is_some() && self.query.is_none() && self.knn.is_empty() && self.aggs.is_none()
    }
}

/// An error that lists everything that is wrong, if anything is.
pub fn invalid(wrong: &[impl AsRef<str>]) -> Result<()> {
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(failed(wrong)),
    }
}

/// An error that lists everything that is wrong.
pub fn failed(wrong: &[impl AsRef<str>]) -> Error {
    let mut reason = String::from("Validation Failed: ");
    for (n, what) in wrong.iter().enumerate() {
        reason.push_str(&format!("{}: {};", n + 1, what.as_ref()));
    }
    Problem::bad("action_request_validation_exception", reason).into()
}
