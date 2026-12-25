//! `inner_hits` of `collapse`: more hits of the group each hit stands for.

use std::time::Instant;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::Result;
use serde_json::{Value, json};

use super::{Moment, Part, SearchService};
use crate::request::{Collapse, SearchRequest};
use crate::response::{Hit, InnerResult};

/// Groups looked into at once.
const CONCURRENCY: usize = 8;

impl SearchService {
    pub(super) async fn fill_groups(
        &self,
        parts: &[Part],
        request: &SearchRequest,
        collapse: &Collapse,
        moment: Moment<'_>,
        hits: &mut [Hit],
    ) -> Result<()> {
        let sections = hits.iter().enumerate().flat_map(|(at, hit)| {
            let group = hit.fields.get(&collapse.field).and_then(|values| values.get(0)).cloned();
            collapse.inner_hits.iter().map(move |section| (at, group.clone(), section))
        });
        let searches = sections.map(|(at, group, section)| async move {
            let inner = SearchRequest {
                query: Some(group_query(request, &collapse.field, group)),
                min_score: request.min_score,
                all_or_nothing: request.all_or_nothing,
                ..section.request.clone()
            };
            // Boxed, as this is a search within a search.
            let moment = Moment { started: Instant::now(), after: None, ..moment };
            let found = Box::pin(self.search_in(parts, &inner, moment)).await?;
            let result = InnerResult {
                total: found.total,
                total_as_int: request.total_as_int,
                max_score: found.max_score,
                hits: found.hits,
            };
            Ok::<_, ruskdb_common::Error>((at, section.name.clone(), result))
        });
        let searches: Vec<_> = searches.collect();
        let found: Vec<_> = futures::stream::iter(searches).buffered(CONCURRENCY).try_collect().await?;
        for (at, name, result) in found {
            hits[at].inner.push((name, result));
        }
        Ok(())
    }
}

/// What the documents of a group have in common: they match the request,
/// and have the value of the group or none.
fn group_query(request: &SearchRequest, field: &str, group: Option<Value>) -> Value {
    let mut filter = Vec::from_iter(request.post_filter.clone());
    let mut clauses = json!({});
    match group {
        Some(value) => filter.push(json!({ "term": { field: { "value": value } } })),
        None => clauses["must_not"] = json!([{ "exists": { "field": field } }]),
    }
    if let Some(query) = &request.query {
        clauses["must"] = json!([query]);
    }
    if !filter.is_empty() {
        clauses["filter"] = filter.into();
    }
    json!({ "bool": clauses })
}
