//! Clauses on the sequence numbers of documents. No column has them as they
//! are: a split knows the first number of each of its commits, and a document
//! its place in one.

use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use serde_json::Value;
use tantivy::query::{
    BitSetDocSet, ConstScorer, EmptyQuery, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::{BitSet, DocId, DocSet, Score, SegmentReader};

use super::Building;
use super::constant::no_match;
use super::mishap::Mishap;
use super::options::{failed_to_create, not_a_number, scalar_text, uncreated};
use crate::scripts::{Numbered, SEQ_NO};

/// Documents that are looked at before looking whether there is time left.
const AT_ONCE: usize = 1 << 20;

#[derive(Debug, Clone)]
struct SequenceQuery {
    numbers: Numbered,
    /// In ascending order, without any in common.
    wanted: Arc<[RangeInclusive<u64>]>,
    mishap: Mishap,
}

impl Query for SequenceQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for SequenceQuery {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let error = |error: Error| tantivy::TantivyError::InternalError(error.to_string());
        let numbers = self.numbers.on(segment).map_err(error)?;
        let mut set = BitSet::with_max_value(segment.max_doc());
        if let [first, .., last] | [first @ last] = &*self.wanted {
            let (all, end) = (*first.start()..=*last.end(), segment.max_doc());
            let is_wanted = |doc: &DocId| {
                let number = numbers.get(*doc);
                let after = self.wanted.partition_point(|some| *some.start() <= number);
                after.checked_sub(1).is_some_and(|n| self.wanted[n].contains(&number))
            };
            let mut found = Vec::new();
            for start in (0..end).step_by(AT_ONCE).take_while(|_| !self.mishap.is_due()) {
                let docs = start..end.min(start.saturating_add(AT_ONCE as DocId));
                numbers.numbers.find(&all, docs, &mut found);
                let sure = self.wanted.len() == 1;
                for doc in found.drain(..).filter(|doc| sure || is_wanted(doc)) {
                    set.insert(doc);
                }
            }
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(set), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(segment, 1.0)?;
        match scorer.doc() == doc || scorer.seek(doc) == doc {
            true => Ok(Explanation::new("has a sequence number that is looked for", 1.0)),
            false => Err(no_match(doc)),
        }
    }
}

/// A sequence number to look for.
fn number(value: &Value) -> Result<i64> {
    match value.as_f64() {
        Some(double) if double.fract() != 0.0 => {
            Err(failed_to_create(format!("Value [{value}] has a decimal part")))
        }
        Some(double) => Ok(value.as_i64().unwrap_or(double as i64)),
        None => {
            let text = scalar_text(value)?;
            text.parse().map_err(|_| match not_a_number(&text) {
                Error::Problem(why) => uncreated(*why),
                other => other,
            })
        }
    }
}

impl Building<'_> {
    /// Documents with one of these sequence numbers.
    pub(super) fn numbered(&self, values: &[Value]) -> Result<Box<dyn Query>> {
        let mut wanted = values.iter().map(number).collect::<Result<Vec<_>>>()?;
        wanted.sort_unstable();
        let mut ranges: Vec<RangeInclusive<u64>> = Vec::new();
        for one in wanted.into_iter().filter_map(|one| u64::try_from(one).ok()) {
            match ranges.last_mut() {
                Some(last) if one <= last.end().saturating_add(1) => *last = *last.start()..=one,
                _ => ranges.push(one..=one),
            }
        }
        self.sequence(ranges)
    }

    /// Documents with a sequence number between two.
    pub(super) fn numbered_between(
        &self,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
    ) -> Result<Box<dyn Query>> {
        let least = match lower {
            Bound::Included(value) => Some(number(value)?),
            Bound::Excluded(value) => number(value)?.checked_add(1),
            Bound::Unbounded => Some(0),
        };
        let most = match upper {
            Bound::Included(value) => Some(number(value)?),
            Bound::Excluded(value) => number(value)?.checked_sub(1),
            Bound::Unbounded => Some(i64::MAX),
        };
        let range = least.zip(most).filter(|(least, most)| *most >= 0 && least <= most);
        let range = range.map(|(least, most)| least.max(0) as u64..=most as u64);
        self.sequence(range.into_iter().collect())
    }

    fn sequence(&self, wanted: Vec<RangeInclusive<u64>>) -> Result<Box<dyn Query>> {
        let numbers = Numbered::of(SEQ_NO, self.index.fields(), self.occasion).map_err(uncreated)?;
        Ok(match numbers.filter(|_| !wanted.is_empty()) {
            None => Box::new(EmptyQuery),
            Some(numbers) => {
                let mishap = self.occasion.mishap.clone();
                self.index.unweighed(Box::new(SequenceQuery { numbers, wanted: wanted.into(), mishap }))
            }
        })
    }
}
