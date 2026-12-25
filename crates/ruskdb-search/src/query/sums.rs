//! What all words that match a pattern hold together.
//!
//! For the beginning of a word Elasticsearch may have one list of documents
//! where there is one here for every word that begins so, and those may be
//! tens of thousands. Segments never change, so their sum is worked out once
//! and kept: the next query for the same letter reads a single list as well.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasher, Hash, RandomState};
use std::sync::{Arc, LazyLock};

use tantivy::fieldnorm::FieldNormReader;
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::query::{BitSetDocSet, Bm25Weight, ConstScorer, Explanation, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, InvertedIndexReader, Score, SegmentReader, TERMINATED};
use tantivy_common::BitSet;

use super::automaton::Matcher;
use super::constant::no_match;
use super::similarity::lengths;
use crate::together::Segments;
use crate::words::Words;

/// Memory for the sums of each kind. The least used ones are dropped first,
/// and one that would take a good part of it is not kept.
const MOST_BYTES: usize = 24 << 20;

/// Stands for what was looked for.
pub(crate) type Mark = [u64; 2];

/// The keys are made up when the program starts, so that nobody can think of
/// two patterns with the same mark.
pub(crate) fn mark(of: &impl Hash) -> Mark {
    static KEYS: LazyLock<[RandomState; 2]> = LazyLock::new(|| [RandomState::new(), RandomState::new()]);
    KEYS.each_ref().map(|key| key.hash_one(of))
}

/// Sums of one kind that are known.
pub(super) struct Known<T> {
    sums: moka::sync::Cache<(SegmentId, Field, Mark), Arc<T>>,
    bytes: fn(&T) -> usize,
}

impl<T: Send + Sync + 'static> Known<T> {
    pub fn new(bytes: fn(&T) -> usize) -> Self {
        // An entry takes some memory itself.
        let weigh = move |_: &_, sum: &Arc<T>| u32::try_from(bytes(sum) + 200).unwrap_or(u32::MAX);
        let sums = moka::sync::Cache::builder().weigher(weigh).max_capacity(MOST_BYTES as u64).build();
        Self { sums, bytes }
    }

    pub fn get(&self, segment: &SegmentReader, field: Field, mark: Mark) -> Option<Arc<T>> {
        self.sums.get(&(segment.segment_id(), field, mark))
    }

    pub fn get_or(
        &self,
        segment: &SegmentReader,
        field: Field,
        mark: Mark,
        work_out: impl FnOnce() -> tantivy::Result<T>,
    ) -> tantivy::Result<Arc<T>> {
        if let Some(known) = self.get(segment, field, mark) {
            return Ok(known);
        }
        let sum = Arc::new(work_out()?);
        if (self.bytes)(&sum) <= MOST_BYTES / 4 {
            self.sums.insert((segment.segment_id(), field, mark), sum.clone());
        }
        Ok(sum)
    }
}

/// Calls `found` with every word of a segment that matches, and where its
/// documents are. The words are taken from memory if they are there.
fn each_word(
    segment: &SegmentReader,
    field: Field,
    matcher: &Matcher,
    mut found: impl FnMut(&[u8], &TermInfo) -> tantivy::Result<()>,
) -> tantivy::Result<()> {
    if let Some(words) = Words::at_hand(segment.segment_id(), field) {
        return words.each_accepted(matcher, found);
    }
    let inverted = segment.inverted_index(field)?;
    let mut stream = inverted.terms().search(matcher).into_stream()?;
    while stream.advance() {
        found(stream.key(), stream.value())?;
    }
    Ok(())
}

/// The same for words that are near a typed one or begin with it. Where all
/// words have to be looked at they are read into memory, as for every typo.
pub(super) fn each_typed_word(
    segment: &SegmentReader,
    field: Field,
    matcher: &Matcher,
    found: impl FnMut(&[u8], &TermInfo) -> tantivy::Result<()>,
) -> tantivy::Result<()> {
    if matcher.begins_with_any() {
        Words::of(segment, field)?;
    }
    each_word(segment, field, matcher, found)
}

/// Calls `found` with the documents of a word, and how often each has it if
/// `counted`.
pub(super) fn each_document(
    inverted: &InvertedIndexReader,
    word: &TermInfo,
    counted: bool,
    mut found: impl FnMut(DocId, u32),
) -> tantivy::Result<()> {
    let option = if counted { IndexRecordOption::WithFreqs } else { IndexRecordOption::Basic };
    let mut block = inverted.read_block_postings_from_terminfo(word, option)?;
    while !block.docs().is_empty() {
        for (n, doc) in block.docs().iter().enumerate() {
            found(*doc, if counted { block.freq(n) } else { 1 });
        }
        block.advance();
    }
    Ok(())
}

