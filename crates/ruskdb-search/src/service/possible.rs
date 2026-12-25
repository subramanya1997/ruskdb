//! Which indexes can have something for a filter.

use ruskdb_common::Result;
use serde_json::{Map, Value, json};

use super::failures::Stop;
use super::{Moment, Part, SearchService};
use crate::request::{SearchRequest, TrackTotal};

/// The ranges in a filter and how they are combined, with everything else
/// taken to match. `None` if that leaves nothing to look for.
fn ranges(dsl: &Value) -> Option<Value> {
    let (kind, body) = dsl.as_object().filter(|dsl| dsl.len() == 1)?.iter().next()?;
    match kind.as_str() {
        "range" | "match_none" => Some(dsl.clone()),
        "constant_score" => ranges(body.get("filter")?),
        "bool" => {
            let clauses = |kind: &str| match body.get(kind) {
                Some(Value::Array(clauses)) => clauses.iter().collect(),
                Some(clause) => vec![clause],
                None => Vec::new(),
            };
            let all: Vec<Value> =
                [clauses("must"), clauses("filter")].concat().into_iter().filter_map(ranges).collect();
            let should = clauses("should");
            let any: Vec<Value> = should.iter().filter_map(|clause| ranges(clause)).collect();
            // One of them has to match only if nothing else does.
            let needed = body.get("must").is_none()
                && body.get("filter").is_none()
                && body.get("minimum_should_match").is_none()
                && any.len() == should.len()
                && !any.is_empty();
            let mut out = Map::new();
            if !all.is_empty() {
                out.insert("filter".into(), json!(all));
            }
            if needed {
                out.insert("should".into(), json!(any));
            }
            (!out.is_empty()).then(|| json!({ "bool": out }))
        }
        _ => None,
    }
}

impl SearchService {
    /// Leaves out the indexes that have nothing within the ranges of a
    /// filter. Its other clauses are not looked at, as in Elasticsearch.
    pub(super) async fn possible(&self, parts: Vec<Part>, filter: &Value) -> Result<Vec<Part>> {
        let request = |query: &Value| SearchRequest {
            query: Some(query.clone()),
            size: 0,
            terminate_after: Some(1),
            track_total: TrackTotal::Exact,
            ..SearchRequest::default()
        };
        let ranges = ranges(filter);
        let mut possible = Vec::with_capacity(parts.len());
        for part in parts {
            // The whole filter has to make sense. If it does not for the
            // fields of an index, searching that will tell.
            match self.context(&part.manifest)?.builder.build(filter).map_err(Stop::of_query) {
                Ok(_) => {}
                Err(Stop::Request(error)) => return Err(error),
                Err(Stop::Index(_)) => {
                    possible.push(part);
                    continue;
                }
            }
            let found = match &ranges {
                Some(ranges) => {
                    let part = std::slice::from_ref(&part);
                    self.search_in(part, &request(ranges), Moment::begin()).await?.total > 0
                }
                None => true,
            };
            if found {
                possible.push(part);
            }
        }
        Ok(possible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ranges_count() {
        let range = json!({ "range": { "t": { "gte": 1 } } });
        let term = json!({ "term": { "a": 1 } });
        assert_eq!(ranges(&range), Some(range.clone()));
        assert_eq!(ranges(&term), None);
        assert_eq!(ranges(&json!({ "bool": { "must": [term], "must_not": range } })), None);
        let both = json!({ "bool": { "must": [term, range], "should": [range] } });
        assert_eq!(ranges(&both), Some(json!({ "bool": { "filter": [range] } })));
        let either = json!({ "bool": { "should": [range, range] } });
        assert_eq!(ranges(&either), Some(either.clone()));
        assert_eq!(ranges(&json!({ "bool": { "should": [range, term] } })), None);
        for odd in [json!(null), json!([]), json!({}), json!({ "bool": 1 }), json!({ "constant_score": 7 })] {
            assert_eq!(ranges(&odd), None);
        }
    }
}
