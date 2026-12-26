//! Words that an analyzer makes last of all and an index leaves out: the
//! beginnings of its words, or rows of them with a space between. They are
//! made here, and unlike others kept in memory with their documents.
//!
//! How many there will be nobody knows before. So memory is asked for on the
//! way, always with what the next step may need.

use std::hash::{BuildHasher, RandomState};

use hashbrown::HashTable;
use ruskdb_analysis::Expansion;
use ruskdb_common::Result;
use ruskdb_split::{Frequencies, read_error};
use tantivy::postings::Postings;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, TERMINATED};

use super::{Claim, by_document, each_doc};

/// What an array that grows may take while it moves: what it has, and twice as
/// much.
const MOVING: usize = 3;

/// Texts one after the other.
#[derive(Default)]
pub(super) struct List {
    text: Vec<u8>,
    /// Where each ends.
    ends: Vec<u32>,
}

impl List {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn get(&self, place: usize) -> &[u8] {
        let start = place.checked_sub(1).map_or(0, |before| self.ends[before] as usize);
        &self.text[start..self.ends[place] as usize]
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.len()).map(|place| self.get(place))
    }

    /// Where a text is among others in ascending order, or the next greater
    /// one, and whether it is the very same.
    pub fn find(&self, text: &[u8]) -> (usize, bool) {
        let (mut least, mut end) = (0, self.len());
        while least < end {
            let middle = least + (end - least) / 2;
            match self.get(middle) < text {
                true => least = middle + 1,
                false => end = middle,
            }
        }
        (least, least < self.len() && self.get(least) == text)
    }

    pub fn bytes(&self) -> u64 {
        (self.text.capacity() + self.ends.capacity() * 4) as u64
    }

    fn push(&mut self, text: &[u8]) {
        self.text.extend_from_slice(text);
        self.ends.push(self.text.len() as u32);
    }
}

/// What each document has of a list.
pub(super) struct Listed {
    pub list: List,
    /// Where the codes of each document start, and where the last ones end.
    pub starts: Vec<u32>,
    /// Places in the list, in ascending order and each once.
    pub codes: Vec<u32>,
}

/// Makes the words of a field and of its documents. Those that are in too few
/// documents or in too many are left out.
pub(super) fn make(
    index: &InvertedIndexReader,
    documents: u32,
    expansion: Expansion,
    frequencies: Frequencies,
    claim: &mut Claim<'_>,
) -> Result<Listed> {
    let mut made = match expansion {
        Expansion::Prefix { min, max } => beginnings(index, documents, (min, max), claim)?,
        Expansion::Shingle { min, max, unigrams } => {
            let sizes = |size: usize| (min..=max).contains(&size) || unigrams && size == 1;
            rows(index, documents, max, sizes, claim)?
        }
    };
    made.settle(frequencies);
    Ok(made)
}

impl Listed {
    /// What is needed next to this, whichever way it goes on: for each word
    /// its hash and a place in the table to look it up, or what it takes to
    /// put it in order.
    fn bytes(&self) -> usize {
        let Self { list, starts, codes } = self;
        let growing = list.text.capacity() + codes.capacity() * 4;
        MOVING * growing + list.ends.capacity() * 80 + starts.capacity() * 4
    }

    /// Gives every document its codes as `code` has them, if any, in order and
    /// each once.
    fn recode(&mut self, code: impl Fn(u32) -> Option<u32>) {
        let mut kept = 0;
        for doc in 0..self.starts.len() - 1 {
            let (first, mut last) = (kept, None);
            let own = self.starts[doc] as usize..self.starts[doc + 1] as usize;
            self.starts[doc] = first as u32;
            self.codes[own.clone()].sort_unstable_by_key(|number| code(*number));
            for place in own {
                let code = code(self.codes[place]);
                if let Some(some) = code.filter(|_| code != last) {
                    self.codes[kept] = some;
                    kept += 1;
                    last = code;
                }
            }
        }
        if let Some(end) = self.starts.last_mut() {
            *end = kept as u32;
        }
        self.codes.truncate(kept);
    }

    /// Puts the list in order, without the words that do not count.
    fn settle(&mut self, frequencies: Frequencies) {
        self.recode(Some);
        let mut documents = vec![0_u32; self.list.len()];
        self.codes.iter().for_each(|number| documents[*number as usize] += 1);
        let with_any = self.starts.windows(2).filter(|own| own[0] < own[1]).count();
        let (least, most) = match frequencies.takes_all() {
            true => (0, u32::MAX),
            false => frequencies.within(with_any as u32),
        };
        // Most are told apart by their first letters.
        let first_letters = |text: &[u8]| {
            let mut letters = [0; 8];
            letters.iter_mut().zip(text).for_each(|(to, from)| *to = *from);
            u64::from_be_bytes(letters)
        };
        let list = &self.list;
        let counting = (0..).zip(list.iter()).filter(|(number, _)| {
            let documents = documents[*number as usize];
            (least.max(1)..=most).contains(&documents)
        });
        let mut order: Vec<(u64, u32)> = Vec::with_capacity(list.len());
        order.extend(counting.map(|(number, text)| (first_letters(text), number)));
        let text = |number: u32| list.get(number as usize);
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| text(a.1).cmp(text(b.1))));

        let mut codes = documents;
        codes.fill(u32::MAX);
        let mut sorted = List::default();
        sorted.text.reserve_exact(order.iter().map(|(_, number)| text(*number).len()).sum());
        sorted.ends.reserve_exact(order.len());
        for (code, (_, number)) in (0..).zip(&order) {
            codes[*number as usize] = code;
            sorted.push(text(*number));
        }
        self.list = sorted;
        self.recode(|number| Some(codes[number as usize]).filter(|code| *code != u32::MAX));
        self.codes.shrink_to_fit();
    }
}

