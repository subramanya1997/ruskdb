//! The statistics behind a score, counted the way Lucene counts them.
//!
//! Tantivy weighs a word by how many of all documents hold it. Lucene looks
//! only at the documents that have the field at all, and gives fields that
//! keep no lengths (keywords) no length to weigh. Indexes of the current
//! format know both without reading more, and score like Lucene; older ones
//! keep tantivy's numbers.

use std::sync::{Arc, LazyLock};

use ruskdb_split::{without_keys, without_words};
use tantivy::columnar::ColumnIndex;
use tantivy::columnar::column_index::MultiValueIndex;
use tantivy::fieldnorm::FieldNormReader;
use tantivy::index::SegmentId;
use tantivy::query::{
    Bm25StatisticsProvider, EnableScoring, Explanation, PhrasePrefixQuery, PhraseQuery, Query, Weight,
};
use tantivy::schema::{Field, FieldType};
use tantivy::{Score, Searcher, SegmentReader, Term};

const K1: Score = 1.2;
const B: Score = 0.75;

/// Documents with a value in a field that has a column, by segment.
static WITH_VALUE: LazyLock<moka::sync::Cache<(SegmentId, Field), u64>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(1_000_000).build());

/// Documents of a segment with a length above zero in a field.
static WITH_LENGTH: LazyLock<moka::sync::Cache<(SegmentId, Field), u64>> =
    LazyLock::new(|| moka::sync::Cache::builder().max_capacity(1_000_000).build());

/// The numbers for one field.
pub(crate) struct FieldStats<'a> {
    inner: &'a dyn Bm25StatisticsProvider,
    field: Field,
    docs: u64,
    tokens: u64,
}

impl<'a> FieldStats<'a> {
    pub fn new(
        searcher: &Searcher,
        inner: &'a dyn Bm25StatisticsProvider,
        field: Field,
    ) -> tantivy::Result<Self> {
        let schema = searcher.schema();
        let entry = schema.get_field_entry(field);
        let docs = match schema.get_field("_field_names") {
            Err(_) => None,
            Ok(names) => Some(match inner.doc_freq(&with_words(names, entry.name()))? {
                // A bare searcher has no such word.
                0 => documents_with_words(searcher, field)?,
                docs => docs,
            }),
        };
        let tokens = match (docs, entry.field_type()) {
            (Some(_), FieldType::Bool(_)) => {
                let holding = |value| inner.doc_freq(&Term::from_field_bool(field, value));
                holding(false)? + holding(true)?
            }
            (Some(_), FieldType::I64(_)) => inner.total_num_tokens(field)?,
            (Some(docs), kind) if !kind.is_str() => docs,
            _ => inner.total_num_tokens(field)?,
        };
        let docs = match docs {
            Some(docs) => docs,
            None => inner.total_num_docs()?,
        };
        Ok(Self { inner, field, docs, tokens })
    }

    /// How many documents have words in the field.
    pub fn docs(&self) -> u64 {
        self.docs
    }

    /// How many words they have.
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// What a word is worth that so many documents hold.
    pub fn idf(&self, doc_freq: u64) -> Score {
        idf(doc_freq, self.docs)
    }

    /// The average length of the field. Where no lengths are recorded each
    /// document counts as one word long, however many values it has, but they
    /// do count here.
    pub fn average(&self) -> Score {
        self.tokens.max(1) as Score / self.docs.max(1) as Score
    }
}

/// Ends the name of a field where the documents are asked for that have words
/// in it, and not only a value, which may be an empty text. No name has it.
const WITH_WORDS: char = '\u{0}';

/// What statistics are asked for these documents by.
fn with_words(names: Field, name: &str) -> Term {
    Term::from_field_text(names, &format!("{name}{WITH_WORDS}"))
}

/// The name of the field, if a word asks for that.
pub(crate) fn name_of_words(word: &str) -> Option<&str> {
    word.strip_suffix(WITH_WORDS)
}

/// How many documents have words in a field. Without lengths those count that
/// have a value, unless they are listed as having no words.
pub(crate) fn documents_with_words(searcher: &Searcher, field: Field) -> tantivy::Result<u64> {
    let schema = searcher.schema();
    let entry = schema.get_field_entry(field);
    if entry.has_fieldnorms() {
        return searcher.segment_readers().iter().map(|segment| with_length(segment, field)).sum();
    }
    match schema.get_field("_field_names") {
        Ok(names) if !entry.is_fast() => {
            // Only a flattened field has both.
            let name = match without_keys(entry.name()) {
                name if schema.get_field(name).is_ok() => name,
                _ => entry.name(),
            };
            let listed = searcher.doc_freq(&Term::from_field_text(names, name))?;
            let wordless = searcher.doc_freq(&Term::from_field_text(names, &without_words(name)))?;
            Ok(listed.saturating_sub(wordless))
        }
        _ => documents_with(searcher, field),
    }
}

