//! What an index knows of the words of one field: which there are, and how
//! often they occur alone and one after another.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use rayon::ThreadPool;
use ruskdb_analysis::Expansion;
use ruskdb_common::Result;
use ruskdb_split::{TokenCounts, read_error};
use tantivy::postings::{Postings, TermInfo};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocSet, InvertedIndexReader, Searcher, SegmentReader, TERMINATED, Term};

use crate::fuzzy::{self, Reach};
use crate::leaf::{err, for_all};
use crate::words::Words;

/// Words looked at around a typed one, in each segment.
const NEAR: usize = 10_000;

/// Documents read in a segment to see how often something occurs. The rest
/// is taken to be like these, so that common words cost no more than others.
const SAMPLE: u64 = 50_000;

struct Segment {
    reader: SegmentReader,
    inverted: Arc<InvertedIndexReader>,
    words: Option<Arc<Words>>,
    /// How many words the field has in it.
    size: u64,
}

impl Segment {
    fn info(&self, field: Field, word: &str) -> Result<Option<TermInfo>> {
        match &self.words {
            Some(words) => Ok(words.term_info(word.as_bytes())),
            None => self.inverted.get_term_info(&Term::from_field_text(field, word)).map_err(read_error),
        }
    }
}

/// A word near another.
pub(super) struct Near {
    pub text: String,
    pub edits: usize,
    pub doc_freq: u64,
}

pub(super) struct Dictionary<'a> {
    pool: &'a ThreadPool,
    field: Field,
    segments: Vec<Segment>,
    /// The phrases its analyzer makes, which the index does not hold as
    /// such.
    phrases: Option<Expansion>,
    /// Documents of the index, including those deleted since the segment
    /// they are in was written: their words count as well.
    pub docs: u64,
    /// How often a phrase occurs, for those looked up.
    known: RefCell<HashMap<Vec<String>, u64>>,
}

impl<'a> Dictionary<'a> {
    pub fn open(
        searchers: &[Searcher],
        field: Field,
        phrases: Option<Expansion>,
        pool: &'a ThreadPool,
    ) -> Result<Self> {
        let readers: Vec<&SegmentReader> = searchers.iter().flat_map(Searcher::segment_readers).collect();
        let docs = readers.iter().map(|reader| u64::from(reader.max_doc())).sum();
        let mut counts = TokenCounts::default();
        for searcher in searchers {
            if !searcher.schema().get_field_entry(field).has_fieldnorms() {
                counts.extend(TokenCounts::of_index(searcher.index())?);
            }
        }
        let open = |reader: &&SegmentReader| {
            let inverted = reader.inverted_index(field).map_err(err)?;
            let words = Words::of(reader, field).map_err(err)?;
            let counted = counts.get(reader.segment_id(), reader.schema().get_field_name(field));
            let size = counted.unwrap_or_else(|| inverted.total_num_tokens());
            Ok(Segment { reader: (*reader).clone(), inverted, words, size })
        };
        let indexed = |searcher: &Searcher| searcher.schema().get_field_entry(field).is_indexed();
        let segments = match searchers.iter().all(indexed) {
            true => for_all(pool, &readers, open)?,
            false => Vec::new(),
        };
        let phrases = phrases.filter(|phrases| matches!(phrases, Expansion::Shingle { .. }));
        Ok(Self { pool, field, segments, phrases, docs, known: RefCell::default() })
    }

    /// Words at most `edits` edits from `word` that start with the same
    /// `same` letters.
    pub fn near(&self, word: &str, edits: u8, same: usize) -> Result<Vec<Near>> {
        let reach = Reach { same, expansions: NEAR, ..Reach::edits(edits) };
        let query = fuzzy::Near { term: Term::from_field_text(self.field, word), reach };
        let found =
            for_all(self.pool, &self.segments, |segment| query.closest(&segment.reader, word).map_err(err))?;
        let mut near: HashMap<String, Near> = HashMap::new();
        for found in found.into_iter().flatten() {
            let doc_freq = found.doc_freq;
            near.entry(found.text)
                .and_modify(|near| near.doc_freq += doc_freq)
                .or_insert_with_key(|text| Near { text: text.clone(), edits: found.edits, doc_freq });
        }
        Ok(near.into_values().collect())
    }