/// How many bytes the first `min` to `max` characters of a word have.
fn ends_of_beginnings(word: &[u8], (min, max): (usize, usize)) -> impl Iterator<Item = usize> + Clone {
    let ends_character = |at: &usize| word.get(*at).is_none_or(|next| next & 0xC0 != 0x80);
    (1..=word.len()).filter(ends_character).take(max).skip(min.saturating_sub(1))
}

/// Follows words in ascending order, in which those that begin alike are
/// neighbours: what is new of the beginnings of one is new altogether.
#[derive(Default)]
struct Followed {
    word: Vec<u8>,
    /// The numbers of its beginnings, from the shortest one on.
    numbers: Vec<u32>,
    known: u32,
}

impl Followed {
    /// Goes on to the next word, and calls `add` with each new beginning.
    fn go_to(&mut self, word: &[u8], sizes: (usize, usize), mut add: impl FnMut(&[u8])) {
        let alike = self.word.iter().zip(word).take_while(|(a, b)| a == b).count();
        let ends = ends_of_beginnings(word, sizes);
        let shared = ends.clone().take_while(|end| *end <= alike).count();
        self.numbers.truncate(shared);
        for end in ends.skip(shared) {
            self.numbers.push(self.known);
            self.known += 1;
            add(&word[..end]);
        }
        self.word.clear();
        self.word.extend_from_slice(word);
    }
}

fn beginnings(
    index: &InvertedIndexReader,
    documents: u32,
    sizes: (usize, usize),
    claim: &mut Claim<'_>,
) -> Result<Listed> {
    let mut made = Listed { list: List::default(), starts: Vec::new(), codes: Vec::new() };
    let (mut followed, mut codes) = (Followed::default(), 0);
    let mut words = index.terms().stream().map_err(read_error)?;
    while words.advance() {
        followed.go_to(words.key(), sizes, |text| made.list.push(text));
        codes += words.value().doc_freq as usize * followed.numbers.len();
        claim.hold(made.bytes() + codes * 4, codes.max(made.list.text.len()))?;
    }
    let of_words = |put: &mut dyn FnMut(DocId, u32)| {
        let mut followed = Followed::default();
        let mut words = index.terms().stream().map_err(read_error)?;
        while words.advance() {
            followed.go_to(words.key(), sizes, |_| ());
            if !followed.numbers.is_empty() {
                each_doc(index, words.value(), |doc| followed.numbers.iter().for_each(|n| put(doc, *n)))?;
            }
        }
        Ok(())
    };
    (made.starts, made.codes) = by_document(documents, of_words, |_| Ok(()))?;
    Ok(made)
}

/// Rows of words that are next to each other, of as many as `is_wanted` says
/// and up to `most`.
fn rows(
    index: &InvertedIndexReader,
    documents: u32,
    most: usize,
    is_wanted: impl Fn(usize) -> bool,
    claim: &mut Claim<'_>,
) -> Result<Listed> {
    let mut known = List::default();
    let mut words = index.terms().stream().map_err(read_error)?;
    while words.advance() {
        known.push(words.key());
        claim.hold(MOVING * known.bytes() as usize, known.text.len())?;
    }
    let mut before = known.bytes() as usize;
    // Where each word of a document is, and which it is.
    let of_words = |put: &mut dyn FnMut(DocId, (u32, u32))| {
        let mut words = index.terms().stream().map_err(read_error)?;
        let (mut word, mut places) = (0, Vec::new());
        while words.advance() {
            let option = IndexRecordOption::WithFreqsAndPositions;
            let mut docs = index.read_postings_from_terminfo(words.value(), option).map_err(read_error)?;
            while docs.doc() != TERMINATED {
                docs.positions(&mut places);
                places.iter().for_each(|place| put(docs.doc(), (*place, word)));
                docs.advance();
            }
            word += 1;
        }
        Ok(())
    };
    let (ends, mut words) = by_document(documents, of_words, |words| claim.hold(before + words * 8, words))?;
    before += words.len() * 8 + ends.len() * 4;

    let mut made =
        Listed { list: List::default(), starts: Vec::with_capacity(ends.len()), codes: Vec::new() };
    made.starts.push(0);
    let mut numbers = Numbers::default();
    let mut text = Vec::new();
    for own in ends.windows(2) {
        let own = &mut words[own[0] as usize..own[1] as usize];
        own.sort_unstable();
        for row in own.chunk_by(|(place, _), (next, _)| place + 1 == *next) {
            for first in 0..row.len() {
                text.clear();
                for (size, (_, word)) in (1..=most).zip(&row[first..]) {
                    if size > 1 {
                        text.push(b' ');
                    }
                    text.extend_from_slice(known.get(*word as usize));
                    if is_wanted(size) {
                        made.codes.push(numbers.of(&text, &mut made.list));
                    }
                }
                claim.hold(before + made.bytes(), made.codes.len().max(made.list.text.len()))?;
            }
        }
        made.starts.push(made.codes.len() as u32);
    }
    Ok(made)
}

/// Finds texts of a list.
#[derive(Default)]
struct Numbers {
    hashes: RandomState,
    /// The hash of each text, by its number.
    hash_of: Vec<u64>,
    table: HashTable<u32>,
}

impl Numbers {
    /// The number of a text, which gets one if it is new.
    fn of(&mut self, text: &[u8], list: &mut List) -> u32 {
        let hash = self.hashes.hash_one(text);
        let is_same = |number: &u32| list.get(*number as usize) == text;
        if let Some(number) = self.table.find(hash, is_same) {
            return *number;
        }
        let number = list.len() as u32;
        list.push(text);
        self.hash_of.push(hash);
        self.table.insert_unique(hash, number, |number| self.hash_of[*number as usize]);
        number
    }
}
