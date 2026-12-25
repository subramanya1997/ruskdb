//! Which indexes can have something for a filter.

use ruskdb_common::{Kind, Result};
use ruskdb_split::MappedField;
use serde_json::{Map, Value, json};
use tantivy::query::{AllQuery, EmptyQuery};

use super::failures::Stop;
use super::{Moment, Part, SearchService};
use crate::query::constant::ConstantQuery;
use crate::query::{Occasion, QueryBuilder};
use crate::request::{RuntimeMappings, SearchRequest, TrackTotal};

/// What a filter lets through of an index, as far as that can be told
/// without a look at its documents.
#[derive(Debug, Clone, PartialEq)]
enum Chance {
    Nothing,
    Everything,
    /// Something, if there is anything within these ranges of time.
    Perhaps(Option<Value>),
}

use Chance::{Everything, Nothing, Perhaps};

impl Chance {
    fn ranges(&self) -> Option<&Value> {
        match self {
            Perhaps(ranges) => ranges.as_ref(),
            Nothing | Everything => None,
        }
    }

    /// Of a filter, given what each clause that holds no others lets through.
    fn of(dsl: &Value, clause: &impl Fn(&str, &Value) -> Self) -> Self {
        let only = dsl.as_object().filter(|dsl| dsl.len() == 1).and_then(|dsl| dsl.iter().next());
        let Some((kind, body)) = only else { return Perhaps(None) };
        let inner = |name: &str| body.get(name).map_or(Perhaps(None), |dsl| Self::of(dsl, clause));
        match kind.as_str() {
            "bool" => Self::of_bool(body, clause),
            "boosting" => inner("positive"),
            "constant_score" => inner("filter"),
            // Documents may be left out for their scores.
            "function_score" => match inner("query") {
                Everything => Perhaps(None),
                other => other,
            },
            kind => clause(kind, dsl),
        }
    }

    fn of_bool(body: &Value, clause: &impl Fn(&str, &Value) -> Self) -> Self {
        let clauses = |kind: &str| -> Vec<Self> {
            match body.get(kind) {
                Some(Value::Array(clauses)) => clauses.iter().map(|dsl| Self::of(dsl, clause)).collect(),
                Some(dsl) => vec![Self::of(dsl, clause)],
                None => Vec::new(),
            }
        };
        let required = [clauses("must"), clauses("filter")].concat();
        let (barred, mut choice) = (clauses("must_not"), clauses("should"));
        let had_choice = !choice.is_empty();
        choice.retain(|chance| *chance != Nothing);
        if required.contains(&Nothing)
            || barred.contains(&Everything)
            || (required.is_empty() && had_choice && choice.is_empty())
        {
            return Nothing;
        }
        let is_plain = body.get("minimum_should_match").is_none();
        if is_plain
            && required.iter().all(|chance| *chance == Everything)
            && barred.iter().all(|chance| *chance == Nothing)
            && (!had_choice || choice.contains(&Everything))
        {
            return Everything;
        }
        let mut ranges = Map::new();
        let all: Vec<&Value> = required.iter().filter_map(Self::ranges).collect();
        if !all.is_empty() {
            ranges.insert("filter".into(), json!(all));
        }
        // One of them has to match only if nothing else does.
        let any: Vec<&Value> = choice.iter().filter_map(Self::ranges).collect();
        if required.is_empty() && !any.is_empty() && any.len() == choice.len() {
            ranges.insert("should".into(), json!(any));
        }
        Perhaps((!ranges.is_empty()).then(|| json!({ "bool": ranges })))
    }

    /// Of a clause that holds no others. Those on a field that the index does
    /// not have, or has one value for, are settled, and so are ranges of time
    /// once somebody looks. Anything else may match, as in Elasticsearch.
    fn of_clause(kind: &str, dsl: &Value, builder: &QueryBuilder, occasion: &Occasion) -> Self {
        let field = || dsl[kind].as_object()?.keys().find(|key| !matches!(key.as_str(), "boost" | "_name"));
        let is_date = |field: &MappedField| matches!(field.kind, Kind::Date | Kind::DateNanos);
        let asked = if kind == "exists" { dsl[kind]["field"].as_str() } else { field().map(String::as_str) };
        // Documents have nothing of what their nested objects have, but
        // Elasticsearch does not tell the two apart here.
        let around = |name| Some((name, builder.mapper().level_around(builder.mapper().own_name(name))?));
        if let Some((name, level)) = asked.and_then(around)
            && let Some(field) = level.mapper.mapped(name)
        {
            let within = || json!({ "nested": { "path": *level.path, "query": dsl } });
            return Perhaps((kind == "range" && is_date(field)).then(within));
        }
        let is_settled = match kind {
            "range" => {
                let mapped = field().and_then(|name| builder.mapper().mapped(name));
                // Finding out about these would take a script.
                if mapped.is_some_and(|field| field.runtime.is_some()) {
                    return Perhaps(None);
                }
                if mapped.is_some_and(is_date) {
                    return Perhaps(Some(dsl.clone()));
                }
                true
            }
            "match" => field().is_some_and(|name| builder.is_constant(name)),
            "exists" | "fuzzy" | "ids" | "match_all" | "match_none" | "prefix" | "term" | "terms"
            | "wildcard" => true,
            _ => false,
        };
        let Some(Ok(built)) = is_settled.then(|| builder.build_on(dsl, occasion)) else {
            return Perhaps(None);
        };
        let scored = built.query.downcast_ref::<ConstantQuery>();
        match scored.map_or(&*built.query, ConstantQuery::inner) {
            query if query.is::<EmptyQuery>() => Nothing,
            query if query.is::<AllQuery>() => Everything,
            _ => Perhaps(None),
        }
    }
}

