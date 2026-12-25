//! What some aggregations need for an answer besides what the search has
//! found, and what is known only once all parts of it are joined: counts
//! among other documents than those the query matches, which takes a second
//! search, and the sources of documents that others compute with.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;

use super::Request;
use super::bucket::significant::{Count, Known, Wanted};
use super::metric::top::{Address, Found};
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
pub(crate) struct Comparison {
    pub known: HashMap<usize, Known>,
    pub loaded: Loaded,
}

/// Documents as aggregations show them, by the number of the aggregation.
#[derive(Clone, Default)]
pub(crate) struct Loaded {
    /// Each with the bytes of its source.
    pub hits: HashMap<(usize, Address), (Arc<Value>, usize)>,
    /// The bytes of all of them.
    pub held: usize,
}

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

impl Level {
    /// The aggregations that return documents and have others compute with
    /// what is in their sources.
    pub fn read_by_source(&self, numbers: &mut Vec<usize>) {
        for path in self.pipelines.iter().flat_map(|pipeline| pipeline.what.paths()) {
            if !path.property.as_deref().is_some_and(is_of_source) {
                continue;
            }
            let (mut level, mut last) = (self, None);
            for (name, _) in &path.steps {
                last = level.aggs.iter().find(|agg| agg.name == *name);
                let Some(agg) = last else { break };
                level = &agg.subs;
            }
            numbers.extend(last.filter(|agg| agg.what.section().is_some()).map(|agg| agg.number));
        }
        self.aggs.iter().for_each(|agg| agg.subs.read_by_source(numbers));
    }
}

impl Request {
    /// The documents whose sources have to be there before the aggregations
    /// can be finished.
    pub fn read_first(&self, parts: &[Partial]) -> Result<BTreeMap<usize, Vec<Found>>> {
        let mut wanted: BTreeMap<usize, Vec<Found>> = BTreeMap::new();
        if self.read_by_source.is_empty() {
            return Ok(wanted);
        }
        self.level.each_part(parts, &mut |agg, part| {
            if let (Partial::Top(top), Some(section)) = (part, agg.what.section())
                && self.read_by_source.contains(&agg.number)
            {
                // There may be only one, or it is an error.
                let first = top.found.iter().skip(section.from).take(section.size.min(1));
                wanted.entry(agg.number).or_default().extend(first.cloned());
            }
            Ok(())
        })?;
        Ok(wanted)
    }
}

/// Whether a path ends in something out of the source of a document.
fn is_of_source(property: &str) -> bool {
    property.split('.').next().is_some_and(|first| first.eq_ignore_ascii_case("_source"))
}

impl Comparison {
    /// Takes in what the indexes have found for `lookup`.
    pub fn add(&mut self, lookup: &Lookup, sets: Vec<Vec<Partial>>) -> Result<()> {
        let part = lookup.request.merge(sets)?.pop().unwrap_or(Partial::Nothing);
        self.known.insert(lookup.number, Known::new(part));
        Ok(())
    }
}