/// How many documents hold the most common of the words that match, or one
/// that is about as common.
pub(super) fn most_common(segments: &Segments<'_>, field: Field, matcher: &Matcher) -> tantivy::Result<u64> {
    /// Of a segment only so many words are remembered.
    const FEW: usize = 32;
    type Most = Vec<(u32, Vec<u8>)>;
    static MOST: LazyLock<Known<Most>> =
        LazyLock::new(|| Known::new(|most| most.iter().map(|(_, word)| word.len() + 48).sum()));
    let most_of = |segment: &SegmentReader| {
        let mut most: BinaryHeap<Reverse<(u32, Vec<u8>)>> = BinaryHeap::new();
        each_typed_word(segment, field, matcher, |word, info| {
            let held = info.doc_freq;
            if most.len() == FEW {
                match most.peek() {
                    Some(Reverse((least, _))) if *least < held => most.pop(),
                    _ => return Ok(()),
                };
            }
            most.push(Reverse((held, word.to_vec())));
            Ok(())
        })?;
        Ok(most.into_iter().map(|Reverse(word)| word).collect())
    };
    let mark = matcher.mark();
    let most = segments.recall(
        |segment| MOST.get(segment, field, mark),
        |segment| MOST.get_or(segment, field, mark, || most_of(segment)),
    )?;
    let mut held: HashMap<&[u8], u64> = HashMap::new();
    for (documents, word) in most.iter().flat_map(|most| most.iter()) {
        *held.entry(word).or_default() += u64::from(*documents);
    }
    Ok(held.into_values().max().unwrap_or(0))
}

/// Documents with any of some words.
enum Documents {
    /// Where so few take less memory than a bit for every document.
    Few(Vec<DocId>),
    Many(BitSet),
}

/// Documents with a word that matches, all as good as each other.
pub(crate) struct PatternWeight {
    pub field: Field,
    pub matcher: Arc<Matcher>,
}

impl PatternWeight {
    fn documents(&self, segment: &SegmentReader) -> tantivy::Result<BitSet> {
        static DOCUMENTS: LazyLock<Known<Documents>> = LazyLock::new(|| {
            Known::new(|documents| match documents {
                Documents::Few(documents) => documents.len() * 4,
                Documents::Many(documents) => documents.max_value() as usize / 8,
            })
        });
        let most = segment.max_doc();
        let mut read = None;
        let known = DOCUMENTS.get_or(segment, self.field, self.matcher.mark(), || {
            let inverted = segment.inverted_index(self.field)?;
            let mut all = BitSet::with_max_value(most);
            each_word(segment, self.field, &self.matcher, |_, word| {
                each_document(&inverted, word, false, |doc, _| {
                    all.insert(doc);
                })
            })?;
            let documents = match all.len() < most as usize / 32 {
                true => {
                    let mut few = BitSetDocSet::from(all.clone());
                    let next = std::iter::successors(Some(few.doc()), |_| Some(few.advance()));
                    Documents::Few(next.take_while(|doc| *doc != TERMINATED).collect())
                }
                false => Documents::Many(all.clone()),
            };
            read = Some(all);
            Ok(documents)
        })?;
        Ok(match (read, &*known) {
            (Some(read), _) => read,
            (None, Documents::Many(all)) => all.clone(),
            (None, Documents::Few(few)) => {
                let mut all = BitSet::with_max_value(most);
                for doc in few {
                    all.insert(*doc);
                }
                all
            }
        })
    }
}

impl Weight for PatternWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(self.documents(segment)?), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match self.documents(segment)?.contains(doc) {
            true => Ok(Explanation::new("the same score for every match", 1.0)),
            false => Err(no_match(doc)),
        }
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        let documents = self.documents(segment)?;
        Ok(match segment.alive_bitset() {
            Some(alive) => ConstScorer::new(BitSetDocSet::from(documents), 1.0).count(alive),
            None => documents.len() as u32,
        })
    }
}

/// How often documents have the one of some words that they have most often.
#[derive(Default)]
struct Often {
    docs: Vec<DocId>,
    /// Zero if they only have a word that is not counted.
    most: Vec<u16>,
}

/// The same while it is worked out.
struct Reading {
    of: u32,
    /// In any order, as long as they are few.
    some: Vec<(DocId, u16)>,
    /// One above how often, for every document of the segment.
    all: Vec<u16>,
}

impl Reading {
    fn add(&mut self, doc: DocId, often: u16) {
        if let Some(most) = self.all.get_mut(doc as usize) {
            *most = (*most).max(often.saturating_add(1));
            return;
        }
        self.some.push((doc, often));
        if self.some.len() > self.of as usize / 16 {
            self.all = vec![0; self.of as usize];
            for (doc, often) in std::mem::take(&mut self.some) {
                self.add(doc, often);
            }
        }
    }

