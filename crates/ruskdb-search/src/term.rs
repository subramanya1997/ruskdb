//! A term query that remembers where each term's postings are.
//!
//! Tantivy looks a term up in the segment's dictionary every time a query
//! is run, which means decoding a dictionary block. A query built from many
//! terms (a typo-tolerant word stands for up to fifty, in each field it is
//! searched in) spends more time there than reading the postings. Segments
//! never change, so the answer is kept: the second query for a term goes
//! straight to its postings.
//!
//! Tantivy's own term scorer can skip blocks of postings by their best
//! score when terms are added up for a top-k, and its type is not public,
//! so that case is left to tantivy. The cached path is used where that
//! skipping does not apply: counting and aggregating (every match is
//! visited, no scores), the expansions of a typo-tolerant word, and fields
//! that keep no lengths or no frequencies. For those tantivy does not know
//! the best score of a block and takes it to be nothing, so blocks that
//! hold hits would be skipped.

use std::fmt;
use std::sync::LazyLock;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{Bm25Weight, EmptyScorer, EnableScoring, Explanation, Query, Scorer, TermQuery, Weight};
use tantivy::schema::{IndexRecordOption, Schema};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED, TantivyError, Term};

use crate::query::similarity::{FieldStats, with_field_stats};

/// Where a term's postings are in a segment, or that it has none.
static POSTINGS: LazyLock<moka::sync::Cache<(SegmentId, Term), Option<TermInfo>>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(2_000_000).build());

pub(crate) fn term_info(segment: &SegmentReader, term: &Term) -> tantivy::Result<Option<TermInfo>> {
    let key = (segment.segment_id(), term.clone());
    if let Some(known) = POSTINGS.get(&key) {
        return Ok(known);
    }
    let field = term.field();
    let found = match crate::words::Words::at_hand(segment.segment_id(), field) {
        Some(words) => words.term_info(term.serialized_value_bytes()),
        None => segment.inverted_index(field)?.get_term_info(term)?,
    };
    POSTINGS.insert(key, found.clone());
    Ok(found)
}

/// The postings of a term in a segment, if it has any.
pub(crate) fn postings(
    segment: &SegmentReader,
    term: &Term,
    option: IndexRecordOption,
) -> tantivy::Result<Option<SegmentPostings>> {
    let Some(info) = term_info(segment, term)? else { return Ok(None) };
    Ok(Some(segment.inverted_index(term.field())?.read_postings_from_terminfo(&info, option)?))
}

#[derive(Clone)]
pub(crate) struct CachedTermQuery {
    term: Term,
    option: IndexRecordOption,
    /// Score through the cached path too, giving up block skipping.
    always: bool,
}

impl fmt::Debug for CachedTermQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.term.fmt(f)
    }
}

impl CachedTermQuery {
    /// Cached when counting; tantivy's term query when scoring, for a field
    /// whose postings it can skip.
    pub(crate) fn boxed(term: Term, option: IndexRecordOption) -> Box<dyn Query> {
        Box::new(Self { term, option, always: false })
    }

    /// Cached for scoring as well. For terms tantivy would not skip blocks
    /// for anyway.
    pub(crate) fn always(term: Term, option: IndexRecordOption) -> Box<dyn Query> {
        Box::new(Self { term, option, always: true })
    }

    pub(crate) fn term(&self) -> &Term {
        &self.term
    }

    /// Whether tantivy finds the best matches, by what it knows of blocks of
    /// postings.
    pub(crate) fn skips(&self, searcher: &Searcher) -> bool {
        !self.always && can_skip(searcher, &self.term)
    }
}

impl Query for CachedTermQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let (similarity, scoring) = match enable_scoring {
            EnableScoring::Enabled { searcher, .. } if self.skips(searcher) => {
                let query = TermQuery::new(self.term.clone(), self.option);
                return with_field_stats(enable_scoring, self.term.field(), |scoring| query.weight(scoring));
            }
            EnableScoring::Enabled { searcher, statistics_provider } => {
                let stats = FieldStats::new(searcher, statistics_provider, self.term.field())?;
                (Bm25Weight::for_terms(&stats, std::slice::from_ref(&self.term))?, true)
            }
            // Never read: without scoring only the documents matter.
            EnableScoring::Disabled { .. } => (Bm25Weight::for_one_term_without_explain(1, 1, 1.0), false),
        };
        // Frequencies are only for scoring.
        let option = if scoring { self.option } else { IndexRecordOption::Basic };
        let once = scoring && !kept(enable_scoring.schema(), &self.term).has_freq();
        let at_most = once.then(|| similarity.score(FieldNormReader::fieldnorm_to_id(1), 1));
        Ok(Box::new(CachedTermWeight { term: self.term.clone(), option, similarity, scoring, at_most }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        visitor(&self.term, self.option.has_positions());
    }
}

