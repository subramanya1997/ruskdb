//! What documents tell of the shingles of their texts.
//!
//! An index holds the words of a text and where they stand. How many shingles
//! they make follows from the length of the text, but not where a document
//! has several values, as no shingle reaches from one into the next, nor where
//! lengths are not recorded. Such documents are listed by the difference, or
//! by all their shingles, next to the names of their fields. So a merge leaves
//! out what deleted documents have told without having to know of it.

use std::ops::RangeInclusive;

use ruskdb_analysis::TantivyAnalyzer;
use tantivy::postings::TermInfo;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, SegmentReader, TERMINATED};

/// Follows the name of a field, and then the size. No name has it.
const TOLD: char = '\u{2}';
/// In place of a number, if there are words but no shingle.
const NONE: &str = "none";

/// How many shingles of a size so many words make.
fn made_of(words: u64, size: usize) -> u64 {
    (words + 1).saturating_sub(size as u64)
}

/// How the shingles of a text are counted.
#[derive(Debug, Clone)]
pub(crate) struct Shingled {
    pub analyzer: TantivyAnalyzer,
    /// How many words they have, for all fields that share the words.
    pub sizes: Vec<usize>,
    /// Whether the length of the text is recorded.
    pub lengths: bool,
}

impl Shingled {
    /// What a document is listed by whose values have so many words each.
    pub fn told(&self, name: &str, values: &[u64]) -> Vec<String> {
        let words: u64 = values.iter().sum();
        let mut told = Vec::new();
        for size in &self.sizes {
            let has: u64 = values.iter().map(|words| made_of(*words, *size)).sum();
            let (number, counts) = match self.lengths {
                true => (made_of(words, *size) - has, made_of(words, *size) > 0),
                false => (has, words > 0),
            };
            // By powers of two, so that there are few terms.
            let powers = (0..u64::BITS).filter(|power| number >> power & 1 == 1);
            told.extend(powers.map(|power| format!("{name}{TOLD}{size}{TOLD}{power}")));
            if counts && has == 0 {
                told.push(format!("{name}{TOLD}{size}{TOLD}{NONE}"));
            }
        }
        told
    }
}

/// What the documents of a segment tell of the shingles of a field.
pub struct ToldShingles {
    index: std::sync::Arc<InvertedIndexReader>,
    each: Vec<Told>,
}

struct Told {
    size: usize,
    /// Which power of two, or none of the shingles.
    power: Option<u32>,
    documents: TermInfo,
}

impl ToldShingles {
    /// None if the index is of an older format, which lists no names.
    pub fn read(
        segment: &SegmentReader,
        name: &str,
        sizes: RangeInclusive<usize>,
    ) -> tantivy::Result<Option<Self>> {
        let Ok(names) = segment.schema().get_field("_field_names") else { return Ok(None) };
        let index = segment.inverted_index(names)?;
        let start = format!("{name}{TOLD}");
        let mut terms = index.terms().range().ge(&start).lt(format!("{name}\u{3}")).into_stream()?;
        let mut each = Vec::new();
        while terms.advance() {
            let told = std::str::from_utf8(&terms.key()[start.len()..]).unwrap_or_default();
            let Some((size, number)) = told.split_once(TOLD) else { continue };
            let Some(size) = size.parse().ok().filter(|size| sizes.contains(size)) else { continue };
            each.push(Told { size, power: number.parse().ok(), documents: terms.value().clone() });
        }
        drop(terms);
        Ok(Some(Self { index, each }))
    }

    pub fn is_empty(&self) -> bool {
        self.each.is_empty()
    }

    /// The sum of what all documents tell.
    pub fn count(&self) -> u64 {
        let number = |told: &Told| told.power.map_or(0, |power| u64::from(told.documents.doc_freq) << power);
        self.each.iter().map(number).sum()
    }

    /// How many have words, but no shingle of a size.
    pub fn without(&self, size: usize) -> u64 {
        let without = self.each.iter().filter(|told| told.size == size && told.power.is_none());
        without.map(|told| u64::from(told.documents.doc_freq)).sum()
    }

    /// Shows the number that each document tells, a part at a time.
    pub fn each(&self, mut show: impl FnMut(DocId, u64)) -> tantivy::Result<()> {
        for told in &self.each {
            let Some(power) = told.power else { continue };
            let mut documents =
                self.index.read_postings_from_terminfo(&told.documents, IndexRecordOption::Basic)?;
            while documents.doc() != TERMINATED {
                show(documents.doc(), 1 << power);
                documents.advance();
            }
        }
        Ok(())
    }
}
