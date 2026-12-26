//! What a search returns, and how it is written as JSON.

use std::time::Duration;

use ruskdb_common::FailedShard;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::fetch::Sought;
use crate::ranking::SortValue;

#[derive(Debug, Default)]
pub struct Hit {
    /// The index the document is in.
    pub index: String,
    pub id: String,
    /// Which nested object it is, if it is one: the path of the objects and
    /// its place among them, for each level from the outside in.
    pub nested: Vec<(String, u32)>,
    /// The request did not want to know the id.
    pub hide_id: bool,
    pub score: Option<f32>,
    /// The original document JSON, passed through without re-parsing.
    pub source: Option<Box<RawValue>>,
    /// What the hits were sorted by; empty if that was only the score.
    pub sort: Vec<Value>,
    /// Field name to marked fragments, when the request asked for them.
    pub highlight: Option<Value>,
    /// The values of the fields that were asked for.
    pub fields: Map<String, Value>,
    /// Those of them whose values are still to be found in other indexes.
    pub(crate) sought: Vec<Sought>,
    /// Names of the fields with values that were left out of the index.
    pub ignored: Vec<String>,
    /// Those values, if their fields were asked for.
    pub ignored_values: Map<String, Value>,
    pub routing: Option<String>,
    pub version: Option<u64>,
    /// [`UNTOLD`] if the index does not say.
    pub seq_no: Option<i64>,
    /// If the request asked for it.
    pub about: Option<About>,
    /// Names of the queries that matched, or their scores by name.
    pub matched_queries: Option<Value>,
    pub explanation: Option<Value>,
    /// The hits of each `inner_hits` section, by its name.
    pub inner: Vec<(String, InnerResult)>,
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

/// Writes to an index are put in order by the bucket, so no primary ever
/// takes over from another.
const PRIMARY_TERM: u64 = 1;

/// Hits within a hit.
#[derive(Debug, Default)]
pub struct InnerResult {
    pub total: u64,
    /// See [`SearchResponse::total_as_int`].
    pub total_as_int: bool,
    pub max_score: Option<f32>,
    pub hits: Vec<Hit>,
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

#[derive(Debug, Default)]
pub struct SearchResponse {
    pub took: Duration,
    /// The time allowed ran out, so there may be more to find.
    pub timed_out: bool,
    /// Whether looking at a limited number of matches was enough, if there
    /// was a limit.
    pub terminated_early: Option<bool>,
    pub total: u64,
    /// True when counting stopped early: there are at least `total` matches.
    pub total_is_lower_bound: bool,
    /// The request did not want to know the total.
    pub total_untracked: bool,
    /// The total is to be written as a plain number.
    pub total_as_int: bool,
    pub max_score: Option<f32>,
    pub hits: Vec<Hit>,
    pub aggregations: Option<Value>,
    pub suggest: Option<Value>,
    pub profile: Option<Value>,
    /// Indexes that were searched, or were to be.
    pub indexes: usize,
    /// What went wrong in those that could not be searched while others could.
    pub failures: Vec<FailedShard>,
    pub point_in_time: Option<String>,
    pub scroll: Option<String>,
    pub stats: SearchStats,
    /// What the last hit was ranked by.
    pub(crate) last: Option<Vec<SortValue>>,
}

/// How to write a response.
#[derive(Debug, Clone, Default)]
pub struct View {
    /// Sections to add at the end.
    pub more: Vec<(&'static str, Value)>,
}

/// A response in a certain view, ready to be written.
pub struct Viewed<'a> {
    response: &'a SearchResponse,
    view: &'a View,
}

impl SearchResponse {
    pub fn viewed<'a>(&'a self, view: &'a View) -> Viewed<'a> {
        Viewed { response: self, view }
    }

    pub fn to_json(&self) -> Value {
        let text = serde_json::to_string(&self.viewed(&View::default())).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// How the indexes fared, in terms of shards: each index is one.
    pub fn shards(&self) -> Shards<'_> {
        Shards {
            total: self.indexes,
            successful: self.indexes - self.failures.len().min(self.indexes),
            skipped: 0,
            failed: self.failures.len(),
            failures: &self.failures,
        }
    }
}

/// How the indexes of a search fared.
#[derive(serde::Serialize)]
pub struct Shards<'a> {
    total: usize,
    successful: usize,
    skipped: usize,
    failed: usize,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    failures: &'a [FailedShard],
}

/// The part of a response that holds hits.
struct Hits<'a> {
    total: Option<Value>,
    max_score: Option<f32>,
    hits: &'a [Hit],
}

impl Serialize for Hits<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(None)?;
        if let Some(total) = &self.total {
            out.serialize_entry("total", total)?;
        }
        out.serialize_entry("max_score", &self.max_score)?;
        out.serialize_entry("hits", self.hits)?;
        out.end()
    }
}

struct Inner<'a>(&'a [(String, InnerResult)]);

struct Section<'a>(&'a InnerResult);

impl Serialize for Section<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(Some(1))?;
        out.serialize_entry(
            "hits",
            &Hits {
                total: Some(match self.0.total_as_int {
                    true => json!(self.0.total),
                    false => json!({ "value": self.0.total, "relation": "eq" }),
                }),
                max_score: self.0.max_score,
                hits: &self.0.hits,
            },
        )?;
        out.end()
    }
}

impl Serialize for Inner<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(Some(self.0.len()))?;
        for (name, section) in self.0 {
            out.serialize_entry(name, &Section(section))?;
        }
        out.end()
    }
}

/// The sequence number of a document whose index keeps it to itself.
pub(crate) const UNTOLD: i64 = -2;