/// The same for a segment of an index that lists the names of fields, and a
/// field without lengths.
pub(super) fn with_words_in(segment: &SegmentReader, field: Field) -> tantivy::Result<u64> {
    let names = segment.schema().get_field("_field_names")?;
    let name = segment.schema().get_field_name(field);
    let index = segment.inverted_index(names)?;
    let listed = |name: &str| index.doc_freq(&Term::from_field_text(names, name));
    Ok(u64::from(listed(name)?.saturating_sub(listed(&without_words(name))?)))
}

fn with_length(segment: &SegmentReader, field: Field) -> tantivy::Result<u64> {
    let key = (segment.segment_id(), field);
    if let Some(known) = WITH_LENGTH.get(&key) {
        return Ok(known);
    }
    // Splits from before there was such a field have no lengths.
    let count = segment.fieldnorms_readers().get_field(field)?.map_or(0, |lengths| {
        (0..segment.max_doc()).filter(|doc| lengths.fieldnorm_id(*doc) > 0).count() as u64
    });
    WITH_LENGTH.insert(key, count);
    Ok(count)
}

/// How many documents have a value in a field with a column.
fn documents_with(searcher: &Searcher, field: Field) -> tantivy::Result<u64> {
    let name = searcher.schema().get_field_name(field);
    searcher.segment_readers().iter().map(|segment| with_value(segment, field, name)).sum()
}

fn with_value(segment: &SegmentReader, field: Field, name: &str) -> tantivy::Result<u64> {
    let key = (segment.segment_id(), field);
    if let Some(known) = WITH_VALUE.get(&key) {
        return Ok(known);
    }
    let docs = u64::from(segment.max_doc());
    let index = match segment.fast_fields().dynamic_column_handles(name)?.first() {
        Some(column) => column.open()?.into_column_index(),
        None => ColumnIndex::Empty { num_docs: segment.max_doc() },
    };
    let count = match index {
        ColumnIndex::Empty { .. } => 0,
        ColumnIndex::Full => docs,
        ColumnIndex::Optional(optional) => u64::from(optional.num_non_nulls()),
        ColumnIndex::Multivalued(MultiValueIndex::MultiValueIndexV2(values)) => {
            u64::from(values.optional_index.num_non_nulls())
        }
        ColumnIndex::Multivalued(values) => values.iter_non_null_docs().count() as u64,
    };
    WITH_VALUE.insert(key, count);
    Ok(count)
}

impl Bm25StatisticsProvider for FieldStats<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if field == self.field { Ok(self.tokens) } else { self.inner.total_num_tokens(field) }
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self.docs)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        let doc_freq = self.inner.doc_freq(term)?;
        Ok(if term.field() == self.field { doc_freq.min(self.docs) } else { doc_freq })
    }
}

