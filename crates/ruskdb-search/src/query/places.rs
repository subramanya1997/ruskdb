//! Where words stand in the documents of a segment.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Arc, LazyLock};

use tantivy::postings::{Postings, SegmentPostings, TermInfo};
use tantivy::schema::{Field, FieldType, IndexRecordOption};
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED};

use super::automaton::Matcher;
use super::positions::Wanted;
use super::sums::{Known, each_document, each_typed_word, mark, passed};
use crate::phrase::catch_up;

/// Of all words that match a pattern, those in fewer documents are always
/// read at once. Tens of thousands may begin with the same letter, and a
/// reader for each would take more memory than what it reads.
const RARE: u32 = 512;
/// The others are as well up to this many places.
const AT_ONCE: usize = if cfg!(test) { 4_000 } else { 1 << 18 };

/// What has to be known of the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Detail {
    /// How often they occur.
    Often,
    /// Where as well.
    Places,
}

/// Many words that count as one, read at once.
#[derive(Default)]
struct Read {
    docs: Vec<DocId>,
    /// How often they occur in each of these and all before.
    ends: Vec<u32>,
    /// Where, if that has to be known.
    places: Vec<u32>,
    /// Those in so many documents that they are only read as far as needed.
    common: Vec<TermInfo>,
}

impl Read {
    fn new(
        segment: &SegmentReader,
        field: Field,
        matcher: &Matcher,
        detail: Detail,
    ) -> tantivy::Result<Self> {
        let inverted = segment.inverted_index(field)?;
        let mut common = Vec::new();
        // Each with a place, or how often it is there.
        let mut found: Vec<(DocId, u32)> = Vec::new();
        let mut here = Vec::new();
        each_typed_word(segment, field, matcher, |_, word| {
            if word.doc_freq >= RARE && found.len() + word.doc_freq as usize > AT_ONCE {
                common.push(word.clone());
                return Ok(());
            }
            if detail == Detail::Often {
                return each_document(&inverted, word, true, |doc, often| found.push((doc, often)));
            }
            let option = IndexRecordOption::WithFreqsAndPositions;
            let mut word = inverted.read_postings_from_terminfo(word, option)?;
            while word.doc() != TERMINATED {
                word.positions(&mut here);
                found.extend(here.iter().map(|place| (word.doc(), *place)));
                word.advance();
            }
            Ok(())
        })?;
        found.sort_unstable();
        let mut read = Self { common, ..Self::default() };
        let mut all = 0_u32;
        for (doc, number) in &found {
            if read.docs.last() != Some(doc) {
                read.docs.push(*doc);
                read.ends.push(all);
            }
            all = all.saturating_add(if detail == Detail::Often { *number } else { 1 });
            if let Some(end) = read.ends.last_mut() {
                *end = all;
            }
        }
        if detail == Detail::Places {
            read.places = found.iter().map(|(_, place)| *place).collect();
        }
        read.docs.shrink_to_fit();
        read.ends.shrink_to_fit();
        Ok(read)
    }

    fn bytes(&self) -> usize {
        (self.docs.len() + self.ends.len() + self.places.len()) * 4
            + self.common.len() * size_of::<TermInfo>()
    }

    /// The occurrences in one of the documents.
    fn range(&self, at: usize) -> std::ops::Range<usize> {
        at.checked_sub(1).map_or(0, |before| self.ends[before] as usize)..self.ends[at] as usize
    }
}

/// Where any of some words stand in the documents of a segment.
pub(super) struct Words {
    postings: Vec<SegmentPostings>,
    /// Those of them that are at the current document.
    here: Vec<usize>,
    /// The others, by the document they are at.
    ahead: BinaryHeap<Reverse<(DocId, usize)>>,
    read: Arc<Read>,
    /// The first document of `read` that is not before the current one.
    next: usize,
    doc: DocId,
    /// All words of a value are in the first place there is.
    placeless: bool,
}

impl Words {
    pub fn open(segment: &SegmentReader, words: &Wanted, detail: Detail) -> tantivy::Result<Self> {
        static READ: LazyLock<Known<Read>> = LazyLock::new(|| Known::new(Read::bytes));
        let field = words.field().map(|field| segment.schema().get_field_entry(field).field_type());
        let kept = field.and_then(FieldType::get_index_record_option);
        let placeless = kept.is_some_and(|kept| !kept.has_positions());
        let detail = if placeless { Detail::Often } else { detail };
        let option = match detail {
            Detail::Often => IndexRecordOption::WithFreqs,
            Detail::Places => IndexRecordOption::WithFreqsAndPositions,
        };
        let (mut postings, mut read) = (Vec::new(), Arc::default());
        if let Wanted::Every { field, matcher, .. } = words {
            let work_out = || Read::new(segment, *field, matcher, detail);
            read = READ.get_or(segment, *field, mark(&(matcher.mark(), detail)), work_out)?;
            let inverted = segment.inverted_index(*field)?;
            for word in &read.common {
                postings.push(inverted.read_postings_from_terminfo(word, option)?);
            }
        } else {
            for term in words.terms() {
                let inverted = segment.inverted_index(term.field())?;
                postings.extend(inverted.read_postings(term, option)?);
            }
        }
        let ahead = postings.iter().enumerate().map(|(n, postings)| Reverse((postings.doc(), n)));
        let ahead = ahead.collect();
        let mut words = Self { postings, here: Vec::new(), ahead, read, next: 0, doc: 0, placeless };
        words.settle();
        Ok(words)
    }