    fn done(mut self) -> Often {
        let mut out = Often::default();
        self.some.sort_unstable_by_key(|(doc, often)| (*doc, Reverse(*often)));
        self.some.dedup_by_key(|(doc, _)| *doc);
        for (doc, often) in self.some {
            out.docs.push(doc);
            out.most.push(often);
        }
        for (doc, often) in self.all.iter().enumerate().filter(|(_, often)| **often > 0) {
            out.docs.push(doc as DocId);
            out.most.push(often - 1);
        }
        out.docs.shrink_to_fit();
        out.most.shrink_to_fit();
        out
    }
}

/// Documents with a word that matches. They count by the one they have most
/// often of `counted`, or `rest` if that is more.
pub(crate) struct OftenWeight {
    pub field: Field,
    pub matcher: Matcher,
    /// In order.
    pub counted: Vec<Vec<u8>>,
    pub similarity: Bm25Weight,
    pub rest: Score,
}

impl OftenWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<OftenScorer> {
        static OFTEN: LazyLock<Known<Often>> = LazyLock::new(|| Known::new(|often| often.docs.len() * 6));
        let mark = mark(&(self.matcher.mark(), &self.counted));
        let often = OFTEN.get_or(segment, self.field, mark, || {
            let inverted = segment.inverted_index(self.field)?;
            let mut reading = Reading { of: segment.max_doc(), some: Vec::new(), all: Vec::new() };
            // Both are in order.
            let mut counted = self.counted.iter().peekable();
            each_word(segment, self.field, &self.matcher, |word, info| {
                while counted.next_if(|next| next.as_slice() < word).is_some() {}
                let counted = counted.next_if(|next| next.as_slice() == word).is_some();
                each_document(&inverted, info, counted, |doc, often| {
                    reading.add(doc, if counted { often.min(u32::from(u16::MAX) - 1) as u16 } else { 0 });
                })
            })?;
            Ok(reading.done())
        })?;
        Ok(OftenScorer {
            often,
            at: 0,
            lengths: lengths(segment, self.field)?,
            similarity: self.similarity.boost_by(boost),
            rest: self.rest * boost,
        })
    }
}

impl Weight for OftenWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(self.open(segment, boost)?))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut found = self.open(segment, 1.0)?;
        if found.seek(doc) != doc {
            return Err(no_match(doc));
        }
        match found.often.most[found.at] {
            0 => Ok(Explanation::new("a word that begins so, but is not one of the most common", self.rest)),
            often => Ok(found.similarity.explain(found.lengths.fieldnorm_id(doc), u32::from(often))),
        }
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        let mut found = self.open(segment, 1.0)?;
        Ok(match segment.alive_bitset() {
            Some(alive) => found.count(alive),
            None => found.often.docs.len() as u32,
        })
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let found = self.open(segment, 1.0)?;
        // Most have it once.
        let once: Vec<Score> = (0..=u8::MAX).map(|length| found.similarity.score(length, 1)).collect();
        for (doc, often) in found.often.docs.iter().zip(&found.often.most) {
            let score = match often {
                0 => found.rest,
                1 => once[usize::from(found.lengths.fieldnorm_id(*doc))].max(found.rest),
                often => found.of(*doc, *often),
            };
            if score > threshold {
                threshold = callback(*doc, score);
            }
        }
        Ok(())
    }
}

struct OftenScorer {
    often: Arc<Often>,
    at: usize,
    lengths: FieldNormReader,
    similarity: Bm25Weight,
    rest: Score,
}

impl OftenScorer {
    fn of(&self, doc: DocId, often: u16) -> Score {
        match often {
            0 => self.rest,
            often => self.similarity.score(self.lengths.fieldnorm_id(doc), u32::from(often)).max(self.rest),
        }
    }
}

/// How many of `docs`, which are in order, are before `target`. It is often
/// close.
pub(super) fn passed(docs: &[DocId], target: DocId) -> usize {
    let mut reach = 8;
    while docs.get(reach).is_some_and(|doc| *doc < target) {
        reach *= 4;
    }
    let from = if reach == 8 { 0 } else { reach / 4 };
    let near = &docs[from..docs.len().min(reach + 1)];
    from + match reach {
        8 => near.iter().take_while(|doc| **doc < target).count(),
        _ => near.partition_point(|doc| *doc < target),
    }
}

impl DocSet for OftenScorer {
    fn advance(&mut self) -> DocId {
        self.at += usize::from(self.at < self.often.docs.len());
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.at += passed(&self.often.docs[self.at..], target);
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.often.docs.get(self.at).copied().unwrap_or(TERMINATED)
    }

    fn size_hint(&self) -> u32 {
        self.often.docs.len() as u32
    }
}