    /// How many documents hold `word`.
    pub fn doc_freq(&self, word: &str) -> Result<u64> {
        let mut held = 0;
        for segment in &self.segments {
            held += segment.info(self.field, word)?.map_or(0, |info| u64::from(info.doc_freq));
        }
        Ok(held)
    }

    /// How often `phrase` occurs, if it is something the analyzer of the
    /// field makes.
    pub fn frequency(&self, phrase: &[&str]) -> Result<u64> {
        let made = match self.phrases {
            Some(Expansion::Shingle { min, max, unigrams }) => match phrase.len() {
                1 => unigrams,
                words => (min..=max).contains(&words),
            },
            _ => phrase.len() == 1,
        };
        if !made {
            return Ok(0);
        }
        let key: Vec<String> = phrase.iter().map(|word| word.to_string()).collect();
        if let Some(known) = self.known.borrow().get(&key) {
            return Ok(*known);
        }
        let field = self.field;
        let count = |segment: &Segment| {
            let infos: Result<Option<Vec<TermInfo>>> =
                phrase.iter().map(|word| segment.info(field, word)).collect();
            match infos? {
                Some(infos) => occurrences(&segment.inverted, &infos).map_err(read_error),
                None => Ok(0),
            }
        };
        let count = for_all(self.pool, &self.segments, count)?.into_iter().sum();
        self.known.borrow_mut().insert(key, count);
        Ok(count)
    }

    /// Whether the phrases its analyzer makes come without the words
    /// themselves.
    pub fn joins_words(&self) -> bool {
        self.phrases.is_some()
    }

    /// How many words the field has in all documents together, and about how
    /// many different ones, both with the phrases its analyzer makes. No
    /// one has counted those: a document with so many words has as many
    /// phrases, less the words of one after the first, and nearly all
    /// phrases are taken to be different.
    pub fn size(&self) -> (u64, u64) {
        let words: u64 = self.segments.iter().map(|segment| segment.size).sum();
        let different = self.segments.iter().map(|segment| segment.inverted.terms().num_terms()).max();
        let different = different.unwrap_or(0) as u64;
        let Some(Expansion::Shingle { min, max, unigrams }) = self.phrases else {
            return (words, different);
        };
        let phrases = (min..=max).map(|n| words.saturating_sub(self.docs * (n as u64 - 1))).sum();
        match unigrams {
            true => (words + phrases, different + phrases),
            false => (phrases, phrases),
        }
    }
}

/// How often words occur one after another in a segment.
fn occurrences(inverted: &InvertedIndexReader, infos: &[TermInfo]) -> std::io::Result<u64> {
    let detail = match infos.len() {
        1 => IndexRecordOption::WithFreqs,
        _ => IndexRecordOption::WithFreqsAndPositions,
    };
    let mut lists = Vec::with_capacity(infos.len());
    for (place, info) in infos.iter().enumerate() {
        let postings = inverted.read_postings_from_terminfo(info, detail)?;
        lists.push((place as u32, u64::from(info.doc_freq), postings));
    }
    // The rarest word leads.
    lists.sort_by_key(|(_, held, _)| *held);
    let Some(((place, held, leader), others)) = lists.split_first_mut() else { return Ok(0) };
    let (mut looked, mut count) = (0, 0u64);
    let mut starts: Vec<u32> = Vec::new();
    let mut positions: Vec<u32> = Vec::new();
    let mut doc = leader.doc();
    while doc != TERMINATED && looked < SAMPLE {
        looked += 1;
        if others.is_empty() {
            count += u64::from(leader.term_freq());
        } else if others
            .iter_mut()
            .all(|(_, _, other)| other.doc() == doc || (other.doc() < doc && other.seek(doc) == doc))
        {
            leader.positions(&mut starts);
            starts.retain(|at| at >= place);
            starts.iter_mut().for_each(|at| *at -= *place);
            for (place, _, other) in others.iter_mut() {
                other.positions(&mut positions);
                starts.retain(|start| positions.binary_search(&(start + *place)).is_ok());
            }
            count += starts.len() as u64;
        }
        doc = leader.advance();
    }
    Ok(match looked < *held {
        true => (u128::from(count) * u128::from(*held) / u128::from(looked.max(1))) as u64,
        false => count,
    })
}
