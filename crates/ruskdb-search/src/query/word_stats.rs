//! What `_termStats` tells a script about the words of its query.

use std::collections::BTreeSet;
use std::sync::Arc;

use ruskdb_script::{Summary, TermStats};
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, Occur, Query};
use tantivy::schema::{IndexRecordOption, Type};
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED, Term};

use super::constant::ConstantQuery;
use super::functions::FunctionScoreQuery;
use super::scripts::ScriptScoreQuery;
use super::shingles::ShingledQuery;
use super::similarity::FieldQuery;
use crate::together::Segments;

/// The words of a query, and how common they are.
#[derive(Debug)]
pub(crate) struct Words {
    terms: Vec<Term>,
    doc_freq: Summary,
    total_term_freq: Summary,
}

/// The same words in the documents of a segment.
pub(crate) struct WordsHere {
    words: Arc<Words>,
    postings: Vec<Option<SegmentPostings>>,
    positions: Vec<u32>,
}

fn add(summary: &mut Summary, number: f64) {
    let first = summary.count == 0;
    summary.min = if first { number } else { summary.min.min(number) };
    summary.max = if first { number } else { summary.max.max(number) };
    summary.sum += number;
    summary.count += 1;
}

/// Every word that a match may have been found by.
fn collect(query: &dyn Query, words: &mut BTreeSet<Term>) {
    if let Some(query) = query.downcast_ref::<BooleanQuery>() {
        let wanted = query.clauses().iter().filter(|(occur, _)| *occur != Occur::MustNot);
        wanted.for_each(|(_, clause)| collect(&**clause, words));
    } else if let Some(query) = query.downcast_ref::<ConstantQuery>() {
        collect(query.inner(), words);
    } else if let Some(query) = query.downcast_ref::<FieldQuery>() {
        collect(query.inner(), words);
    } else if let Some(query) = query.downcast_ref::<ShingledQuery>() {
        collect(query.inner(), words);
    } else if let Some(query) = query.downcast_ref::<ScriptScoreQuery>() {
        collect(query.inner(), words);
    } else if let Some(query) = query.downcast_ref::<FunctionScoreQuery>() {
        collect(query.inner(), words);
    } else {
        query.query_terms(&mut |term, _| {
            if term.typ() == Type::Str {
                words.insert(term.clone());
            }
        });
    }
}

/// Moves on to a document, if the word is in there.
fn at(postings: &mut SegmentPostings, doc: DocId) -> Option<&mut SegmentPostings> {
    let is_there = postings.doc() == doc || (postings.doc() < doc && postings.seek(doc) == doc);
    is_there.then_some(postings)
}

fn postings(segment: &SegmentReader, term: &Term) -> tantivy::Result<Option<SegmentPostings>> {
    let option = IndexRecordOption::WithFreqsAndPositions;
    Ok(segment.inverted_index(term.field())?.read_postings(term, option)?)
}

impl Words {
    /// Reads how often each word occurs, so only for scripts that ask.
    pub fn of(
        query: &dyn Query,
        statistics: &dyn Bm25StatisticsProvider,
        segments: &Segments<'_>,
    ) -> tantivy::Result<Self> {
        let mut terms = BTreeSet::new();
        collect(query, &mut terms);
        let (mut doc_freq, mut total_term_freq) = (Summary::default(), Summary::default());
        for term in &terms {
            let total = segments.each(|segment| {
                let mut total = 0;
                let Some(mut postings) = postings(segment, term)? else { return Ok(total) };
                while postings.doc() != TERMINATED {
                    total += u64::from(postings.term_freq());
                    postings.advance();
                }
                Ok(total)
            })?;
            add(&mut doc_freq, statistics.doc_freq(term)? as f64);
            add(&mut total_term_freq, total.into_iter().sum::<u64>() as f64);
        }
        Ok(Self { terms: terms.into_iter().collect(), doc_freq, total_term_freq })
    }

    pub fn on(self: &Arc<Self>, segment: &SegmentReader) -> tantivy::Result<WordsHere> {
        let postings = self.terms.iter().map(|term| postings(segment, term)).collect::<Result<_, _>>()?;
        Ok(WordsHere { words: self.clone(), postings, positions: Vec::new() })
    }
}

impl WordsHere {
    /// About a document that is not before the last one.
    pub fn stats(&mut self, doc: DocId) -> TermStats {
        let Words { terms, doc_freq, total_term_freq } = &*self.words;
        let mut stats = TermStats {
            unique_terms: terms.len() as i32,
            doc_freq: *doc_freq,
            total_term_freq: *total_term_freq,
            ..TermStats::default()
        };
        for postings in &mut self.postings {
            let Some(found) = postings.as_mut().and_then(|postings| at(postings, doc)) else {
                add(&mut stats.term_freq, 0.0);
                continue;
            };
            stats.matched_terms += 1;
            add(&mut stats.term_freq, f64::from(found.term_freq()));
            found.positions(&mut self.positions);
            if self.positions.is_empty() {
                // The field does not keep them.
                (0..found.term_freq()).for_each(|_| add(&mut stats.term_positions, 0.0));
            }
            for position in &self.positions {
                add(&mut stats.term_positions, f64::from(*position) + 1.0);
            }
        }
        stats
    }
}
