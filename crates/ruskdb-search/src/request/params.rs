//! Search options in the URL, which count for more than those in the body.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::options::named;
use super::parse::{self, flag_text, int_text, time_value};
use super::sort::parse_sort_text;
use super::{SearchRequest, SourceFilter, StoredFields, TrackTotal};

/// The query string of a request, by name. An option given without a value
/// has an empty one, which for a flag means yes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Params(BTreeMap<String, String>);

/// Options every route takes.
const COMMON: &[&str] = &["error_trace", "filter_path", "format", "human", "pretty"];
/// How the indexes an expression names are found.
const INDICES: &[&str] = &["allow_no_indices", "expand_wildcards", "ignore_throttled", "ignore_unavailable"];
const URI_QUERY: &[&str] = &["analyze_wildcard", "analyzer", "default_operator", "df", "lenient", "q"];

impl Params {
    pub fn new(given: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(given.into_iter().collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// These, but for what `others` say differently.
    pub fn with(&self, others: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut all = self.clone();
        all.0.extend(others);
        all
    }

    /// Everything given, in a fixed order, to tell requests apart.
    pub fn key(&self) -> String {
        // With lengths, so that no value can pass for another option.
        self.0
            .iter()
            .map(|(name, value)| format!("{}:{name}={}:{value}\n", name.len(), value.len()))
            .collect()
    }

    /// Refuses options this route does not have. `path` is for the message.
    pub fn allow(&self, path: &str, known: &[&[&str]]) -> Result<()> {
        let is_known = |name: &str| COMMON.contains(&name) || known.iter().any(|known| known.contains(&name));
        let unknown: Vec<String> =
            self.0.keys().filter(|name| !is_known(name)).map(|name| format!("[{name}]")).collect();
        match unknown.len() {
            0 => Ok(()),
            1 => Err(Error::invalid(format!(
                "request [{path}] contains unrecognized parameter: {}",
                unknown[0]
            ))),
            _ => Err(Error::invalid(format!(
                "request [{path}] contains unrecognized parameters: {}",
                unknown.join(", ")
            ))),
        }
    }

    /// The options for finding indexes and for a query in the URL, which
    /// most routes that search have in common.
    pub const INDICES: &'static [&'static str] = INDICES;
    pub const URI_QUERY: &'static [&'static str] = URI_QUERY;
    pub const SEARCH: &'static [&'static str] = &[
        "_source",
        "_source_exclude_vectors",
        "_source_excludes",
        "_source_includes",
        "allow_partial_search_results",
        "batched_reduce_size",
        "ccs_minimize_roundtrips",
        "docvalue_fields",
        "explain",
        "force_synthetic_source",
        "from",
        "include_named_queries_score",
        "max_concurrent_shard_requests",
        "min_compatible_shard_node",
        "pre_filter_shard_size",
        "preference",
        "project_routing",
        "request_cache",
        "rest_total_hits_as_int",
        "routing",
        "scroll",
        "search_type",
        "seq_no_primary_term",
        "size",
        "sort",
        "source",
        "source_content_type",
        "stats",
        "stored_fields",
        "suggest_field",
        "suggest_mode",
        "suggest_size",
        "suggest_text",
        "terminate_after",
        "timeout",
        "track_scores",
        "track_total_hits",
        "typed_keys",
        "version",
    ];

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Like `get`, but an empty value is none.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.get(name).filter(|text| !text.is_empty())
    }

    pub fn flag(&self, name: &str) -> Result<Option<bool>> {
        self.get(name).map(flag_text).transpose()
    }

    pub fn int(&self, name: &str) -> Result<Option<i64>> {
        self.get(name).map(|text| int_text(name, text)).transpose()
    }

    pub fn list(&self, name: &str) -> Option<Vec<String>> {
        self.get(name)
            .map(|text| text.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect())
    }

    /// The query in the URL, as query DSL.
    pub fn query(&self) -> Result<Option<Value>> {
        let Some(text) = self.text("q") else { return Ok(None) };
        let mut options = Map::from_iter([("query".to_string(), json!(text))]);
        if let Some(field) = self.text("df") {
            options.insert("default_field".into(), json!(field));
        }
        if let Some(analyzer) = self.text("analyzer") {
            options.insert("analyzer".into(), json!(analyzer));
        }
        if let Some(operator) = self.text("default_operator") {
            if !["and", "or"].iter().any(|known| operator.eq_ignore_ascii_case(known)) {
                return Err(Error::invalid(format!(
                    "[default_operator] must be [and] or [or], got [{operator}]"
                )));
            }
            options.insert("default_operator".into(), json!(operator));
        }
        for name in ["analyze_wildcard", "lenient"] {
            if let Some(flag) = self.flag(name)? {
                options.insert(name.into(), json!(flag));
            }
        }
        Ok(Some(json!({ "query_string": options })))
    }

    /// `_source` and what goes with it: whether to return the source, and
    /// which fields. `None` if the URL says nothing about it.
    pub fn source(&self) -> Result<Option<(bool, Option<SourceFilter>)>> {
        let mut include = None;
        let mut filter = SourceFilter::default();
        match self.get("_source") {
            Some("true") => include = Some(true),
            Some("false") => include = Some(false),
            Some(_) => filter.includes = self.list("_source").unwrap_or_default(),
            None => {}
        }
        if let Some(names) = self.list("_source_includes") {
            filter.includes = names;
        }
        filter.excludes = self.list("_source_excludes").unwrap_or_default();
        let filter = Some(filter).filter(|f| !f.includes.is_empty() || !f.excludes.is_empty());
        Ok(match (include, filter) {
            (None, None) => None,
            (include, filter) => Some((include.unwrap_or(true), filter)),
        })
    }
}

