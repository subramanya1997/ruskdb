//! Queries for all words that match a pattern.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use ruskdb_common::Result;
use tantivy::query::{AutomatonWeight, BooleanQuery, EmptyQuery, EnableScoring, Query, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Searcher, SegmentReader, TantivyError, Term};

use super::MAX_CLAUSES;
use super::automaton::Matcher;
use super::constant::ConstantQuery;
use super::distance;
use super::functions::FunctionScoreQuery;
use super::options::failed_to_create;
use super::scripts::ScriptScoreQuery;
use super::telling::Boosted;
use crate::features::FeatureQuery;
use crate::fuzzy::Blended;
use crate::term::CachedTermQuery;
use crate::together::{Choice, Segments, Together};

/// The `rewrite` option: what the words found contribute to the score.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rewrite {
    /// All matches score the same.
    Constant,
    /// The same, but too many words are an error.
    ConstantFew,
    /// Every word scores as if it had been asked for.
    Scored,
    /// So for the first words only.
    Top(usize),
    /// The first words score the same, each.
    TopConstant(usize),
    /// The first words score as if they were equally common.
    TopBlended(usize),
}

impl Rewrite {
    pub fn parse(text: Option<String>) -> Result<Option<Self>> {
        let Some(text) = text else { return Ok(None) };
        let top = |prefix: &str| text.strip_prefix(prefix).and_then(|n| n.parse::<usize>().ok());
        let found = match text.as_str() {
            "constant_score" | "constant_score_blended" => Some(Self::Constant),
            "constant_score_boolean" => Some(Self::ConstantFew),
            "scoring_boolean" => Some(Self::Scored),
            _ => (top("top_terms_blended_freqs_").map(Self::TopBlended))
                .or_else(|| top("top_terms_boost_").map(Self::TopConstant))
                .or_else(|| top("top_terms_").map(Self::Top)),
        };
        match found {
            Some(rewrite) => Ok(Some(rewrite)),
            None => Err(failed_to_create(format!("Failed to parse rewrite_method [{text}]"))),
        }
    }

    /// How many words count.
    pub fn limit(self) -> usize {
        match self {
            Self::Top(n) | Self::TopConstant(n) | Self::TopBlended(n) => n.min(MAX_CLAUSES),
            _ => MAX_CLAUSES,
        }
    }
}

/// Documents with a word that `matcher` accepts.
#[derive(Debug, Clone)]
pub(crate) struct PatternQuery {
    field: Field,
    matcher: Arc<Matcher>,
    rewrite: Rewrite,
    /// The words that count, with the documents that hold them.
    chosen: Choice<Vec<(Term, u64)>>,
}

impl PatternQuery {
    pub fn boxed(
        field: Field,
        matcher: impl Into<Arc<Matcher>>,
        rewrite: Rewrite,
        splits: &Arc<Together>,
    ) -> Box<dyn Query> {
        let matcher = matcher.into();
        match rewrite {
            // All words do.
            Rewrite::Constant => ConstantQuery::boxed(
                Box::new(Self { field, matcher, rewrite, chosen: Choice::default() }),
                1.0,
            ),
            _ => Box::new(Self { field, matcher, rewrite, chosen: splits.choice() }),
        }
    }

    pub fn field(&self) -> Field {
        self.field
    }

    pub fn matcher(&self) -> &Arc<Matcher> {
        &self.matcher
    }

    /// The pattern as it was written.
    pub fn text(&self) -> &str {
        &self.matcher.text
    }

    fn some(&self, searcher: &Searcher) -> tantivy::Result<Box<dyn Query>> {
        let limit = self.rewrite.limit() + 1;
        let words = self.chosen.of(searcher, |segments| words(segments, self.field, &self.matcher, limit))?;
        combined(&words, self.rewrite)
    }
}

/// The words of a field that match, in order and with the documents that
/// hold them, no more than `limit`.
pub(crate) fn words(
    segments: &Segments<'_>,
    field: Field,
    matcher: &Matcher,
    limit: usize,
) -> tantivy::Result<Vec<(Term, u64)>> {
    let mut found: std::collections::BTreeMap<Vec<u8>, u64> = Default::default();
    let first_of = |segment: &SegmentReader| {
        let inverted = segment.inverted_index(field)?;
        let mut stream = inverted.terms().search(matcher).into_stream()?;
        let mut first = Vec::new();
        while first.len() < limit && stream.advance() {
            first.push((stream.key().to_vec(), u64::from(stream.value().doc_freq)));
        }
        Ok(first)
    };
    for (word, held) in segments.each(first_of)?.into_iter().flatten() {
        *found.entry(word).or_default() += held;
    }
    let term = |(word, held): (Vec<u8>, u64)| {
        Some((Term::from_field_text(field, std::str::from_utf8(&word).ok()?), held))
    };
    Ok(found.into_iter().take(limit).filter_map(term).collect())
}

