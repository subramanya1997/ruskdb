//! What an index has to say about tokens before a query for them is made:
//! how frequent they are, and what weights are usual.

use std::sync::Arc;

use rayon::ThreadPool;
use rayon::prelude::*;
use ruskdb_common::{Pruning, Result};
use ruskdb_split::DocMapper;
use ruskdb_split::features::{WeightsFile, weight_of_rank};
use tantivy::query::Bm25StatisticsProvider;
use tantivy::schema::Field;
use tantivy::{Searcher, Term};

use super::bests::Bests;
use crate::leaf::err;
use crate::nested::levels::{OpenLevel, levels_of};
use crate::term::term_info;
use crate::together::Split;

/// What a clause has to know about the index.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ask {
    /// How frequent tokens of a field are.
    Frequencies { field: Arc<str>, tokens: Vec<String> },
    /// What weights a token of it has.
    Weights { field: Arc<str>, token: String },
}

/// The answer, for one split or for all of an index.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Tally {
    /// Documents that have the field.
    docs: u64,
    /// The tokens of all documents, and the most different ones there are in
    /// a segment.
    all: u64,
    different: u64,
    /// Documents that have each of the tokens.
    each: Vec<u64>,
    /// The sum of the ranks of all weights, and how many there are.
    ranks: u64,
    weights: u64,
}

impl Tally {
    /// What is still in the bucket is read by the threads of `pool`.
    pub fn of(split: &Split, mapper: &DocMapper, ask: &Ask, pool: Option<&ThreadPool>) -> Result<Self> {
        let (Ask::Frequencies { field: name, .. } | Ask::Weights { field: name, .. }) = ask;
        if let Some(level) = mapper.level_around(name) {
            // The documents are nested objects, then.
            let levels = levels_of(&split.searcher).map_err(err)?;
            let objects = levels.as_ref().map(|levels| levels.at(&level.path)).transpose()?.flatten();
            let of = |objects: &Arc<OpenLevel>| Self::of(objects.stats.split(), &level.mapper, ask, pool);
            return objects.map_or_else(|| Ok(Self::default()), of);
        }
        let Some(field) = mapper.feature_field(name).map(|field| field.field) else {
            return Ok(Self::default());
        };
        match ask {
            Ask::Frequencies { tokens, .. } => {
                let mut terms: Vec<Term> =
                    tokens.iter().map(|token| Term::from_field_text(field, token)).collect();
                if let Some(system) = mapper.system_fields() {
                    terms.push(Term::from_field_text(system.field_names, name));
                }
                Self::frequencies(split, field, &terms, tokens.len(), pool)
            }
            Ask::Weights { token, .. } => {
                Self::weights(&split.searcher, &Term::from_field_text(field, token))
            }
        }
    }

    /// After the first `tokens` terms comes the name of the field.
    fn frequencies(
        split: &Split,
        field: Field,
        terms: &[Term],
        tokens: usize,
        pool: Option<&ThreadPool>,
    ) -> Result<Self> {
        let mut tally = Self { each: vec![0; tokens], ..Self::default() };
        for segment in split.searcher.segment_readers() {
            let docs = |term: &Term| {
                Ok(term_info(segment, term).map_err(err)?.map_or(0, |place| u64::from(place.doc_freq)))
            };
            let words = segment.inverted_index(field).map_err(err)?;
            tally.different = tally.different.max(words.terms().num_terms() as u64);
            let counts: Vec<u64> = match pool {
                None => terms.iter().map(docs).collect::<Result<_>>()?,
                Some(pool) => pool.install(|| terms.par_iter().map(docs).collect::<Result<_>>())?,
            };
            tally.docs += counts[tokens..].iter().sum::<u64>();
            tally.each.iter_mut().zip(counts).for_each(|(sum, count)| *sum += count);
        }
        // A split may be older than the counting of its words after merges,
        // and have fewer than it should. So many there are at least.
        let least = tally.docs.max(tally.each.iter().sum());
        tally.all = split.total_num_tokens(field).map_err(err)?.max(least);
        Ok(tally)
    }

    fn weights(searcher: &Searcher, term: &Term) -> Result<Self> {
        let mut tally = Self::default();
        for segment in searcher.segment_readers() {
            let Some(place) = term_info(segment, term).map_err(err)? else { continue };
            let Some(file) = WeightsFile::open(segment, term.field())? else { continue };
            let bests = Bests::of(segment, &file, term, &place)?;
            tally.ranks += bests.ranks;
            tally.weights += bests.count;
        }
        Ok(tally)
    }

    /// Takes in what another split of the index says.
    pub fn add(&mut self, other: &Self) {
        self.docs += other.docs;
        self.all += other.all;
        self.different = self.different.max(other.different);
        self.each.resize(self.each.len().max(other.each.len()), 0);
        self.each.iter_mut().zip(&other.each).for_each(|(sum, count)| *sum += count);
        self.ranks += other.ranks;
        self.weights += other.weights;
    }

    /// Which of the tokens it was asked about are worth looking for, by what
    /// they weigh in the query. Those are left out that are in far more
    /// documents than others and count for little.
    pub fn kept(&self, pruning: &Pruning, weights: &[f32]) -> Vec<bool> {
        // In the numbers Elasticsearch uses, as it is a matter of more or
        // less for tokens at the limit.
        let docs = self.docs as f32;
        let average = self.all as f32 / docs / self.different as f32;
        if average.is_nan() || average <= 0.0 {
            return vec![false; weights.len()];
        }
        let best = weights.iter().fold(0.0f32, |best, weight| best.max(*weight));
        let mut each = self.each.iter().copied().chain(std::iter::repeat(0));
        let keep = |weight: &f32| {
            let count = each.next().unwrap_or(0);
            let is_worth_it = count > 0
                && (count as f32 / docs < pruning.frequency * average || *weight > pruning.weight * best);
            is_worth_it != pruning.only_pruned
        };
        weights.iter().map(keep).collect()
    }

    /// The weight that is usual for the token.
    pub fn usual(&self) -> Option<f32> {
        let average = self.ranks.checked_div(self.weights)?;
        Some(weight_of_rank(average as u16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_that_are_everywhere_count_only_if_they_weigh_enough() {
        // Ten tokens a document of a thousand, so one in a hundred has each.
        let split = Tally {
            docs: 1000,
            all: 10_000,
            different: 1000,
            each: vec![10, 500, 500, 0],
            ..Tally::default()
        };
        let mut index = Tally::default();
        index.add(&split);
        index.add(&split);
        let pruning = Pruning { frequency: 5.0, weight: 0.4, only_pruned: false };
        let weights = [0.1, 0.1, 1.0, 1.0];
        assert_eq!(index.kept(&pruning, &weights), [true, false, true, false]);
        let rest = Pruning { only_pruned: true, ..pruning };
        assert_eq!(index.kept(&rest, &weights), [false, true, false, true]);
        assert_eq!(Tally::default().kept(&rest, &weights), [false; 4]);
        assert_eq!(Tally::default().usual(), None);
    }
}