impl SearchRequest {
    /// Takes in the options of the URL of a search.
    pub fn apply(&mut self, params: &Params) -> Result<()> {
        if let Some(query) = params.query()? {
            self.query = Some(query);
        }
        if let Some(from) = params.int("from")? {
            self.from = parse::from(from)?;
        }
        if let Some(size) = params.int("size")? {
            self.size = parse::size(size)?;
        }
        for (name, option) in [
            ("explain", &mut self.explain),
            ("version", &mut self.version),
            ("seq_no_primary_term", &mut self.seq_no_primary_term),
            ("track_scores", &mut self.track_scores),
            ("include_named_queries_score", &mut self.named_scores),
            ("typed_keys", &mut self.typed_keys),
        ] {
            if let Some(given) = params.flag(name)? {
                *option = given;
            }
        }
        if let Some(groups) = params.list("stats") {
            self.count_in(groups)?;
        }
        if let Some(partial) = params.flag("allow_partial_search_results")? {
            self.all_or_nothing = Some(!partial);
        }
        self.routing = params.text("routing").map(str::to_owned);
        if let Some(timeout) = params.text("timeout") {
            self.timeout = time_value("timeout", timeout)?;
        }
        if let Some(after) = params.int("terminate_after")? {
            self.terminate(after)?;
        }
        match params.text("track_total_hits") {
            None if params.get("track_total_hits").is_some() => self.track(true),
            None => {}
            Some("true") => self.track(true),
            Some("false") => self.track(false),
            Some(_) => {
                self.track_total = TrackTotal::of(params.int("track_total_hits")?.unwrap_or_default())?;
            }
        }
        if let Some(sort) = params.get("sort") {
            self.sort_by(parse_sort_text(sort)?);
        }
        if let Some((include, filter)) = params.source()? {
            (self.include_source, self.source_filter) = (include, filter);
            self.source_asked = true;
        }
        if let Some(exclude) = params.flag("_source_exclude_vectors")? {
            self.source_filter.get_or_insert_default().exclude_vectors = Some(exclude);
        }
        self.force_synthetic_source = params.flag("force_synthetic_source")?.unwrap_or(false);
        if self.force_synthetic_source {
            // Such a source has everything, unless something else is asked for.
            self.source_filter.get_or_insert_default().exclude_vectors.get_or_insert(false);
        }
        if let Some(names) = params.list("stored_fields") {
            self.stored_fields = Some(StoredFields::of(&names)?);
        }
        if let Some(names) = params.list("docvalue_fields") {
            self.docvalue_fields = names.iter().map(|name| named(name)).collect();
        }
        if let Some(field) = params.text("suggest_field") {
            let text = params.text("suggest_text").or(params.text("q")).unwrap_or_default();
            let mut term = Map::from_iter([("field".to_string(), json!(field))]);
            if let Some(mode) = params.text("suggest_mode") {
                term.insert("suggest_mode".into(), json!(mode));
            }
            if let Some(size) = params.int("suggest_size")? {
                term.insert("size".into(), json!(size));
            }
            self.suggest = Some(crate::suggesters::SuggestRequest::from_json(
                &json!({ field: { "text": text, "term": term } }),
            )?);
        }
        self.scroll = params.get("scroll").map(|time| time_value("scroll", time)).transpose()?;
        self.cacheable = params.flag("request_cache")? == Some(true);
        match params.text("search_type") {
            None => {}
            Some("query_then_fetch") => self.scores_across = false,
            Some("dfs_query_then_fetch") => self.scores_across = true,
            Some(kind) => return Err(Error::invalid(format!("No search type for [{kind}]"))),
        }
        self.check_hints(params)?;
        self.check_total(params)?;
        if params.flag("rest_total_hits_as_int")? == Some(true) {
            self.total_as_int = true;
            if self.track_total == TrackTotal::Enough {
                self.track(true);
            }
        }
        Ok(())
    }

