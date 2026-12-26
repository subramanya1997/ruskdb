//! Finds nothing once the work on a request is over.

use tantivy::index::SegmentId;
use tantivy::query::{AllQuery, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use super::mishap::Mishap;

/// A query whose clauses may give up when the time is up.
///
/// A clause that does says that nothing more matches. Where it leaves
/// documents out or adds to their scores, those after it are found though
/// they should not be, or score too little. Nobody around the clause can
/// tell. So nothing counts that was said after the end, whoever said it: this
/// goes around the query as a whole, and no clause has to care.
#[derive(Debug)]
pub(crate) struct InTime {
    query: Box<dyn Query>,
    mishap: Mishap,
}

impl InTime {
    /// The query itself if there is no hurry, or nothing in it to give up.
    pub fn around(query: Box<dyn Query>, mishap: &Mishap) -> Box<dyn Query> {
        match mishap.has_deadline() && !query.is::<AllQuery>() {
            true => Box::new(Self { query, mishap: mishap.clone() }),
            false => query,
        }
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.query
    }
}

impl Clone for InTime {
    fn clone(&self) -> Self {
        Self { query: self.query.box_clone(), mishap: self.mishap.clone() }
    }
}

impl Query for InTime {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(InTimeWeight { inner: self.query.weight(scoring)?, mishap: self.mishap.clone() }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct InTimeWeight {
    inner: Box<dyn Weight>,
    mishap: Mishap,
}

impl Weight for InTimeWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let (inner, mishap) = (self.inner.scorer(reader, boost)?, self.mishap.clone());
        let mut scorer = InTimeScorer { inner, mishap, segment: reader.segment_id(), at: 0 };
        scorer.at = scorer.if_in_time(scorer.inner.doc());
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }

    /// What was counted when the time was up may be too much, and nobody
    /// knows by how much.
    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        let count = self.inner.count(reader)?;
        Ok(if self.mishap.is_set() { 0 } else { count })
    }

    /// Documents may come in blocks, and those of the last one get lost when
    /// the time is up. So who takes long for each has to tell them one by one.
    fn for_each(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        if self.mishap.may_give_up() {
            let mut found = self.inner.scorer(reader, 1.0)?;
            let mut doc = found.doc();
            while doc != TERMINATED {
                let score = found.score();
                if self.mishap.is_set() {
                    break;
                }
                callback(doc, score);
                doc = found.advance();
            }
            return Ok(());
        }
        self.inner.for_each(reader, &mut |doc, score| {
            if !self.mishap.is_set() {
                callback(doc, score);
            }
        })
    }

    fn for_each_no_score(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        self.inner.for_each_no_score(reader, &mut |docs| {
            if !self.mishap.is_set() {
                callback(docs);
            }
        })
    }

    fn for_each_pruning(
        &self,
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        self.inner.for_each_pruning(threshold, reader, &mut |doc, score| match self.mishap.is_set() {
            true => Score::MAX,
            false => callback(doc, score),
        })
    }
}

struct InTimeScorer {
    inner: Box<dyn Scorer>,
    mishap: Mishap,
    segment: SegmentId,
    at: DocId,
}

impl InTimeScorer {
    fn if_in_time(&self, doc: DocId) -> DocId {
        if self.mishap.is_set() { TERMINATED } else { doc }
    }
}

impl DocSet for InTimeScorer {
    fn advance(&mut self) -> DocId {
        if self.at != TERMINATED {
            let next = self.inner.advance();
            self.at = self.if_in_time(next);
        }
        self.at
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.at < target {
            let next = self.inner.seek(target);
            self.at = self.if_in_time(next);
        }
        self.at
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        let found = self.inner.seek_danger(target);
        if self.mishap.is_set() {
            self.at = TERMINATED;
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        if matches!(found, SeekDangerResult::Found) {
            self.at = target;
        }
        found
    }

    fn doc(&self) -> DocId {
        self.at
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for InTimeScorer {
    /// It is too late to say that the document does not match.
    fn score(&mut self) -> Score {
        let score = self.inner.score();
        self.mishap.done_with(self.segment, self.at);
        score
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tantivy::query::{BooleanQuery, Occur, TermQuery};
    use tantivy::schema::{IndexRecordOption, Schema, TEXT};
    use tantivy::{Index, IndexWriter, TantivyDocument};

    use super::*;

    /// Terms alone are read in ways of their own, which know nothing of time.
    #[test]
    fn the_best_of_words_are_looked_for_no_longer() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("t", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        for _ in 0..1000 {
            let mut doc = TantivyDocument::new();
            doc.add_text(field, "a b");
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let word = |word| {
            let term = Term::from_field_text(field, word);
            Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)) as Box<dyn Query>
        };
        for occur in [Occur::Should, Occur::Must] {
            let mishap = Mishap::with_deadline(Some(Instant::now() + Duration::from_secs(3600)));
            let both = BooleanQuery::new(vec![(occur, word("a")), (occur, word("b"))]);
            let query = InTime::around(Box::new(both), &mishap);
            let weight = query.weight(EnableScoring::enabled_from_searcher(&searcher)).unwrap();
            let segment = searcher.segment_reader(0);
            assert_eq!(weight.count(segment).unwrap(), 1000);
            let mut seen = 0;
            let mut look = |_, _| {
                seen += 1;
                if seen == 3 {
                    mishap.end();
                }
                Score::MIN
            };
            weight.for_each_pruning(Score::MIN, segment, &mut look).unwrap();
            assert_eq!(seen, 3, "{occur:?}");
            assert_eq!(weight.count(segment).unwrap(), 0);
        }
    }
}
