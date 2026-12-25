//! Words that count as one.

use std::sync::Arc;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    DisjunctionMaxQuery, EmptyQuery, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, Term};

use super::constant::no_match;
use super::similarity::{FieldStats, Similarity, lengths};
use crate::fuzzy::SameFrequency;
use crate::phrase::catch_up;
use crate::term::{CachedTermQuery, postings};

/// Several words that stand for the same word of a query: its synonyms, or
/// the phrases or prefixes an analyzer emits in its place. They score as if
/// they were one word, which occurs as often as all of them together and is
/// as common as the most common one, as Elasticsearch has it. In indexes of
/// older formats a document scores by the best of them.
#[derive(Debug, Clone)]
pub(crate) struct SameWordQuery {
    terms: Arc<[Term]>,
}

impl SameWordQuery {
    pub fn boxed(terms: Vec<Term>) -> Box<dyn Query> {
        Box::new(Self { terms: terms.into() })
    }

    pub fn terms(&self) -> &[Term] {
        &self.terms
    }

    fn best(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let exact = |term: &Term| CachedTermQuery::boxed(term.clone(), IndexRecordOption::WithFreqs);
        DisjunctionMaxQuery::new(self.terms.iter().map(exact).collect()).weight(scoring)
    }
}

impl Query for SameWordQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            return self.best(scoring);
        };
        let Some(field) = self.terms.first().map(Term::field) else {
            return EmptyQuery.weight(scoring);
        };
        if searcher.schema().get_field("_field_names").is_ok() {
            let stats = FieldStats::new(searcher, statistics_provider, field)?;
            let similarity = Similarity::for_same(&stats, &self.terms)?;
            return Ok(Box::new(SameWordWeight { terms: self.terms.clone(), field, similarity }));
        }
        let mut doc_freq = 0;
        for term in &*self.terms {
            doc_freq = doc_freq.max(statistics_provider.doc_freq(term)?);
        }
        let blended = SameFrequency { inner: statistics_provider, field, doc_freq };
        self.best(EnableScoring::Enabled { searcher, statistics_provider: &blended })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.terms.iter().for_each(|term| visitor(term, false));
    }
}

struct SameWordWeight {
    terms: Arc<[Term]>,
    field: Field,
    similarity: Similarity,
}

impl SameWordWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<SameWordScorer> {
        let mut all = Vec::with_capacity(self.terms.len());
        for term in &*self.terms {
            all.extend(postings(segment, term, IndexRecordOption::WithFreqs)?);
        }
        Ok(SameWordScorer {
            any: AnyOf::new(all),
            lengths: lengths(segment, self.field)?,
            similarity: self.similarity.clone(),
            boost,
        })
    }
}

impl Weight for SameWordWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let scorer = self.open(segment, boost)?;
        Ok(if scorer.doc() == TERMINATED { Box::new(EmptyScorer) } else { Box::new(scorer) })
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.open(segment, 1.0)?;
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(no_match(doc));
        }
        Ok(self.similarity.explain(scorer.lengths.fieldnorm_id(doc), scorer.any.frequency() as Score))
    }
}

struct SameWordScorer {
    any: AnyOf,
    lengths: FieldNormReader,
    similarity: Similarity,
    boost: Score,
}

impl DocSet for SameWordScorer {
    fn advance(&mut self) -> DocId {
        self.any.seek_to(self.any.doc.saturating_add(1))
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.any.seek_to(target)
    }

    fn doc(&self) -> DocId {
        self.any.doc
    }

    fn size_hint(&self) -> u32 {
        self.any.size
    }
}

impl Scorer for SameWordScorer {
    fn score(&mut self) -> Score {
        let length = self.lengths.fieldnorm_id(self.any.doc);
        self.boost * self.similarity.score(length, self.any.frequency() as Score)
    }
}

/// Documents looked at together.
const WINDOW: usize = 4096;

