//! The words of a text field, taken from the sources of documents.

use std::sync::Arc;
use std::time::Instant;

use ruskdb_common::Result;
use ruskdb_split::{MappedField, SourceVectors, read_error};
use serde_json::{Value, json};
use tantivy::index::SegmentId;
use tantivy::schema::FieldType;
use tantivy::store::StoreReader;
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{DocId, Searcher, TantivyDocument};

use crate::aggs::block::{Budget, Lease};
use crate::aggs::options::refused;
use crate::aggs::source::Binding;
use crate::aggs::tree::Segment;
use crate::aggs::value::{NumberSet, mix};
use crate::fetch::Held;
use crate::nested::inner::rest_of;
use crate::service::QueryContext;

/// Words in a row from which on a text counts as copied.
const COPIED: usize = 6;

/// What to read on one index.
pub(super) struct Reading {
    ctx: Arc<QueryContext>,
    /// Makes the words the index has.
    analyzer: TextAnalyzer,
    /// The fields the text is in.
    names: Vec<String>,
    without_copies: bool,
    /// The field that is asked about.
    field: String,
}

impl Reading {
    pub fn new(
        binding: &Binding<'_>,
        name: &str,
        sources: Option<&[String]>,
        without_copies: bool,
    ) -> Result<Self> {
        let mapper = binding.ctx.builder.mapper();
        if mapper.mapped(name).is_some_and(MappedField::leaves_out_words) {
            return Err(refused(format!(
                "significant_text of [{name}] is not supported yet, as its analyzer makes words that the index does \
                 not have"
            )));
        }
        let analyzer = mapper.field(name).and_then(|(field, _)| {
            let FieldType::Str(options) = mapper.schema().get_field_entry(field).field_type() else {
                return None;
            };
            mapper.tokenizers().get(options.get_indexing_options()?.tokenizer())
        });
        let analyzer =
            analyzer.ok_or_else(|| refused(format!("The text of field [{name}] is not indexed")))?;
        let names = sources.map_or_else(|| vec![name.to_owned()], <[String]>::to_vec);
        Ok(Self { ctx: binding.ctx.clone(), analyzer, names, without_copies, field: name.to_owned() })
    }

    pub fn open(&self, segment: &Segment<'_>) -> Result<SourceText> {
        Ok(SourceText {
            ctx: self.ctx.clone(),
            names: self.names.clone(),
            // Documents come in the order they are stored.
            store: segment.reader.get_store_reader(1).map_err(read_error)?,
            searcher: segment.split.searcher().clone(),
            segment: segment.reader.segment_id(),
            vectors: None,
            analyzer: self.analyzer.clone(),
            copies: self.without_copies.then(|| Copies::new(segment.budget)),
            budget: segment.budget.clone(),
            work: segment.meters.map(|_| Work { field: self.field.clone(), ..Work::default() }),
        })
    }
}

/// What it took to get at the words, for those who want to know.
#[derive(Default)]
struct Work {
    field: String,
    lookups: u64,
    values: u64,
    chars: u64,
    reading: u64,
    words: u64,
    analyzing: u64,
}

impl Work {
    /// The time since `clock` was looked at last.
    fn lap(clock: &mut Instant) -> u64 {
        let before = std::mem::replace(clock, Instant::now());
        (clock.duration_since(before).as_nanos() as u64).max(1)
    }
}

pub(super) struct SourceText {
    ctx: Arc<QueryContext>,
    names: Vec<String>,
    store: StoreReader,
    searcher: Searcher,
    segment: SegmentId,
    vectors: Option<Arc<SourceVectors>>,
    analyzer: TextAnalyzer,
    copies: Option<Copies>,
    budget: Arc<Budget>,
    work: Option<Work>,
}