impl Scorer for OftenScorer {
    fn score(&mut self) -> Score {
        self.often.most.get(self.at).map_or(0.0, |often| self.of(self.often.docs[self.at], *often))
    }
}

#[cfg(test)]
mod tests {
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{Index, TantivyDocument, doc};

    use super::super::automaton::{DEFAULT_STATES, Effort, prefix};
    use super::*;

    const DOCS: u32 = 6_000;

    /// Every third document has none of them, some have a word twice.
    fn words(n: u32) -> Vec<String> {
        match n % 3 {
            0 => vec!["other".into()],
            _ => vec![format!("ca{}", n / 7), format!("ca{}", n % 7), format!("cb{}", n / 50), "z".into()],
        }
    }

    fn all_of(scorer: &mut dyn Scorer, step: u32) -> Vec<(DocId, Score)> {
        let mut found = Vec::new();
        while scorer.doc() != TERMINATED {
            found.push((scorer.doc(), scorer.score()));
            if step == 1 {
                scorer.advance()
            } else {
                scorer.seek(scorer.doc() + step)
            };
        }
        found
    }

    #[test]
    fn a_sum_is_what_the_words_are_one_by_one() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("t", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 20_000_000).unwrap();
        for n in 0..DOCS {
            writer.add_document(doc!(field => words(n).join(" "))).unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let [segment] = searcher.segment_readers() else { panic!("one segment") };
        let similarity = Bm25Weight::for_one_term(10, 6_000, 3.0);
        // In most documents, in few, and in none.
        for text in ["c", "cb1", "x"] {
            let matcher = || prefix(text, false, &mut Effort::new(DEFAULT_STATES)).ok().unwrap();
            let begin_so =
                |n: u32| words(n).into_iter().filter(|word| word.starts_with(text)).collect::<Vec<_>>();
            let with_any: Vec<DocId> = (0..DOCS).filter(|n| !begin_so(*n).is_empty()).collect();
            let plain = PatternWeight { field, matcher: Arc::new(matcher()) };
            let counted: Vec<Vec<u8>> = ["ca1", "ca2", "ca3", "cb11"].map(Vec::from).into();
            let often = |n: u32| {
                let held = begin_so(n);
                let times = |one: &Vec<u8>| held.iter().filter(|word| word.as_bytes() == one).count();
                counted.iter().map(times).max().unwrap() as u32
            };
            let length = segment.get_fieldnorms_reader(field).unwrap();
            let score = |n: u32| match often(n) {
                0 => 0.1,
                often => similarity.score(length.fieldnorm_id(n), often).max(0.1),
            };
            let scored = OftenWeight {
                field,
                matcher: matcher(),
                counted: counted.clone(),
                similarity: similarity.clone(),
                rest: 0.1,
            };
            // The second time they are known.
            for _ in 0..2 {
                assert_eq!(plain.count(segment).unwrap() as usize, with_any.len());
                assert_eq!(scored.count(segment).unwrap() as usize, with_any.len());
                let same: Vec<_> = with_any.iter().map(|n| (*n, 2.0)).collect();
                assert_eq!(all_of(&mut *plain.scorer(segment, 2.0).unwrap(), 1), same);
                let wanted: Vec<_> = with_any.iter().map(|n| (*n, score(*n))).collect();
                assert_eq!(all_of(&mut *scored.scorer(segment, 1.0).unwrap(), 1), wanted);
                for step in [2, 40, 1_500] {
                    let mut sought: Vec<(DocId, Score)> = Vec::new();
                    for next in &wanted {
                        if sought.last().is_none_or(|(doc, _)| doc + step <= next.0) {
                            sought.push(*next);
                        }
                    }
                    assert_eq!(all_of(&mut *scored.scorer(segment, 1.0).unwrap(), step), sought, "{step}");
                }
                let (mut best, mut threshold) = (Vec::new(), 0.5);
                scored
                    .for_each_pruning(threshold, segment, &mut |doc, score| {
                        best.push((doc, score));
                        threshold = score;
                        score
                    })
                    .unwrap();
                let mut threshold = 0.5;
                let rises = |(_, score): &&(DocId, Score)| {
                    *score > threshold && {
                        threshold = *score;
                        true
                    }
                };
                assert_eq!(best, wanted.iter().filter(rises).copied().collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn documents_are_passed_over_like_one_by_one() {
        let docs: Vec<DocId> = (0..500).map(|n| n * 3).collect();
        for from in [0, 1, 7, 100, 499, 500] {
            for target in [0, 1, 3, 20, 21, 25, 299, 300, 1_497, 1_498, 9_999] {
                let expected = docs[from..].iter().take_while(|doc| **doc < target).count();
                assert_eq!(passed(&docs[from..], target), expected, "{from} {target}");
            }
        }
    }
}
