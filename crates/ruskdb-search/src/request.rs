//! The search request and response, in Elasticsearch's JSON shapes.

use std::collections::BTreeMap;
use std::time::Duration;

use ruskdb_common::{Error, Result};
use serde_json::{Value, json, value::RawValue};

pub const DEFAULT_SIZE: usize = 10;
/// Same ceiling as Elasticsearch's `index.max_result_window`.
pub const MAX_RESULT_WINDOW: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub struct SortSpec {
    pub field: String,
    pub descending: bool,
}

/// The fields of a document to return. Names are paths (`price.amount`)
/// and may use `*`; naming an object keeps everything inside it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFilter {
    /// Empty keeps every field that is not excluded.
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl SourceFilter {
    pub fn from_json(value: &Value) -> Result<Self> {
        let bad = || {
            Error::InvalidRequest("[_source] must be true, false, field names, or includes/excludes".into())
        };
        let names = |value: &Value| -> Result<Vec<String>> {
            match value {
                Value::String(name) => Ok(vec![name.clone()]),
                Value::Array(names) => {
                    names.iter().map(|n| n.as_str().map(str::to_owned).ok_or_else(bad)).collect()
                }
                _ => Err(bad()),
            }
        };
        match value {
            Value::Object(options) => {
                let mut filter = Self::default();
                for (key, value) in options {
                    match key.as_str() {
                        "includes" | "include" => filter.includes = names(value)?,
                        "excludes" | "exclude" => filter.excludes = names(value)?,
                        _ => return Err(bad()),
                    }
                }
                Ok(filter)
            }
            other => Ok(Self { includes: names(other)?, excludes: Vec::new() }),
        }
    }

    /// True when every name is a top-level field, so a document can be
    /// filtered without parsing the values it keeps.
    pub fn is_flat(&self) -> bool {
        !self.includes.iter().chain(&self.excludes).any(|pattern| pattern.contains('.'))
    }

    /// Whether a top-level field is kept, for a flat filter.
    pub fn keeps(&self, key: &str) -> bool {
        !self.excludes.iter().any(|pattern| matches(pattern, key))
            && (self.includes.is_empty() || self.includes.iter().any(|pattern| matches(pattern, key)))
    }

    /// The wanted fields of a document given as JSON text.
    pub fn apply_to_text(&self, raw: &str) -> Result<Box<RawValue>> {
        if self.is_flat() {
            return self.pick(&serde_json::from_str(raw).map_err(Error::internal)?);
        }
        // Paths into nested objects need the values parsed.
        let parsed: Value = serde_json::from_str(raw).map_err(Error::internal)?;
        RawValue::from_string(self.apply(&parsed).to_string()).map_err(Error::internal)
    }

    /// For a flat filter: the wanted ones of a document's fields, with their
    /// values as they were written.
    pub(crate) fn pick(&self, fields: &BTreeMap<String, &RawValue>) -> Result<Box<RawValue>> {
        let mut out = String::from("{");
        for (key, value) in fields.iter().filter(|(key, _)| self.keeps(key)) {
            if out.len() > 1 {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(key).map_err(Error::internal)?);
            out.push(':');
            out.push_str(value.get());
        }
        out.push('}');
        RawValue::from_string(out).map_err(Error::internal)
    }

    /// `source` with only the wanted fields.
    pub fn apply(&self, source: &Value) -> Value {
        self.keep(source, "")
    }

    fn keep(&self, value: &Value, prefix: &str) -> Value {
        let Value::Object(object) = value else { return value.clone() };
        let mut out = serde_json::Map::new();
        for (key, inner) in object {
            let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
            if self.excludes.iter().any(|pattern| matches(pattern, &path)) {
                continue;
            }
            // Named itself, or inside something named.
            let wanted = self.includes.is_empty()
                || self.includes.iter().any(|pattern| {
                    matches(pattern, &path)
                        || path.strip_prefix(pattern.as_str()).is_some_and(|rest| rest.starts_with('.'))
                });
            let inside = |pattern: &String| {
                pattern.strip_prefix(path.as_str()).is_some_and(|rest| rest.starts_with('.'))
            };
            let narrowed = self.excludes.iter().any(inside) || (!wanted && self.includes.iter().any(inside));
            if wanted && !narrowed {
                out.insert(key.clone(), inner.clone());
            } else if (wanted || narrowed) && inner.is_object() {
                let kept = self.keep(inner, &path);
                if wanted || kept.as_object().is_some_and(|o| !o.is_empty()) {
                    out.insert(key.clone(), kept);
                }
            } else if wanted {
                out.insert(key.clone(), inner.clone());
            }
        }
        Value::Object(out)
    }
}