/// How many documents hold the most common of the words that match, or one
/// that is about as common.
pub(crate) fn most_common(segments: &Segments<'_>, field: Field, matcher: &Matcher) -> tantivy::Result<u64> {
    /// Of a segment only so many words are remembered.
    const FEW: usize = 32;
    let most_of = |segment: &SegmentReader| {
        let inverted = segment.inverted_index(field)?;
        let mut stream = inverted.terms().search(matcher).into_stream()?;
        let mut most: BinaryHeap<Reverse<(u32, Vec<u8>)>> = BinaryHeap::new();
        while stream.advance() {
            let held = stream.value().doc_freq;
            if most.len() == FEW {
                match most.peek() {
                    Some(Reverse((least, _))) if *least < held => most.pop(),
                    _ => continue,
                };
            }
            most.push(Reverse((held, stream.key().to_vec())));
        }
        Ok(most.into_vec())
    };
    let mut held: HashMap<Vec<u8>, u64> = HashMap::new();
    for Reverse((documents, word)) in segments.each(most_of)?.into_iter().flatten() {
        *held.entry(word).or_default() += u64::from(documents);
    }
    Ok(held.into_values().max().unwrap_or(0))
}

/// One query for all of some words.
fn combined(words: &[(Term, u64)], rewrite: Rewrite) -> tantivy::Result<Box<dyn Query>> {
    if words.len() > rewrite.limit() && matches!(rewrite, Rewrite::ConstantFew | Rewrite::Scored) {
        return Err(TantivyError::InvalidArgument(format!("maxClauseCount is set to {MAX_CLAUSES}")));
    }
    let words = &words[..words.len().min(rewrite.limit())];
    let most_common = words.iter().map(|(_, held)| *held).max().unwrap_or(0);
    let each = words.iter().map(|(term, _)| {
        let word = CachedTermQuery::boxed(term.clone(), IndexRecordOption::WithFreqs);
        match rewrite {
            Rewrite::TopConstant(_) => ConstantQuery::boxed(word, 1.0),
            Rewrite::TopBlended(_) => Blended::boxed(term.field(), word, most_common),
            _ => word,
        }
    });
    let each: Vec<Box<dyn Query>> = each.collect();
    let any: Box<dyn Query> =
        if each.is_empty() { Box::new(EmptyQuery) } else { Box::new(BooleanQuery::union(each)) };
    Ok(if rewrite == Rewrite::ConstantFew { ConstantQuery::boxed(any, 1.0) } else { any })
}

impl Query for PatternQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let all = || Box::new(AutomatonWeight::<Matcher>::new(self.field, self.matcher.clone()));
        match (self.rewrite, scoring.searcher()) {
            (Rewrite::Constant, _) | (_, None) => Ok(all()),
            // Which words count matters even if their scores do not.
            (_, Some(searcher)) => self.some(searcher)?.weight(scoring),
        }
    }
}

/// `query` with its scores multiplied.
pub(crate) fn boosted(query: Box<dyn Query>, boost: f32) -> Box<dyn Query> {
    if boost == 1.0 || query.is::<EmptyQuery>() {
        return query;
    }
    // Those of some queries are only in part multiplied by their boost.
    if boost == 0.0 {
        return ConstantQuery::boxed(query, 0.0);
    }
    if let Some(constant) = query.downcast_ref::<ConstantQuery>() {
        return constant.boosted(boost);
    }
    if let Some(features) = query.downcast_ref::<FeatureQuery>() {
        return features.boosted(boost);
    }
    if let Some(boosted) = distance::boosted(&*query, boost) {
        return boosted;
    }
    if let Some(scored) = query.downcast_ref::<FunctionScoreQuery>() {
        return scored.boosted(boost);
    }
    match query.downcast_ref::<ScriptScoreQuery>() {
        Some(scored) => scored.boosted(boost),
        None => Boosted::boxed(query, boost),
    }
}