impl SearchService {
    /// Leaves out the indexes that can have nothing for a filter.
    pub(super) async fn possible(
        &self,
        parts: Vec<Part>,
        filter: &Value,
        runtime: Option<&RuntimeMappings>,
    ) -> Result<Vec<Part>> {
        let request = |query: Value| SearchRequest {
            query: Some(query),
            size: 0,
            terminate_after: Some(1),
            runtime_mappings: runtime.cloned(),
            track_total: TrackTotal::Exact,
            ..SearchRequest::default()
        };
        let mut possible = Vec::with_capacity(parts.len());
        for part in parts {
            let ctx = self.context_with(&part.manifest, runtime).await?;
            let other_names = self.other_names(&part.manifest, std::iter::once(filter)).await?;
            let occasion = Occasion { other_names, ..Occasion::now() };
            // The whole filter has to make sense. If it does not for the
            // fields of an index, searching that will tell.
            match ctx.builder.build_on(filter, &occasion).map_err(Stop::of_query) {
                Ok(_) => {}
                Err(Stop::Request(error)) => return Err(error),
                Err(Stop::Index(_)) => {
                    possible.push(part);
                    continue;
                }
            }
            let of_clause = |kind: &str, dsl: &Value| Chance::of_clause(kind, dsl, &ctx.builder, &occasion);
            let found = match Chance::of(filter, &of_clause) {
                Nothing => false,
                Everything | Perhaps(None) => true,
                Perhaps(Some(ranges)) => {
                    let part = std::slice::from_ref(&part);
                    self.search_in(part, &request(ranges), Moment::begin()).await?.total > 0
                }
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
    use ruskdb_common::{CURRENT_FORMAT, IndexConfig, MODE_FIELD, Mapping};

    use super::*;

    #[test]
    fn a_filter_is_settled_by_what_is_the_same_for_all_documents() {
        let mapping = json!({ "properties": { "k": { "type": "keyword" }, "n": { "type": "long" }, "t": { "type": "date" }, "o": { "type": "nested", "properties": { "k": { "type": "keyword" }, "t": { "type": "date" } } } }, "runtime": { "made": { "type": "date" } } });
        let mapping = Mapping::from_request(&mapping).unwrap();
        let config =
            IndexConfig { format: CURRENT_FORMAT, name: "a".into(), mapping, ..IndexConfig::default() };
        let builder = QueryBuilder::for_index(&config).unwrap();
        let occasion = Occasion { other_names: [("of-a".to_string(), false)].into(), ..Occasion::now() };
        let of =
            |dsl: Value| Chance::of(&dsl, &|kind, dsl| Chance::of_clause(kind, dsl, &builder, &occasion));
        let any = |clauses: Value| json!({ "bool": { "should": clauses } });
        let time = || json!({ "range": { "t": { "gte": 1 } } });
        let word = || json!({ "term": { "k": "x" } });
        let (all, none) =
            (|| json!({ "term": { MODE_FIELD: "standard" } }), || json!({ "term": { "other": 1 } }));

        for dsl in [
            none(),
            json!({ "terms": { MODE_FIELD: ["logsdb"] } }),
            json!({ "prefix": { "_index": "b" } }),
            json!({ "range": { "other": { "gte": 1 } } }),
            json!({ "exists": { "field": "other" } }),
            json!({ "term": { "o.other": 1 } }),
            json!({ "bool": { "must": [time(), none()] } }),
            json!({ "bool": { "must_not": all(), "filter": word() } }),
            any(json!([none(), { "match_none": {} }])),
            json!({ "constant_score": { "filter": none() } }),
            json!({ "function_score": { "query": { "boosting": { "positive": none(), "negative": all() } } } }),
        ] {
            assert_eq!(of(dsl.clone()), Nothing, "{dsl}");
        }
        for dsl in [
            all(),
            json!({ "bool": {} }),
            json!({ "match": { "_index": "a" } }),
            json!({ "term": { "_index": "of-a" } }),
            json!({ "bool": { "must_not": [none()], "should": [word(), all()] } }),
        ] {
            assert_eq!(of(dsl.clone()), Everything, "{dsl}");
        }
        for dsl in [
            word(),
            json!({ "range": { "n": { "gte": 1 } } }),
            json!({ "match": { "other": "x" } }),
            json!({ "range": { "made": { "gte": 1 } } }),
            json!({ "exists": { "field": "made" } }),
            json!({ "exists": { "field": "o.k" } }),
            json!({ "term": { "o.k": "x" } }),
            json!({ "bool": { "must_not": [word(), time()] } }),
            any(json!([time(), word()])),
            json!({ "function_score": { "query": all(), "min_score": 9 } }),
        ] {
            assert_eq!(of(dsl.clone()), Perhaps(None), "{dsl}");
        }
        assert_eq!(of(time()), Perhaps(Some(time())));
        let time_of_object = json!({ "range": { "o.t": { "gte": 1 } } });
        let within = json!({ "nested": { "path": "o", "query": time_of_object } });
        assert_eq!(of(time_of_object), Perhaps(Some(within)));
        let both = json!({ "bool": { "must": [word(), time()], "filter": all(), "should": [time()] } });
        assert_eq!(of(both), Perhaps(Some(json!({ "bool": { "filter": [time()] } }))));
        assert_eq!(of(any(json!([time(), none(), time()]))), Perhaps(Some(any(json!([time(), time()])))));
    }

    #[test]
    fn what_makes_no_sense_may_match() {
        for odd in
            [json!(null), json!([]), json!({}), json!({ "constant_score": 7 }), json!({ "a": 1, "b": 2 })]
        {
            assert_eq!(Chance::of(&odd, &|_, _| Nothing), Perhaps(None), "{odd}");
        }
    }
}