/// What the postings of a term's field hold.
fn kept(schema: &Schema, term: &Term) -> IndexRecordOption {
    let kind = schema.get_field_entry(term.field()).field_type();
    kind.get_index_record_option().unwrap_or(IndexRecordOption::Basic)
}

/// Whether tantivy knows the best score of a block of postings.
fn can_skip(searcher: &Searcher, term: &Term) -> bool {
    let schema = searcher.schema();
    schema.get_field_entry(term.field()).has_fieldnorms() && kept(schema, term).has_freq()
}

struct CachedTermWeight {
    term: Term,
    option: IndexRecordOption,
    similarity: Bm25Weight,
    scoring: bool,
    /// What no match scores better than, where it is not known how often
    /// they hold the word. Without lengths, or if no document has more than
    /// one value, it is the score of every match.
    at_most: Option<Score>,
}

impl CachedTermWeight {
    fn term_scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Option<CachedTermScorer>> {
        let Some(postings) = postings(reader, &self.term, self.option)? else { return Ok(None) };
        let norms = match (self.scoring, reader.fieldnorms_readers().get_field(self.term.field())?) {
            (true, Some(norms)) => norms,
            _ => FieldNormReader::constant(reader.max_doc(), 1),
        };
        Ok(Some(CachedTermScorer { postings, norms, similarity: self.similarity.boost_by(boost) }))
    }
}

impl Weight for CachedTermWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.term_scorer(reader, boost)? {
            Some(scorer) => Box::new(scorer),
            None => Box::new(EmptyScorer),
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if let Some(mut scorer) = self.term_scorer(reader, 1.0)?
            && scorer.doc() <= doc
            && scorer.seek(doc) == doc
        {
            let length = scorer.norms.fieldnorm_id(doc);
            let mut out = scorer.similarity.explain(length, scorer.postings.term_freq());
            out.add_context(format!("Term={:?}", self.term));
            return Ok(out);
        }
        Err(TantivyError::InvalidArgument(format!("document #{doc} does not match")))
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        match reader.alive_bitset() {
            Some(alive) => Ok(self.scorer(reader, 1.0)?.count(alive)),
            None => Ok(term_info(reader, &self.term)?.map_or(0, |info| info.doc_freq)),
        }
    }

    fn for_each_pruning(
        &self,
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let at_most = self.at_most.unwrap_or(Score::INFINITY);
        each_above(&mut *self.scorer(reader, 1.0)?, at_most, threshold, callback);
        Ok(())
    }
}

/// Documents that score better than the threshold, which rises, until none
/// can any more.
fn each_above(
    scorer: &mut dyn Scorer,
    at_most: Score,
    mut threshold: Score,
    callback: &mut dyn FnMut(DocId, Score) -> Score,
) {
    let mut doc = scorer.doc();
    while doc != TERMINATED && at_most > threshold {
        let score = scorer.score();
        if score > threshold {
            threshold = callback(doc, score);
        }
        doc = scorer.advance();
    }
}

struct CachedTermScorer {
    postings: SegmentPostings,
    norms: FieldNormReader,
    similarity: Bm25Weight,
}

impl DocSet for CachedTermScorer {
    fn advance(&mut self) -> DocId {
        self.postings.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.postings.seek(target)
    }

    fn doc(&self) -> DocId {
        self.postings.doc()
    }

    fn size_hint(&self) -> u32 {
        self.postings.size_hint()
    }
}

impl Scorer for CachedTermScorer {
    fn score(&mut self) -> Score {
        self.similarity.score(self.norms.fieldnorm_id(self.postings.doc()), self.postings.term_freq())
    }
}