/// True when `path` matches `pattern`, where `*` stands for any characters.
fn matches(pattern: &str, path: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or("")) else { return false };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// Elasticsearch's default `track_total_hits`.
pub const DEFAULT_TRACK_TOTAL: u64 = 10_000;

/// How precisely the number of matches must be reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackTotal {
    Exact,
    /// Exact up to this many; beyond it, "at least this many" will do.
    /// Counts that cost nothing extra are still reported exactly.
    UpTo(u64),
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// Query DSL. `None` means match everything.
    pub query: Option<Value>,
    pub from: usize,
    pub size: usize,
    /// `None` sorts by relevance score, descending.
    pub sort: Option<SortSpec>,
    pub aggs: Option<Value>,
    pub include_source: bool,
    /// Which fields of `_source` to return; `None` returns it whole.
    pub source_filter: Option<SourceFilter>,
    pub track_total: TrackTotal,
    /// Fields to return fragments of, with the matched words marked.
    pub highlight: Option<crate::highlight::HighlightSpec>,
    /// Whether to return what is known about a document besides its JSON.
    pub about: bool,
    /// Groups the search is to be counted in.
    pub groups: Vec<String>,
}

/// Groups one search can be counted in.
const MAX_GROUPS: usize = 32;

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: None,
            from: 0,
            size: DEFAULT_SIZE,
            sort: None,
            aggs: None,
            include_source: true,
            source_filter: None,
            track_total: TrackTotal::Exact,
            highlight: None,
            about: false,
            groups: Vec::new(),
        }
    }
}

impl SearchRequest {
    pub fn from_json(body: &Value) -> Result<Self> {
        let bad = |msg: String| Error::InvalidRequest(msg);
        let Some(body) = body.as_object() else {
            return if body.is_null() {
                Ok(Self::default())
            } else {
                Err(bad("search body must be a JSON object".into()))
            };
        };
        // Over HTTP the default is Elasticsearch's: count up to 10,000.
        let mut request = Self { track_total: TrackTotal::UpTo(DEFAULT_TRACK_TOTAL), ..Self::default() };
        for (key, value) in body {
            match key.as_str() {
                "query" => request.query = Some(value.clone()),
                "from" | "size" => {
                    let n = value
                        .as_u64()
                        .ok_or_else(|| bad(format!("[{key}] must be a non-negative integer")))?
                        as usize;
                    if key == "from" { request.from = n } else { request.size = n }
                }
                "sort" => request.sort = parse_sort(value)?,
                "aggs" | "aggregations" => request.aggs = Some(value.clone()),
                "_source" => match value {
                    Value::Bool(include) => request.include_source = *include,
                    other => request.source_filter = Some(SourceFilter::from_json(other)?),
                },
                "track_total_hits" => {
                    request.track_total = match (value.as_bool(), value.as_u64()) {
                        (Some(true), _) => TrackTotal::Exact,
                        (Some(false), _) => TrackTotal::UpTo(0),
                        (_, Some(limit)) => TrackTotal::UpTo(limit),
                        _ => return Err(bad("[track_total_hits] must be true, false or a count".into())),
                    }
                }
                "highlight" => request.highlight = Some(crate::highlight::HighlightSpec::from_json(value)?),
                "stats" => {
                    let names = value.as_array().filter(|names| names.len() <= MAX_GROUPS);
                    let names = names.and_then(|names| {
                        names.iter().map(|name| name.as_str().map(str::to_string)).collect()
                    });
                    request.groups = names.ok_or_else(|| {
                        bad(format!("[stats] must be a list of at most {MAX_GROUPS} names"))
                    })?;
                }
                "timeout" | "version" | "explain" => {}
                other => return Err(bad(format!("unsupported search option [{other}]"))),
            }
        }
        if request.from + request.size > MAX_RESULT_WINDOW {
            return Err(bad(format!(
                "from + size must be at most {MAX_RESULT_WINDOW}, got {}",
                request.from + request.size
            )));
        }
        Ok(request)
    }

