//! Phrase search whose top hits skip most of the work.
//!
//! Checking a phrase means decoding the positions of every word in every
//! document that contains all of them, which is the bulk of a phrase
//! query's cost. A document's score depends on how often the phrase occurs
//! in it, and that is at most the frequency of its rarest word, which is
//! known before any position is read. So when only the best hits are wanted,
//! a document whose best possible score cannot beat the current k-th hit is
//! passed over without looking at positions. For common words that is nearly
//! every document after the first few.
//!
//! Counting and everything else goes to tantivy's own phrase query, which
//! this wraps; only the top-hits path is replaced, and it produces the same
//! hits and scores.

use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{Bm25Weight, EnableScoring, Explanation, PhraseQuery, Query, Scorer, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use crate::query::similarity::{FieldStats, with_field_stats};

/// An exact phrase (no slop). Terms carry their position in the phrase.
#[derive(Debug, Clone)]
pub(crate) struct PrunedPhraseQuery {
    terms: Vec<(usize, Term)>,
    inner: PhraseQuery,
}

impl PrunedPhraseQuery {
    pub(crate) fn new(terms: Vec<(usize, Term)>) -> Self {
        let inner = PhraseQuery::new_with_offset(terms.clone());
        Self { terms, inner }
    }

    /// The words and how far into the phrase they stand.
    pub(crate) fn terms(&self) -> &[(usize, Term)] {
        &self.terms
    }

    pub(crate) fn phrase(&self) -> &PhraseQuery {
        &self.inner
    }
}

impl Query for PrunedPhraseQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let field = self.terms[0].1.field();
        let bm25 = match enable_scoring {
            EnableScoring::Enabled { searcher, statistics_provider } => {
                let terms: Vec<Term> = self.terms.iter().map(|(_, term)| term.clone()).collect();
                let stats = FieldStats::new(searcher, statistics_provider, field)?;
                Some(Bm25Weight::for_terms(&stats, &terms)?)
            }
            EnableScoring::Disabled { .. } => None,
        };
        let inner = with_field_stats(enable_scoring, field, |scoring| self.inner.weight(scoring))?;
        Ok(Box::new(PrunedPhraseWeight { terms: self.terms.clone(), bm25, inner }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct PrunedPhraseWeight {
    terms: Vec<(usize, Term)>,
    /// The same weight tantivy's phrase scorer uses, so scores agree.
    bm25: Option<Bm25Weight>,
    inner: Box<dyn Weight>,
}

/// Takes being asked for documents it is past, as those that leave out a
/// phrase do. Tantivy's own scorer stops at that in a debug build.
struct Patient(Box<dyn Scorer>);

impl DocSet for Patient {
    fn advance(&mut self) -> DocId {
        self.0.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.0.seek(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        match self.0.doc() {
            doc if doc > target => SeekDangerResult::SeekLowerBound(doc),
            _ => self.0.seek_danger(target),
        }
    }

    fn doc(&self) -> DocId {
        self.0.doc()
    }

    fn size_hint(&self) -> u32 {
        self.0.size_hint()
    }

    fn cost(&self) -> u64 {
        self.0.cost()
    }
}

impl Scorer for Patient {
    fn score(&mut self) -> Score {
        self.0.score()
    }
}

impl Weight for PrunedPhraseWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(Patient(self.inner.scorer(reader, boost)?)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.inner.count(reader)
    }

    fn for_each(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        self.inner.for_each(reader, callback)
    }

    fn for_each_no_score(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        self.inner.for_each_no_score(reader, callback)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let (Some(bm25), false) = (&self.bm25, reader.has_deletes()) else {
            return self.inner.for_each_pruning(threshold, reader, callback);
        };
        let field = self.terms[0].1.field();
        let Some(fieldnorms) = reader.fieldnorms_readers().get_field(field)? else {
            return self.inner.for_each_pruning(threshold, reader, callback);
        };
        let inverted = reader.inverted_index(field)?;
        // A match has every word at (its position in the document) minus
        // (its position in the phrase) equal; shifting by the largest phrase
        // position keeps the numbers non-negative.
        let last = self.terms.iter().map(|(offset, _)| *offset).max().unwrap_or(0);
        let mut words: Vec<(u32, SegmentPostings)> = Vec::with_capacity(self.terms.len());
        for (offset, term) in &self.terms {
            match inverted.read_postings(term, IndexRecordOption::WithFreqsAndPositions)? {
                Some(postings) => words.push(((last - offset) as u32, postings)),
                // A word that never occurs: no phrase can match.
                None => return Ok(()),
            }
        }
        // Lead with the rarest word, so the others are only ever sought.
        words.sort_by_key(|(_, postings)| postings.doc_freq());
        let Some(((lead_shift, lead), others)) = words.split_first_mut() else { return Ok(()) };

        let (mut left, mut right, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
        let mut doc = lead.doc();
        'docs: while doc != TERMINATED {
            let mut rarest = lead.term_freq();
            for (_, other) in others.iter_mut() {
                let at = catch_up(other, doc);
                if at > doc {
                    doc = if at == TERMINATED { TERMINATED } else { catch_up(lead, at) };
                    continue 'docs;
                }
                rarest = rarest.min(other.term_freq());
            }
            // Every word is in `doc`. The phrase occurs at most `rarest`
            // times, and the score only grows with the number of times.
            let norm = fieldnorms.fieldnorm_id(doc);
            if bm25.score(norm, rarest) > threshold {
                lead.positions_with_offset(*lead_shift, &mut left);
                for (shift, other) in others.iter_mut() {
                    if left.is_empty() {
                        break;
                    }
                    other.positions_with_offset(*shift, &mut right);
                    intersect(&left, &right, &mut scratch);
                    std::mem::swap(&mut left, &mut scratch);
                }
                if !left.is_empty() {
                    let score = bm25.score(norm, left.len() as u32);
                    if score > threshold {
                        threshold = callback(doc, score);
                    }
                }
            }
            doc = lead.advance();
        }
        Ok(())
    }
}

/// Moves `postings` to the first document at or after `target`.
///
/// Words common enough to make a phrase query slow sit in neighbouring
/// documents, so the target is usually a step or two ahead; a few steps
/// without arriving means the gap is wide, and then a seek skips blocks.
pub(crate) fn catch_up(postings: &mut SegmentPostings, target: DocId) -> DocId {
    let mut at = postings.doc();
    for _ in 0..6 {
        if at >= target {
            return at;
        }
        at = postings.advance();
    }
    if at < target { postings.seek(target) } else { at }
}

/// The values present in both sorted lists.
fn intersect(left: &[u32], right: &[u32], out: &mut Vec<u32>) {
    out.clear();
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tantivy::collector::{Count, TopDocs};
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{Index, IndexWriter, doc};

    use super::*;

    #[test]
    fn intersect_keeps_common_values() {
        let mut out = vec![99];
        intersect(&[1, 3, 5, 8], &[0, 3, 4, 8, 9], &mut out);
        assert_eq!(out, vec![3, 8]);
        intersect(&[], &[1], &mut out);
        assert!(out.is_empty());
    }

    /// Pseudo-random text over a small vocabulary, so phrases repeat within
    /// and across documents.
    fn corpus() -> Index {
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        let words = ["red", "green", "blue", "cat", "dog", "the", "of"];
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for i in 0..4_000 {
            let len = 1 + next(30);
            let text: Vec<&str> = (0..len).map(|_| words[next(words.len())]).collect();
            writer.add_document(doc!(body => text.join(" "))).unwrap();
            // Several segments, so pruning thresholds carry across them.
            if i % 1_500 == 1_499 {
                writer.commit().unwrap();
            }
        }
        writer.commit().unwrap();
        index
    }

    #[test]
    fn top_hits_match_tantivys_phrase_query() {
        let index = corpus();
        let body = index.schema().get_field("body").unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert!(searcher.segment_readers().len() > 1);
        let term = |word: &str| Term::from_field_text(body, word);
        let phrases: Vec<Vec<(usize, Term)>> = vec![
            vec![(0, term("red")), (1, term("green"))],
            vec![(0, term("the")), (1, term("the"))],
            vec![(0, term("cat")), (1, term("dog")), (2, term("of"))],
            // A gap, as a removed stop word would leave.
            vec![(0, term("blue")), (2, term("cat"))],
            vec![(3, term("dog")), (4, term("dog")), (5, term("dog")), (6, term("red"))],
            vec![(0, term("red")), (1, term("absent"))],
        ];
        for terms in phrases {
            let reference = PhraseQuery::new_with_offset(terms.clone());
            let pruned = PrunedPhraseQuery::new(terms.clone());
            for k in [1, 10, 200] {
                let top = TopDocs::with_limit(k).order_by_score();
                let expected = searcher.search(&reference, &top).unwrap();
                let got = searcher.search(&pruned, &top).unwrap();
                assert_eq!(got, expected, "top {k} of {terms:?}");
            }
            // Counting and combined collection go through tantivy unchanged.
            let expected = searcher.search(&reference, &Count).unwrap();
            assert_eq!(searcher.search(&pruned, &Count).unwrap(), expected, "{terms:?}");
            let top = (TopDocs::with_limit(10).order_by_score(), Count);
            assert_eq!(searcher.search(&pruned, &top).unwrap().1, expected);
        }
    }
}