    /// How many documents hold any of the words, at most.
    pub fn size(&self) -> u32 {
        let read = self.read.docs.len() as u32;
        self.postings.iter().fold(read, |sum, word| sum.saturating_add(word.doc_freq()))
    }

    /// The first document at or after `target`, never one before the
    /// current one.
    pub fn seek_to(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        if let ([only], []) = (&mut self.postings[..], &self.read.docs[..]) {
            self.doc = catch_up(only, target);
            return self.doc;
        }
        while let Some(n) = self.here.pop() {
            self.move_to(n, target);
        }
        while let Some(&Reverse((doc, n))) = self.ahead.peek()
            && doc < target
        {
            self.ahead.pop();
            self.move_to(n, target);
        }
        self.next += passed(&self.read.docs[self.next..], target);
        self.settle();
        self.doc
    }

    fn move_to(&mut self, n: usize, target: DocId) {
        let doc = catch_up(&mut self.postings[n], target);
        if doc != TERMINATED {
            self.ahead.push(Reverse((doc, n)));
        }
    }

    fn settle(&mut self) {
        let read = self.read.docs.get(self.next).copied().unwrap_or(TERMINATED);
        self.doc = self.ahead.peek().map_or(read, |Reverse((doc, _))| read.min(*doc));
        while let Some(&Reverse((doc, n))) = self.ahead.peek()
            && doc == self.doc
        {
            self.ahead.pop();
            self.here.push(n);
        }
    }

    /// The occurrences in the current document of words that are read.
    fn read_here(&self) -> std::ops::Range<usize> {
        match self.read.docs.get(self.next) {
            Some(doc) if *doc == self.doc => self.read.range(self.next),
            _ => 0..0,
        }
    }

    /// How often the words occur in the current document.
    pub fn frequency(&self) -> u32 {
        let read = self.read_here().len() as u32;
        self.here.iter().fold(read, |sum, n| sum.saturating_add(self.postings[*n].term_freq()))
    }

    /// Where, in order.
    pub fn positions(&mut self, out: &mut Vec<u32>) {
        out.clear();
        let read = self.read_here();
        if self.placeless {
            out.extend((!self.here.is_empty() || !read.is_empty()).then_some(0));
            return;
        }
        let parts = self.here.len() + usize::from(!read.is_empty());
        out.extend_from_slice(&self.read.places[read]);
        for n in &self.here {
            self.postings[*n].append_positions_with_offset(0, out);
        }
        if parts > 1 {
            out.sort_unstable();
        }
    }
}

#[cfg(test)]
mod tests {
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{Index, TantivyDocument, doc};

    use super::super::automaton::{DEFAULT_STATES, Effort, prefix};
    use super::*;

    /// Whether they are read at once or not.
    #[test]
    fn all_words_with_a_beginning_are_as_one() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("t", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 20_000_000).unwrap();
        // None from 2,000 to 5,000. By the time that `common` is looked at,
        // enough has been read at once.
        let words = |n: u32| match n {
            2_000..5_000 => vec!["other".to_string()],
            _ => {
                let rare = [format!("c{n}"), "other".into(), format!("c{}", n / 3)];
                let common = (n % 5 < 3).then(|| "common".to_string());
                rare.into_iter().chain(common).collect()
            }
        };
        for n in 0..8_000 {
            writer.add_document(doc!(field => words(n).join(" "))).unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let [segment] = searcher.segment_readers() else { panic!("one segment") };
        let wanted = |n: u32| {
            let places = words(n).into_iter().zip(0..).filter(|(word, _)| word.starts_with('c'));
            places.map(|(_, place)| place).collect::<Vec<u32>>()
        };
        let matcher = Arc::new(prefix("c", false, &mut Effort::new(DEFAULT_STATES)).unwrap());
        for step in [1, 2, 9, 700, 3_100] {
            let every = Wanted::Every { field, matcher: matcher.clone(), typed: Vec::new() };
            let mut all = Words::open(segment, &every, Detail::Places).unwrap();
            let mut counted = Words::open(segment, &every, Detail::Often).unwrap();
            assert_eq!((all.postings.len(), counted.postings.len()), (1, 1));
            let (mut target, mut places) = (0, Vec::new());
            while target < 8_000 {
                let next = (target..8_000).find(|n| !wanted(*n).is_empty());
                assert_eq!(all.seek_to(target), next.unwrap_or(TERMINATED), "{step} {target}");
                let Some(next) = next else { break };
                all.positions(&mut places);
                assert_eq!(places, wanted(next));
                assert_eq!(all.frequency() as usize, places.len());
                assert_eq!((counted.seek_to(target), counted.frequency() as usize), (next, places.len()));
                target = next + step;
            }
        }
    }
}