/// Runs `with` with the statistics of `field` in place of those of the
/// whole index.
pub(crate) fn with_field_stats<T>(
    scoring: EnableScoring<'_>,
    field: Field,
    with: impl FnOnce(EnableScoring<'_>) -> tantivy::Result<T>,
) -> tantivy::Result<T> {
    match scoring {
        EnableScoring::Enabled { searcher, statistics_provider } => {
            let stats = FieldStats::new(searcher, statistics_provider, field)?;
            with(EnableScoring::Enabled { searcher, statistics_provider: &stats })
        }
        disabled => with(disabled),
    }
}

/// A phrase as tantivy finds it, scored with the numbers of its field.
#[derive(Debug, Clone)]
pub(crate) struct FieldQuery {
    field: Field,
    inner: Arc<dyn Query>,
    /// What tantivy's queries do not tell: the words with their places, and
    /// whether the last one is only the beginning of a word.
    pub words: Vec<(usize, Term)>,
    pub slop: u32,
    pub is_begun: bool,
}

impl FieldQuery {
    pub fn loose(field: Field, words: Vec<(usize, Term)>, slop: u32) -> Box<dyn Query> {
        let inner = PhraseQuery::new_with_offset_and_slop(words.clone(), slop);
        Box::new(Self { field, inner: Arc::new(inner), words, slop, is_begun: false })
    }

    pub fn begun(field: Field, words: Vec<(usize, Term)>, expansions: u32) -> Box<dyn Query> {
        let mut inner = PhrasePrefixQuery::new_with_offset(words.clone());
        inner.set_max_expansions(expansions);
        Box::new(Self { field, inner: Arc::new(inner), words, slop: 0, is_begun: true })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.inner
    }
}

impl Query for FieldQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        with_field_stats(scoring, self.field, |scoring| self.inner.weight(scoring))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

/// BM25 for how often something occurs when that need not be a whole
/// number: a loose phrase counts for less the looser it is.
#[derive(Clone)]
pub(crate) struct Similarity {
    weight: Score,
    idf: Score,
    /// What a document's length does, by its code.
    lengths: Arc<[Score; 256]>,
    average: Score,
    /// How many words more than the field a document has.
    fewer: u32,
}

impl Similarity {
    /// For terms that are looked for together.
    pub fn for_terms(stats: &FieldStats<'_>, terms: &[Term]) -> tantivy::Result<Self> {
        let mut total = 0.0;
        for term in terms {
            match stats.doc_freq(term)? {
                0 => {}
                doc_freq => total += idf(doc_freq, stats.docs),
            }
        }
        Ok(Self::new(total, stats.average()))
    }

    /// For terms that are the same word.
    pub fn for_same(stats: &FieldStats<'_>, terms: &[Term]) -> tantivy::Result<Self> {
        let mut held = 0;
        for term in terms {
            held = held.max(stats.doc_freq(term)?);
        }
        Ok(Self::new(idf(held, stats.docs), stats.average()))
    }

    pub fn new(idf: Score, average: Score) -> Self {
        Self::shortened(idf, average, 0)
    }

    /// For a field that is so many places shorter than its text has words.
    pub fn shortened(idf: Score, average: Score, fewer: u32) -> Self {
        let mut lengths = [K1; 256];
        if average > 0.0 {
            for (code, length) in lengths.iter_mut().enumerate() {
                *length = K1 * (1.0 - B + B * length_of(code as u8, fewer) as Score / average);
            }
        }
        Self { weight: idf * (1.0 + K1), idf, lengths: Arc::new(lengths), average, fewer }
    }

    #[inline]
    pub fn score(&self, length: u8, frequency: Score) -> Score {
        self.weight - self.weight / (1.0 + frequency / self.lengths[usize::from(length)])
    }

    pub fn explain(&self, length: u8, frequency: Score) -> Explanation {
        let score = self.score(length, frequency);
        let mut out = Explanation::new("score, computed as (k1 + 1) * idf * tf from:", score);
        out.add_const("k1 + 1", 1.0 + K1);
        out.add_const("idf, the sum over all terms", self.idf);
        let tf = frequency / (frequency + self.lengths[usize::from(length)]);
        let mut frequencies =
            Explanation::new("tf, computed as freq / (freq + k1 * (1 - b + b * dl / avgdl)) from:", tf);
        frequencies.add_const("freq, how often it occurs, less for loose matches", frequency);
        frequencies.add_const("k1, term saturation parameter", K1);
        frequencies.add_const("b, length normalization parameter", B);
        frequencies.add_const("dl, length of field", length_of(length, self.fewer) as Score);
        frequencies.add_const("avgdl, average length of field", self.average);
        out.add_detail(frequencies);
        out
    }
}

/// The length a code stands for, or what is kept of it with so many places
/// fewer.
fn length_of(code: u8, fewer: u32) -> u32 {
    match FieldNormReader::id_to_fieldnorm(code) {
        length if fewer == 0 => length,
        length => {
            let shorter = FieldNormReader::fieldnorm_to_id(length.saturating_sub(fewer));
            FieldNormReader::id_to_fieldnorm(shorter)
        }
    }
}

pub(crate) fn idf(doc_freq: u64, docs: u64) -> Score {
    let (held, docs) = (doc_freq as f64, docs.max(doc_freq) as f64);
    (1.0 + (docs - held + 0.5) / (held + 0.5)).ln() as Score
}

/// The lengths of the documents of a segment in a field, all the same if
/// the field keeps none.
pub(crate) fn lengths(segment: &SegmentReader, field: Field) -> tantivy::Result<FieldNormReader> {
    let kept = segment.fieldnorms_readers().get_field(field)?;
    Ok(kept.unwrap_or_else(|| FieldNormReader::constant(segment.max_doc(), 1)))
}

#[cfg(test)]
mod tests {
    use tantivy::query::Bm25Weight;

    use super::*;

    #[test]
    fn whole_frequencies_score_as_in_tantivy() {
        for (held, docs, average) in [(1, 3, 2.5), (40, 1000, 12.0), (999, 1000, 300.0)] {
            let ours = Similarity::new(idf(held, docs), average);
            let theirs = Bm25Weight::for_one_term(held, docs, average);
            for (length, frequency) in [(1, 1), (30, 2), (100, 9)] {
                let (ours, theirs) = (ours.score(length, frequency as f32), theirs.score(length, frequency));
                assert!((ours - theirs).abs() <= 1e-4 * theirs, "{ours} {theirs}");
            }
        }
    }
}