impl Serialize for Hit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(None)?;
        if self.explanation.is_some() {
            // Where the score comes from.
            out.serialize_entry("_shard", &format!("[{}][0]", self.index))?;
            out.serialize_entry("_node", "ruskdb")?;
        }
        out.serialize_entry("_index", &self.index)?;
        if !self.hide_id {
            out.serialize_entry("_id", &self.id)?;
        }
        if !self.nested.is_empty() {
            let nest = |inner: Value, (field, offset): &(String, u32)| match inner {
                Value::Null => json!({ "field": field, "offset": offset }),
                inner => json!({ "field": field, "offset": offset, "_nested": inner }),
            };
            out.serialize_entry("_nested", &self.nested.iter().rev().fold(Value::Null, nest))?;
        }
        if let Some(version) = self.version {
            out.serialize_entry("_version", &version)?;
        }
        if let Some(seq_no) = self.seq_no {
            out.serialize_entry("_seq_no", &seq_no)?;
            out.serialize_entry("_primary_term", &if seq_no < 0 { 0 } else { PRIMARY_TERM })?;
        }
        out.serialize_entry("_score", &self.score)?;
        if let Some(routing) = &self.routing {
            out.serialize_entry("_routing", routing)?;
        }
        if !self.ignored.is_empty() {
            out.serialize_entry("_ignored", &self.ignored)?;
        }
        if let Some(source) = &self.source {
            out.serialize_entry("_source", source)?;
        }
        if !self.fields.is_empty() {
            out.serialize_entry("fields", &self.fields)?;
        }
        if !self.ignored_values.is_empty() {
            out.serialize_entry("ignored_field_values", &self.ignored_values)?;
        }
        if let Some(highlight) = &self.highlight {
            out.serialize_entry("highlight", highlight)?;
        }
        if !self.sort.is_empty() {
            out.serialize_entry("sort", &self.sort)?;
        }
        if let Some(matched) = &self.matched_queries {
            out.serialize_entry("matched_queries", matched)?;
        }
        if let Some(explanation) = &self.explanation {
            out.serialize_entry("_explanation", explanation)?;
        }
        if !self.inner.is_empty() {
            out.serialize_entry("inner_hits", &Inner(&self.inner))?;
        }
        out.end()
    }
}

impl Serialize for Viewed<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (response, view) = (self.response, self.view);
        let total = match (response.total_untracked, response.total_as_int) {
            (true, true) => Some(json!(-1)),
            (true, false) => None,
            (false, true) => Some(json!(response.total)),
            (false, false) => Some(json!({
                "value": response.total,
                "relation": if response.total_is_lower_bound { "gte" } else { "eq" },
            })),
        };
        let mut out = serializer.serialize_map(None)?;
        if let Some(id) = &response.scroll {
            out.serialize_entry("_scroll_id", id)?;
        }
        if let Some(id) = &response.point_in_time {
            out.serialize_entry("pit_id", id)?;
        }
        out.serialize_entry("took", &(response.took.as_millis() as u64))?;
        out.serialize_entry("timed_out", &response.timed_out)?;
        if let Some(early) = response.terminated_early {
            out.serialize_entry("terminated_early", &early)?;
        }
        out.serialize_entry("_shards", &response.shards())?;
        out.serialize_entry("hits", &Hits { total, max_score: response.max_score, hits: &response.hits })?;
        for (key, section) in [
            ("aggregations", &response.aggregations),
            ("suggest", &response.suggest),
            ("profile", &response.profile),
        ] {
            if let Some(section) = section {
                out.serialize_entry(key, section)?;
            }
        }
        for (key, section) in &view.more {
            out.serialize_entry(key, section)?;
        }
        out.end()
    }
}

/// Several responses, or what went wrong instead, one after the other.
pub struct Responses<'a>(pub &'a [Result<Viewed<'a>, Value>]);

impl Serialize for Responses<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_seq(Some(self.0.len()))?;
        for response in self.0 {
            match response {
                Ok(response) => out.serialize_element(response)?,
                Err(error) => out.serialize_element(error)?,
            }
        }
        out.end()
    }
}

/// A 32 bit number as JSON shows it: with no more digits than it has.
pub(crate) fn single(number: f32) -> Value {
    if !number.is_finite() {
        return Value::Null;
    }
    number.to_string().parse::<f64>().map_or(Value::Null, Value::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_show_the_digits_they_have() {
        assert_eq!(single(0.6747451).to_string(), "0.6747451");
        assert_eq!(single(1.0).to_string(), "1.0");
        assert_eq!(single(f32::NAN), Value::Null);
        let hit = Hit { id: "1".into(), score: Some(0.1), ..Hit::default() };
        assert_eq!(serde_json::to_string(&hit).unwrap(), r#"{"_index":"","_id":"1","_score":0.1}"#);
    }

    #[test]
    fn totals_in_every_view() {
        let mut response = SearchResponse { total: 7, indexes: 2, ..SearchResponse::default() };
        let mut total = |untracked, as_int| {
            (response.total_untracked, response.total_as_int) = (untracked, as_int);
            let view = View { more: vec![("more", json!(1))] };
            let text = serde_json::to_string(&response.viewed(&view)).unwrap();
            let shown: Value = serde_json::from_str(&text).unwrap();
            assert_eq!((&shown["more"], &shown["_shards"]["total"]), (&json!(1), &json!(2)));
            shown["hits"].get("total").cloned()
        };
        assert_eq!(total(false, true), Some(json!(7)));
        assert_eq!(total(false, false), Some(json!({ "value": 7, "relation": "eq" })));
        assert_eq!(total(true, true), Some(json!(-1)));
        assert_eq!(total(true, false), None);
    }
}