    /// True when the query matches every document.
    pub fn is_match_all(&self) -> bool {
        match &self.query {
            None => true,
            Some(q) => q.as_object().is_some_and(|o| o.len() == 1 && o.contains_key("match_all")),
        }
    }
}

fn parse_sort(value: &Value) -> Result<Option<SortSpec>> {
    let bad = |msg: String| Error::InvalidRequest(msg);
    let one = match value {
        Value::Array(items) => match items.as_slice() {
            [] => return Ok(None),
            [one] => one,
            _ => return Err(bad("sorting by more than one key is not supported yet".into())),
        },
        other => other,
    };
    let (field, order) = match one {
        Value::String(field) => (field.clone(), None),
        Value::Object(object) if object.len() == 1 => {
            let (field, spec) = object.iter().next().expect("length checked");
            let order = match spec {
                Value::String(order) => Some(order.as_str()),
                Value::Object(options) => options.get("order").and_then(Value::as_str),
                _ => return Err(bad(format!("invalid sort specification for [{field}]"))),
            };
            (field.clone(), order)
        }
        other => return Err(bad(format!("invalid sort specification {other}"))),
    };
    let descending = match order {
        // Elasticsearch defaults: score descending, fields ascending.
        None => field == "_score",
        Some(o) if o.eq_ignore_ascii_case("desc") => true,
        Some(o) if o.eq_ignore_ascii_case("asc") => false,
        Some(o) => return Err(bad(format!("sort order must be asc or desc, got [{o}]"))),
    };
    if field == "_score" {
        if !descending {
            return Err(bad("sorting by ascending _score is not supported".into()));
        }
        return Ok(None);
    }
    Ok(Some(SortSpec { field, descending }))
}

#[derive(Debug)]
pub struct Hit {
    /// The index the document is in.
    pub index: String,
    pub id: String,
    pub score: Option<f32>,
    /// The original document JSON, passed through without re-parsing.
    pub source: Option<Box<RawValue>>,
    pub sort: Option<Value>,
    /// Field name to marked fragments, when the request asked for them.
    pub highlight: Option<Value>,
    /// If the request asked for it.
    pub about: Option<About>,
}

/// What is known about a document besides its JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    pub version: u64,
    pub seq_no: u64,
    pub routing: Option<String>,
    /// Fields with values that could not be indexed.
    pub ignored: Vec<String>,
}

/// What it cost to answer, for logs and benchmarks.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct SearchStats {
    pub splits_total: usize,
    /// Splits skipped using manifest metadata alone.
    pub splits_pruned: usize,
    pub splits_searched: usize,
    /// Splits opened from the bucket for this request (not already cached).
    pub splits_opened: usize,
}

#[derive(Debug)]
pub struct SearchResponse {
    pub took: Duration,
    pub total: u64,
    /// True when counting stopped early: there are at least `total` matches.
    pub total_is_lower_bound: bool,
    pub max_score: Option<f32>,
    pub hits: Vec<Hit>,
    pub aggregations: Option<Value>,
    pub stats: SearchStats,
}

impl SearchResponse {
    pub fn to_json(&self, index: &str) -> Value {
        let hits: Vec<Value> = self
            .hits
            .iter()
            .map(|hit| {
                let index = if hit.index.is_empty() { index } else { &hit.index };
                let mut out = json!({ "_index": index, "_id": hit.id, "_score": hit.score });
                if let Some(source) = &hit.source {
                    out["_source"] = serde_json::to_value(source).unwrap_or(Value::Null);
                }
                if let Some(sort) = &hit.sort {
                    out["sort"] = json!([sort]);
                }
                if let Some(highlight) = &hit.highlight {
                    out["highlight"] = highlight.clone();
                }
                out
            })
            .collect();
        let mut out = json!({
            "took": self.took.as_millis() as u64,
            "timed_out": false,
            "_shards": {
                "total": self.stats.splits_total,
                "successful": self.stats.splits_total,
                "skipped": self.stats.splits_pruned,
                "failed": 0,
            },
            "hits": {
                "total": {
                    "value": self.total,
                    "relation": if self.total_is_lower_bound { "gte" } else { "eq" },
                },
                "max_score": self.max_score,
                "hits": hits,
            },
        });
        if let Some(aggregations) = &self.aggregations {
            out["aggregations"] = aggregations.clone();
        }
        out
    }
}