impl SourceText {
    /// Calls `with` for each word of a document.
    pub fn words(&mut self, doc: DocId, with: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        let mut clock = self.work.as_ref().map(|_| Instant::now());
        let stored: TantivyDocument = self.store.get(doc).map_err(read_error)?;
        let mapper = self.ctx.builder.mapper();
        // What is read may be a vector, too.
        let wanted = |vector: &str| {
            let is_read = |name: &String| rest_of(vector, name).is_some();
            mapper.is_shared(vector) || self.names.iter().any(is_read)
        };
        let vectors = || {
            if let Some(vectors) = &self.vectors {
                return Ok(vectors.clone());
            }
            let opened = SourceVectors::open(self.searcher.index().directory(), &self.segment.uuid_string())?;
            Ok(self.vectors.insert(Arc::new(opened)).clone())
        };
        let source = mapper.source_of(&stored, doc, wanted, vectors)?;
        self.budget.read(source.as_ref().map_or(0, |source| source.len()))?;
        let held = Held::new(source.as_deref(), mapper.held_apart(&stored));
        for name in &self.names {
            let field = mapper.mapped(name);
            let apart = field.and_then(|field| held.stored(field));
            let values = apart.unwrap_or_else(|| held.source.values(mapper.source_key(name).unwrap_or(name)));
            if let (Some(work), Some(clock)) = (&mut self.work, &mut clock) {
                work.reading += Work::lap(clock);
                work.lookups += 1;
            }
            for value in values {
                let text = match value {
                    Value::Null | Value::Object(_) => continue,
                    Value::String(text) => std::borrow::Cow::Borrowed(text.as_str()),
                    other => other.to_string().into(),
                };
                if let Some(work) = &mut self.work {
                    work.values += 1;
                    work.chars += text.encode_utf16().count() as u64;
                }
                let mut stream = self.analyzer.token_stream(&text);
                match &mut self.copies {
                    None => {
                        while let Some(word) = stream.next() {
                            with(&word.text)?;
                        }
                    }
                    Some(copies) => {
                        let mut words = Vec::new();
                        while let Some(word) = stream.next() {
                            words.push(word.text.clone());
                        }
                        for (word, copied) in words.iter().zip(copies.mark(&words)?) {
                            if !copied {
                                with(word)?;
                            }
                        }
                    }
                }
            }
            if let (Some(work), Some(clock)) = (&mut self.work, &mut clock) {
                work.analyzing += Work::lap(clock);
            }
        }
        Ok(())
    }

    /// Takes note of how many different words a document had.
    pub fn found(&mut self, words: usize) {
        if let Some(work) = &mut self.work {
            work.words += words as u64;
        }
    }

    pub fn details(&self) -> Vec<(&'static str, Value)> {
        let Some(work) = &self.work else { return Vec::new() };
        vec![
            ("collection_strategy", json!(format!("analyze {} from _source", work.field))),
            ("values_fetched", work.values.into()),
            ("chars_fetched", work.chars.into()),
            ("extract_ns", work.reading.into()),
            ("extract_count", work.lookups.into()),
            ("collect_analyzed_ns", work.analyzing.into()),
            ("collect_analyzed_count", work.words.into()),
        ]
    }
}

/// Finds texts that were there before.
struct Copies {
    /// Hashes of all words in a row so far.
    seen: NumberSet<u64>,
    lease: Lease,
}

impl Copies {
    fn new(budget: &Arc<Budget>) -> Self {
        Self { seen: NumberSet::default(), lease: Lease::new(budget) }
    }

    /// Which of these words are part of a row that came up before.
    fn mark(&mut self, words: &[String]) -> Result<Vec<bool>> {
        let mut copied = vec![false; words.len()];
        let hashes: Vec<u64> =
            words.iter().map(|word| crate::aggs::value::hash_bytes(word.as_bytes())).collect();
        let rows: Vec<u64> = hashes
            .windows(COPIED)
            .map(|row| row.iter().fold(0, |all: u64, hash| mix(all.rotate_left(5) ^ hash)))
            .collect();
        for (at, row) in rows.iter().enumerate() {
            if self.seen.contains(row) {
                copied[at..at + COPIED].fill(true);
            }
        }
        self.seen.extend(rows);
        self.lease.hold(self.seen.capacity() * 9)?;
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_counts_once_however_often_it_is_copied() {
        let mut copies = Copies::new(&Budget::new());
        let mut kept = |text: &str| {
            let words: Vec<String> = text.split(' ').map(str::to_owned).collect();
            let marks = copies.mark(&words).unwrap();
            let kept = words.into_iter().zip(marks).filter(|(_, copied)| !copied).map(|(word, _)| word);
            kept.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(kept("one a b c d e f two"), "one a b c d e f two");
        assert_eq!(kept("three a b c d e f four"), "three four");
        assert_eq!(kept("six a b c d e five"), "six a b c d e five");
        assert_eq!(kept("a b c"), "a b c");
        assert_eq!(kept("a b c"), "a b c");
    }
}
