//! Whether documents match a query, asked for one block after another.

use ruskdb_common::Result;
use ruskdb_split::read_error;
use serde_json::Value;
use tantivy::query::{AllQuery, EnableScoring, Query, Scorer, Weight};
use tantivy::{DocId, DocSet};

use super::single::empty_query;
use crate::aggs::source::Binding;
use crate::aggs::tree::Segment;
use crate::leaf::SplitStats;
use crate::query::only_why;
use crate::query::scripts::asks_script;
use crate::query::two_steps::Among;

/// A query as part of an aggregation.
pub(crate) struct Matcher {
    query: Box<dyn Query>,
    /// Whether some of its words may be chosen among those of all splits.
    may_choose: bool,
}

/// The same on a segment.
pub(crate) enum Matches {
    All,
    Some(Box<dyn Scorer>),
    /// Found by a script, which is only to see the documents asked about.
    Asked(Among),
}

impl Matcher {
    pub fn bind(dsl: &Value, binding: &Binding<'_>) -> Result<Self> {
        match dsl.as_object().is_some_and(|query| query.is_empty()) {
            true => Err(empty_query()),
            false => {
                let query = binding
                    .root
                    .builder
                    .build_among(binding.ctx.builder.level(), dsl, binding.occasion)
                    .map_err(only_why)?
                    .query;
                Ok(Self { query, may_choose: binding.occasion.together.is_needed() })
            }
        }
    }

    fn weight(&self, split: &SplitStats) -> Result<Box<dyn Weight>> {
        let scoring = EnableScoring::disabled_from_searcher(split.searcher());
        self.query.weight(scoring).map_err(crate::leaf::err)
    }

    /// Has the words chosen, once for all segments.
    pub fn prepare(&self, split: &SplitStats) -> Result<()> {
        if self.may_choose { self.weight(split).map(|_| ()) } else { Ok(()) }
    }

    pub fn open(&self, segment: &Segment<'_>) -> Result<Matches> {
        if self.query.downcast_ref::<AllQuery>().is_some() {
            return Ok(Matches::All);
        }
        let scorer = self.weight(segment.split)?.scorer(segment.reader, 1.0).map_err(read_error)?;
        Ok(match asks_script(&*self.query) {
            true => Matches::Asked(Among::most(scorer)),
            false => Matches::Some(scorer),
        })
    }
}

impl Matches {
    /// Tells for each of these whether it matches. They must not decrease,
    /// neither here nor from call to call.
    #[inline]
    pub fn mark(&mut self, docs: &[DocId], mut with: impl FnMut(usize, bool)) {
        let scorer = match self {
            Matches::All => return (0..docs.len()).for_each(|at| with(at, true)),
            Matches::Asked(among) => {
                return docs.iter().enumerate().for_each(|(at, &doc)| with(at, among.has(doc)));
            }
            Matches::Some(scorer) => scorer,
        };
        let mut next = scorer.doc();
        for (at, &doc) in docs.iter().enumerate() {
            if next < doc {
                // The next one is often the one.
                next = scorer.advance();
                if next < doc {
                    next = scorer.seek(doc);
                }
            }
            with(at, next == doc);
        }
    }
}