    /// Refuses to give a total as one number, which cannot say "at least", if
    /// the search only counts up to a limit.
    pub fn check_total(&self, params: &Params) -> Result<()> {
        match self.track_total {
            TrackTotal::UpTo(limit) if params.flag("rest_total_hits_as_int")? == Some(true) => {
                Err(Error::invalid(format!(
                    "[rest_total_hits_as_int] cannot be used if the tracking of total hits is not accurate, \
                     got {limit}"
                )))
            }
            _ => Ok(()),
        }
    }

    /// Options that change how a cluster goes about a search, not what it
    /// finds. They have to make sense all the same.
    fn check_hints(&self, params: &Params) -> Result<()> {
        for name in ["request_cache", "ccs_minimize_roundtrips"] {
            params.flag(name)?;
        }
        if params.get("search_type").is_some() && !self.knn.is_empty() {
            return Err(Error::invalid(
                "cannot set [search_type] when using [knn] search, since the search type is determined automatically",
            ));
        }
        if let Some(preference) = params.text("preference") {
            check_preference(preference)?;
        }
        let at_least = |name: &str, least: i64, reason: &str| match params.int(name)? {
            Some(n) if n < least => Err(Error::invalid(reason)),
            _ => Ok(()),
        };
        at_least("batched_reduce_size", 2, "batchedReduceSize must be >= 2")?;
        at_least("pre_filter_shard_size", 1, "preFilterShardSize must be >= 1")?;
        at_least("max_concurrent_shard_requests", 1, "maxConcurrentShardRequests must be >= 1")?;
        Ok(())
    }
}

/// Which copy of the data to ask is of no concern here: there is one.
pub(crate) fn check_preference(preference: &str) -> Result<()> {
    if let Some(shards) = preference.strip_prefix("_shards:") {
        // Every index is a single shard.
        return match shards.split('|').next().unwrap_or("").split(',').any(|shard| shard == "0") {
            true => Ok(()),
            false => Err(Error::invalid(format!("[preference={preference}] is not supported yet"))),
        };
    }
    let kinds = ["_local", "_only_local", "_only_nodes:", "_prefer_nodes:"];
    match preference.starts_with('_') && !kinds.iter().any(|kind| preference.starts_with(kind)) {
        true => Err(Error::invalid(format!("no Preference for [{preference}]"))),
        false => Ok(()),
    }
}