/// The documents that hold any of some words, and how often.
pub(super) struct AnyOf {
    /// Those with documents after the window.
    postings: Vec<SegmentPostings>,
    /// A bit for each document of the window that holds a word.
    held: Box<[u64; WINDOW / 64]>,
    /// How often, only meant where the bit is set.
    frequencies: Box<[u32; WINDOW]>,
    /// The first document of the window.
    start: DocId,
    doc: DocId,
    /// How many there are, at most.
    size: u32,
}

impl AnyOf {
    pub fn new(postings: Vec<SegmentPostings>) -> Self {
        let size = postings.iter().fold(0, |sum: u32, postings| sum.saturating_add(postings.doc_freq()));
        let (held, frequencies) = (Box::new([0; WINDOW / 64]), Box::new([0; WINDOW]));
        let mut any = Self { postings, held, frequencies, start: 0, doc: 0, size };
        any.fill();
        any
    }

    pub fn doc(&self) -> DocId {
        self.doc
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn frequency(&self) -> u32 {
        self.frequencies[(self.doc - self.start) as usize]
    }

    /// Starts a window at the next document there is.
    fn fill(&mut self) {
        self.postings.retain(|postings| postings.doc() != TERMINATED);
        let Some(start) = self.postings.iter().map(|postings| postings.doc()).min() else {
            self.doc = TERMINATED;
            return;
        };
        (self.start, self.doc) = (start, start);
        self.held.fill(0);
        for postings in &mut self.postings {
            let mut doc = postings.doc();
            while ((doc - start) as usize) < WINDOW {
                let at = (doc - start) as usize;
                let (bits, bit) = (&mut self.held[at / 64], 1 << (at % 64));
                let before = if *bits & bit == 0 { 0 } else { self.frequencies[at] };
                self.frequencies[at] = before.saturating_add(postings.term_freq());
                *bits |= bit;
                doc = postings.advance();
            }
        }
    }

    /// The first document at or after `target`, never one before the
    /// current one.
    pub fn seek_to(&mut self, target: DocId) -> DocId {
        if target <= self.doc {
            return self.doc;
        }
        let at = (target - self.start) as usize;
        if at < WINDOW {
            let mut word = at / 64;
            let mut bits = self.held[word] & (u64::MAX << (at % 64));
            loop {
                if bits != 0 {
                    self.doc = self.start + (word * 64) as u32 + bits.trailing_zeros();
                    return self.doc;
                }
                word += 1;
                if word == self.held.len() {
                    break;
                }
                bits = self.held[word];
            }
        } else {
            for postings in &mut self.postings {
                catch_up(postings, target);
            }
        }
        self.fill();
        self.doc
    }
}

#[cfg(test)]
mod tests {
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{Index, TantivyDocument, doc};

    use super::*;

    /// Whatever the order documents are asked for in, over several windows.
    #[test]
    fn finds_every_document_with_any_of_the_words() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("t", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 20_000_000).unwrap();
        // None from 5,000 to 11,000.
        let words = |n: u32| match n {
            5_000..11_000 => vec![],
            _ => [(3, "a"), (7, "b b"), (1_000, "c")].iter().filter(|(k, _)| n.is_multiple_of(*k)).collect(),
        };
        for n in 0..14_000 {
            let text: Vec<&str> = words(n).into_iter().map(|(_, word)| *word).collect();
            writer.add_document(doc!(field => text.join(" "))).unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let [segment] = searcher.segment_readers() else { panic!("one segment") };
        let frequency = |n: u32| words(n).iter().map(|(_, word)| word.split(' ').count() as u32).sum::<u32>();
        for step in [1, 2, 63, 64, 65, 1_500, 4_095, 4_096, 4_097, 9_000] {
            let open = |word| {
                let term = Term::from_field_text(field, word);
                postings(segment, &term, IndexRecordOption::WithFreqs).unwrap().unwrap()
            };
            let mut any = AnyOf::new(["a", "b", "c"].map(open).into());
            let mut target = 0;
            while target < 14_000 {
                let next = (target..14_000).find(|n| frequency(*n) > 0);
                assert_eq!(any.seek_to(target), next.unwrap_or(TERMINATED), "{step} {target}");
                let Some(next) = next else { break };
                assert_eq!(any.frequency(), frequency(next));
                target = next + step;
            }
        }
    }
}
