//! The statistics behind a score, counted the way Lucene counts them.
//!
//! Tantivy weighs a word by how many of all documents hold it. Lucene looks
//! only at the documents that have the field at all, and gives fields that
//! keep no lengths (keywords) no length to weigh. Indexes of the current
//! format know both without reading more, and score like Lucene; older ones
//! keep tantivy's numbers.

use std::sync::{Arc, LazyLock};

use tantivy::columnar::ColumnIndex;
use tantivy::columnar::column_index::MultiValueIndex;
use tantivy::index::SegmentId;
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query, Weight};
use tantivy::schema::Field;
use tantivy::{Searcher, SegmentReader, Term};

/// Documents with a value in a field that has a column, by segment.
static WITH_VALUE: LazyLock<moka::sync::Cache<(SegmentId, Field), u64>> =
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
            Ok(_) if entry.is_fast() => {
                let segments = searcher.segment_readers().iter();
                Some(segments.map(|s| with_value(s, field, entry.name())).sum::<tantivy::Result<u64>>()?)
            }
            // Fields without a column are listed by name.
            Ok(names) => Some(inner.doc_freq(&Term::from_field_text(names, entry.name()))?),
        };
        let tokens = match docs {
            // Without lengths every document is of average length.
            Some(docs) if !entry.has_fieldnorms() => docs,
            _ => inner.total_num_tokens(field)?,
        };
        let docs = match docs {
            Some(docs) => docs,
            None => inner.total_num_docs()?,
        };
        Ok(Self { inner, field, docs, tokens })
    }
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
        Ok(self.inner.doc_freq(term)?.min(self.docs))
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

/// One of tantivy's queries on one field, scored with the numbers of that
/// field.
#[derive(Debug, Clone)]
pub(crate) struct FieldQuery {
    field: Field,
    inner: Arc<dyn Query>,
}

impl FieldQuery {
    pub fn boxed(field: Field, inner: Box<dyn Query>) -> Box<dyn Query> {
        Box::new(Self { field, inner: inner.into() })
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
