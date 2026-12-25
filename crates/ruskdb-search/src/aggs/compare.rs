//! Counts among other documents than those the query matches, which some
//! aggregations need for an answer. They are known only once all parts of
//! the search are joined, so this takes a second one.

use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;

use super::Request;
use super::bucket::significant::{Count, Known, Wanted};
use super::partial::Partial;
use super::tree::{Agg, Level};

/// A search to make.
pub(crate) struct Lookup {
    /// What the documents have to match, if not all are wanted.
    pub query: Option<Value>,
    pub request: Arc<Request>,
    /// The aggregation it is for.
    number: usize,
}

/// What was found, by number of the aggregation.
#[derive(Default)]
pub(crate) struct Comparison(pub HashMap<usize, Known>);

impl Request {
    /// The searches that take place before the aggregations can be finished,
    /// from what all indexes have found.
    pub fn lookups(&self, parts: &[Partial]) -> Result<Vec<Lookup>> {
        let mut by_agg: Vec<(usize, Wanted)> = Vec::new();
        self.level.each(&mut |agg| by_agg.extend(agg.what.wanted().map(|wanted| (agg.number, wanted))));
        if by_agg.is_empty() {
            return Ok(Vec::new());
        }
        self.level.each_part(parts, &mut |agg, part| match by_agg
            .iter_mut()
            .find(|(number, _)| *number == agg.number)
        {
            Some((_, wanted)) => agg.what.want(part, wanted),
            None => Ok(()),
        })?;
        let lookup = |(number, mut wanted): (usize, Wanted)| {
            wanted.tidy();
            let query = wanted.background.clone();
            let agg = Agg {
                name: String::new(),
                kind: "significant_terms".into(),
                number: 0,
                meta: None,
                what: Box::new(Count(Arc::new(wanted))),
                subs: Level::default(),
            };
            let level = Level { aggs: vec![agg], pipelines: Vec::new() };
            let request = Request { counts_once: true, ..Request::of(level, false) };
            Lookup { query, request: Arc::new(request), number }
        };
        Ok(by_agg.into_iter().map(lookup).collect())
    }
}

impl Comparison {
    /// Takes in what the indexes have found for `lookup`.
    pub fn add(&mut self, lookup: &Lookup, sets: Vec<Vec<Partial>>) -> Result<()> {
        let part = lookup.request.merge(sets)?.pop().unwrap_or(Partial::Nothing);
        self.0.insert(lookup.number, Known::new(part));
        Ok(())
    }
}
