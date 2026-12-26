//! The words of texts document by document, for fields whose mapping asks for
//! it with `fielddata`.
//!
//! An index has the documents of each word. Here it is turned round: each
//! document has the codes of its words, which are their places in the
//! dictionary. That stays where it is. The codes are made when the first
//! request asks for them, and kept in memory.
//!
//! There is a limit for all of them together. What a segment takes is known
//! from its dictionary, so room is made, or the request refused, before
//! anything is built. What has not been read for a while goes first, but
//! nothing that was read just now: a request that needs more than there is
//! would only drop its own.
//!
//! Words that the index leaves out are another matter, see [`made`].

mod made;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ruskdb_common::{Problem, Result};
use ruskdb_split::{Fielddata, Frequencies, column_and_key, read_error};
use tantivy::columnar::column_index::MultiValueIndex;
use tantivy::columnar::{Column, ColumnIndex, ColumnValues};
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::schema::IndexRecordOption;
use tantivy::termdict::TermDictionary;
use tantivy::{DocId, DocSet, InvertedIndexReader, SegmentReader, TERMINATED};

use self::made::{List, Listed};
use crate::texts::accepts;

/// Memory for all of it, unless a node is told otherwise.
pub const USUAL_LIMIT: u64 = 512 << 20;
/// How long what was read stays, whoever needs room.
const REST: Duration = Duration::from_secs(60);
/// How many segments and fields are remembered though nothing is held of them.
const MAX_SLOTS: usize = 100_000;

static SHELF: LazyLock<Shelf> = LazyLock::new(|| Shelf::new(USUAL_LIMIT, REST));

/// How much memory there is for the words of texts by document.
pub fn limit_fielddata(bytes: u64) {
    SHELF.room.limit.store(bytes, Ordering::Relaxed);
}

/// What there is of a field in a segment.
#[derive(Clone, Debug)]
pub(crate) struct Held {
    pub segment: SegmentId,
    pub field: String,
    /// None if it had to go, or was never let in.
    pub bytes: u64,
    /// How often it had to make room for others.
    pub evictions: u64,
}

pub(crate) fn is_empty() -> bool {
    SHELF.slots.lock().is_empty()
}

pub(crate) fn held() -> Vec<Held> {
    SHELF.held()
}

/// Frees the memory of these segments for the fields that `is_meant` takes.
pub(crate) fn clear(segments: &HashSet<SegmentId>, is_meant: impl Fn(&str) -> bool) {
    SHELF.clear(segments, is_meant);
}

/// Forgets segments that are gone.
pub(crate) fn forget(segments: &HashSet<SegmentId>) {
    SHELF.slots.lock().retain(|key, _| !segments.contains(&key.segment));
}

/// The codes of the words of each document of a segment.
pub(crate) struct Uninverted {
    pub ords: Column<u64>,
    words: Words,
    space: Space,
}

enum Words {
    Index(Known),
    /// In ascending order.
    Made(List),
}

/// The words that an index has.
struct Known {
    index: Arc<InvertedIndexReader>,
    /// Where the words with a code are in the dictionary, if not all have one.
    places: Option<Box<[u32]>>,
    /// How many have one.
    count: u32,
}

struct Codes {
    codes: Box<[u32]>,
    last: u64,
}

impl Codes {
    /// A column of codes below `count`, of which those of each document begin
    /// where `starts` says.
    fn column(self, starts: &[u32]) -> Column<u64> {
        // The only way there is to make one of what is in memory.
        let index = ColumnIndex::Multivalued(MultiValueIndex::for_test(starts));
        Column { index, values: Arc::new(self) }
    }
}

impl ColumnValues<u64> for Codes {
    #[inline]
    fn get_val(&self, row: u32) -> u64 {
        self.codes[row as usize].into()
    }

    fn min_value(&self) -> u64 {
        0
    }

    fn max_value(&self) -> u64 {
        self.last
    }

    fn num_vals(&self) -> u32 {
        self.codes.len() as u32
    }
}

/// What the dictionary says of the words that count.
#[derive(Clone, Copy, Default)]
struct Extent {
    words: u64,
    /// How many documents each of them has, summed up.
    entries: u64,
    /// Whether there are others.
    is_part: bool,
}

impl Extent {
    /// Bytes that are needed to build it, and that remain.
    fn bytes(&self, documents: u32) -> (u64, u64) {
        let places = if self.is_part { self.words * 4 } else { 0 };
        let codes = self.entries * 4 + places;
        let (building, remaining) = bytes_of_starts(documents);
        (codes + building, codes + remaining)
    }
}

/// The bytes for where the codes of each document start, which is counted and
/// then packed.
fn bytes_of_starts(documents: u32) -> (u64, u64) {
    (u64::from(documents) * 28 + 64, u64::from(documents) * 5 + 64)
}

/// How many documents a word has to be in to count.
type Within = Option<(u32, u32)>;

fn counts(within: Within, info: &TermInfo) -> bool {
    within.is_none_or(|(least, most)| (least..=most).contains(&info.doc_freq))
}

impl Uninverted {
    /// `name` is what the column goes by. `None` if no document of the segment
    /// has a word that counts.
    pub fn open(segment: &SegmentReader, name: &str, fielddata: Fielddata) -> Result<Option<Arc<Self>>> {
        SHELF.open(segment, name, fielddata)
    }

    fn within(index: &InvertedIndexReader, documents: u32, frequencies: Frequencies) -> Result<Within> {
        if frequencies.takes_all() {
            return Ok(None);
        }
        let mut has_any = vec![0_u64; documents.div_ceil(64) as usize];
        let mut words = index.terms().stream().map_err(read_error)?;
        while words.advance() {
            each_doc(index, words.value(), |doc| has_any[doc as usize / 64] |= 1 << (doc % 64))?;
        }
        Ok(Some(frequencies.within(has_any.iter().map(|some| some.count_ones()).sum())))
    }

    fn extent(index: &InvertedIndexReader, within: Within) -> Result<Extent> {
        let mut extent = Extent::default();
        let mut words = index.terms().stream().map_err(read_error)?;
        while words.advance() {
            if counts(within, words.value()) {
                extent.words += 1;
                extent.entries += u64::from(words.value().doc_freq);
            } else {
                extent.is_part = true;
            }
        }
        Ok(extent)
    }

    fn build(
        index: Arc<InvertedIndexReader>,
        documents: u32,
        within: Within,
        extent: Extent,
        mut space: Space,
    ) -> Result<Self> {
        let of_words = |put: &mut dyn FnMut(DocId, u32)| {
            let mut code = 0;
            let mut words = index.terms().stream().map_err(read_error)?;
            while words.advance() {
                if counts(within, words.value()) {
                    each_doc(&index, words.value(), |doc| put(doc, code))?;
                    code += 1;
                }
            }
            Ok(())
        };
        let (starts, codes) = by_document(documents, of_words, |_| Ok(()))?;
        let mut places = None;
        if extent.is_part {
            let mut counting = Vec::with_capacity(extent.words as usize);
            let mut words = index.terms().stream().map_err(read_error)?;
            while words.advance() {
                if counts(within, words.value()) {
                    counting.push(words.term_ord() as u32);
                }
            }
            places = Some(counting.into_boxed_slice());
        }
        let codes = Codes { codes: codes.into_boxed_slice(), last: extent.words.saturating_sub(1) };
        let ords = codes.column(&starts);
        drop(starts);
        space.keep(extent.bytes(documents).1);
        Ok(Self { ords, words: Words::Index(Known { index, places, count: extent.words as u32 }), space })
    }

    fn of_made(made: Listed, documents: u32, mut space: Space) -> Self {
        let Listed { list, starts, codes } = made;
        let bytes = list.bytes() + codes.len() as u64 * 4 + bytes_of_starts(documents).1;
        let last = (list.len() as u64).saturating_sub(1);
        let ords = Codes { codes: codes.into_boxed_slice(), last }.column(&starts);
        drop(starts);
        space.keep(bytes);
        Self { ords, words: Words::Made(list), space }
    }

    pub fn len(&self) -> u64 {
        match &self.words {
            Words::Index(known) => known.count.into(),
            Words::Made(list) => list.len() as u64,
        }
    }

    /// The code of a text, or of the next greater one, and whether it is the
    /// very same. More than any there is if none is greater.
    pub fn find(&self, text: &str) -> Result<(u64, bool)> {
        match &self.words {
            Words::Index(known) => known.find(text),
            Words::Made(list) => {
                let (code, is_same) = list.find(text.as_bytes());
                Ok((code as u64, is_same))
            }
        }
    }

    /// Calls `each` with the texts of some codes, in ascending order.
    pub fn read(&self, codes: &[u64], mut each: impl FnMut(&[u8])) -> Result<()> {
        match &self.words {
            Words::Index(known) => known.read(codes, each),
            Words::Made(list) => {
                codes.iter().for_each(|code| each(list.get(*code as usize)));
                Ok(())
            }
        }
    }

    /// Calls `each` with the code and text of every word.
    pub fn all(&self, mut each: impl FnMut(u64, &[u8])) -> Result<()> {
        match &self.words {
            Words::Index(known) => known.all(each),
            Words::Made(list) => {
                (0..).zip(list.iter()).for_each(|(code, text)| each(code, text));
                Ok(())
            }
        }
    }

    /// Calls `each` with the codes of the words that `pattern` accepts.
    pub fn fitting<A>(&self, pattern: &A, mut each: impl FnMut(u64)) -> Result<()>
    where
        A: tantivy_fst::Automaton<State: Clone>,
    {
        match &self.words {
            Words::Index(known) => known.fitting(pattern, each),
            Words::Made(list) => {
                let fitting = (0..).zip(list.iter()).filter(|(_, text)| accepts(pattern, text));
                fitting.for_each(|(code, _)| each(code));
                Ok(())
            }
        }
    }
}

impl Known {
    fn dictionary(&self) -> &TermDictionary {
        self.index.terms()
    }

    fn place_of(&self, code: u64) -> u64 {
        self.places.as_ref().map_or(code, |places| places[code as usize].into())
    }

    /// The code of the word at a place, or of the next one that has any, and
    /// whether it is the very same.
    fn code_at(&self, place: u64) -> (u64, bool) {
        let Some(places) = &self.places else { return (place, true) };
        match places.binary_search_by(|known| u64::from(*known).cmp(&place)) {
            Ok(code) => (code as u64, true),
            Err(code) => (code as u64, false),
        }
    }

    fn find(&self, text: &str) -> Result<(u64, bool)> {
        let mut words = self.dictionary().range().ge(text).into_stream().map_err(read_error)?;
        if !words.advance() {
            return Ok((self.count.into(), false));
        }
        let is_same = words.key() == text.as_bytes();
        let (code, has_code) = self.code_at(words.term_ord());
        Ok((code, is_same && has_code))
    }

    fn read(&self, codes: &[u64], mut each: impl FnMut(&[u8])) -> Result<()> {
        // A look-up reads a block of the dictionary up to the word.
        const LOOK_UP: usize = 256;
        if codes.len() < (self.count as usize) / LOOK_UP + 2 {
            let mut text = Vec::new();
            for code in codes {
                if self.dictionary().ord_to_term(self.place_of(*code), &mut text).map_err(read_error)? {
                    each(&text);
                }
            }
            return Ok(());
        }
        let mut wanted = codes.iter().peekable();
        let mut words = self.dictionary().stream().map_err(read_error)?;
        while let Some(code) = wanted.peek() {
            if !words.advance() {
                break;
            }
            if words.term_ord() == self.place_of(**code) {
                let code = **code;
                while wanted.next_if(|next| **next == code).is_some() {
                    each(words.key());
                }
            }
        }
        Ok(())
    }

    fn all(&self, mut each: impl FnMut(u64, &[u8])) -> Result<()> {
        let mut words = self.dictionary().stream().map_err(read_error)?;
        while words.advance() {
            if let (code, true) = self.code_at(words.term_ord()) {
                each(code, words.key());
            }
        }
        Ok(())
    }

    fn fitting<A>(&self, pattern: &A, mut each: impl FnMut(u64)) -> Result<()>
    where
        A: tantivy_fst::Automaton<State: Clone>,
    {
        let mut words = self.dictionary().search(pattern).into_stream().map_err(read_error)?;
        while words.advance() {
            if let (code, true) = self.code_at(words.term_ord()) {
                each(code);
            }
        }
        Ok(())
    }
}

fn each_doc(index: &InvertedIndexReader, info: &TermInfo, mut each: impl FnMut(DocId)) -> Result<()> {
    let mut docs = index.read_postings_from_terminfo(info, IndexRecordOption::Basic).map_err(read_error)?;
    while docs.doc() != TERMINATED {
        each(docs.doc());
        docs.advance();
    }
    Ok(())
}

/// Puts what `of_words` gives word by word in the order of documents. Tells
/// where that of each one starts, and where the last ends. It is asked twice,
/// and in between `room` for how many there are.
fn by_document<T: Copy + Default>(
    documents: u32,
    of_words: impl Fn(&mut dyn FnMut(DocId, T)) -> Result<()>,
    room: impl FnOnce(usize) -> Result<()>,
) -> Result<(Vec<u32>, Vec<T>)> {
    // One place late: while things are put down it is where the next one goes.
    let mut starts = vec![0_u32; documents as usize + 2];
    let mut count = 0;
    of_words(&mut |doc, _| {
        starts[doc as usize + 2] += 1;
        count += 1;
    })?;
    room(count)?;
    for place in 1..starts.len() {
        starts[place] += starts[place - 1];
    }
    let mut all = vec![T::default(); count];
    of_words(&mut |doc, one| {
        let next = &mut starts[doc as usize + 1];
        all[*next as usize] = one;
        *next += 1;
    })?;
    starts.pop();
    Ok((starts, all))
}

/// How much memory is taken, by what is kept and by what is being built or
/// read though it is kept no longer.
struct Room {
    taken: AtomicU64,
    limit: AtomicU64,
}

/// Some of it, until it is dropped.
struct Space {
    room: Arc<Room>,
    bytes: u64,
}

impl Space {
    /// Gives back all but so many bytes.
    fn keep(&mut self, bytes: u64) {
        let rest = self.bytes.saturating_sub(bytes);
        self.room.taken.fetch_sub(rest, Ordering::Relaxed);
        self.bytes -= rest;
    }

    fn join(&mut self, mut other: Self) {
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        self.room.taken.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    segment: SegmentId,
    /// The name of the field and which words count.
    name: Box<str>,
}

impl Key {
    fn field(&self) -> &str {
        column_and_key(&self.name).0
    }
}

#[derive(Default)]
enum State {
    #[default]
    New,
    /// There was no room when it was last asked for. It has not changed since.
    Known(Within, Extent),
    /// The same for words that have to be made: so many bytes were too many.
    Wanted(u64),
    Made(Option<Arc<Uninverted>>),
}

/// Locked while it is built, so that others wait for it and do not build it as
/// well.
struct Slot {
    state: Mutex<State>,
    read_at: Mutex<Instant>,
    evictions: AtomicU64,
}

impl Default for Slot {
    fn default() -> Self {
        Self { state: Mutex::default(), read_at: Mutex::new(Instant::now()), evictions: AtomicU64::new(0) }
    }
}

impl Slot {
    /// The bytes it takes. Not known while it is built.
    fn bytes(&self) -> Option<u64> {
        Some(match &*self.state.try_lock()? {
            State::Made(Some(made)) => made.space.bytes,
            _ => 0,
        })
    }

    /// The same if nobody reads it and there is something to gain.
    fn idle_bytes(&self) -> Option<u64> {
        match &*self.state.try_lock()? {
            State::Made(Some(made)) if Arc::strong_count(made) == 1 => Some(made.space.bytes),
            _ => None,
        }
    }

    fn empty(&self) {
        if let Some(mut state) = self.state.try_lock() {
            *state = State::New;
        }
    }
}

struct Shelf {
    room: Arc<Room>,
    rest: Duration,
    slots: Mutex<HashMap<Key, Arc<Slot>>>,
}

impl Shelf {
    fn new(limit: u64, rest: Duration) -> Self {
        let room = Room { taken: AtomicU64::new(0), limit: AtomicU64::new(limit) };
        Self { room: Arc::new(room), rest, slots: Mutex::default() }
    }

    fn open(
        &self,
        segment: &SegmentReader,
        name: &str,
        fielddata: Fielddata,
    ) -> Result<Option<Arc<Uninverted>>> {
        let Fielddata { frequencies, expansion } = fielddata;
        let field = column_and_key(name).0;
        let key = Key { segment: segment.segment_id(), name: name.into() };
        let slot = {
            let mut slots = self.slots.lock();
            if slots.len() >= MAX_SLOTS {
                slots.retain(|_, slot| slot.bytes().is_none_or(|bytes| bytes > 0));
            }
            slots.entry(key).or_default().clone()
        };
        *slot.read_at.lock() = Instant::now();
        let mut state = slot.state.lock();
        if let State::Made(made) = &*state {
            return Ok(made.clone());
        }
        let Ok(number) = segment.schema().get_field(field) else { return Ok(None) };
        let index = segment.inverted_index(number).map_err(read_error)?;
        let documents = segment.max_doc();
        if let Some(expansion) = expansion {
            let wanted = if let State::Wanted(bytes) = *state { bytes } else { 0 };
            let space = self.reserve(field, wanted)?;
            let mut claim = Claim { shelf: self, field, documents, space, wanted };
            let made = made::make(&index, documents, expansion, frequencies, &mut claim);
            let made = made.inspect_err(|_| *state = State::Wanted(claim.wanted))?;
            let is_any = made.list.len() > 0;
            let made = is_any.then(|| Arc::new(Uninverted::of_made(made, documents, claim.space)));
            *state = State::Made(made.clone());
            return Ok(made);
        }
        let (within, extent) = match *state {
            State::Known(within, extent) => (within, extent),
            _ => {
                let within = Uninverted::within(&index, documents, frequencies)?;
                (within, Uninverted::extent(&index, within)?)
            }
        };
        *state = State::Known(within, extent);
        let made = match extent.entries {
            0 => None,
            _ => {
                self.check_count(field, extent.entries.max(extent.words))?;
                let space = self.reserve(field, extent.bytes(documents).0)?;
                Some(Arc::new(Uninverted::build(index, documents, within, extent, space)?))
            }
        };
        *state = State::Made(made.clone());
        Ok(made)
    }

    /// Codes, and where they are, go by numbers of 32 bits.
    fn check_count(&self, field: &str, count: u64) -> Result<()> {
        if count < u32::MAX.into() {
            return Ok(());
        }
        Err(too_large(field, count.saturating_mul(4), self.room.limit.load(Ordering::Relaxed)).into())
    }

    fn reserve(&self, field: &str, bytes: u64) -> Result<Space> {
        let (room, slots) = (&self.room, self.slots.lock());
        let limit = room.limit.load(Ordering::Relaxed);
        let taken = room.taken.load(Ordering::Relaxed);
        let mut too_much = (taken + bytes).saturating_sub(limit);
        if bytes > limit {
            return Err(too_large(field, taken + bytes, limit).into());
        }
        if too_much > 0 {
            let idle = slots.values().filter_map(|slot| {
                let read_at = *slot.read_at.lock();
                let bytes = slot.idle_bytes().filter(|_| read_at.elapsed() >= self.rest)?;
                Some((read_at, bytes, slot))
            });
            let mut idle: Vec<(Instant, u64, &Arc<Slot>)> = idle.collect();
            if idle.iter().map(|(_, bytes, _)| bytes).sum::<u64>() < too_much {
                return Err(too_large(field, taken + bytes, limit).into());
            }
            idle.sort_unstable_by_key(|(read_at, ..)| *read_at);
            for (_, bytes, slot) in idle {
                if too_much == 0 {
                    break;
                }
                slot.empty();
                slot.evictions.fetch_add(1, Ordering::Relaxed);
                too_much = too_much.saturating_sub(bytes);
            }
        }
        room.taken.fetch_add(bytes, Ordering::Relaxed);
        Ok(Space { room: room.clone(), bytes })
    }

    fn held(&self) -> Vec<Held> {
        let slots = self.slots.lock();
        let held = |(key, slot): (&Key, &Arc<Slot>)| Held {
            segment: key.segment,
            field: key.field().to_string(),
            bytes: slot.bytes().unwrap_or(0),
            evictions: slot.evictions.load(Ordering::Relaxed),
        };
        slots.iter().map(held).collect()
    }

    fn clear(&self, segments: &HashSet<SegmentId>, is_meant: impl Fn(&str) -> bool) {
        for (key, slot) in self.slots.lock().iter() {
            if segments.contains(&key.segment) && is_meant(key.field()) {
                slot.empty();
            }
        }
    }
}

/// Memory for something of which nobody knows how large it gets.
struct Claim<'a> {
    shelf: &'a Shelf,
    field: &'a str,
    documents: u32,
    space: Space,
    /// The most that was asked for.
    wanted: u64,
}

impl Claim<'_> {
    /// Makes sure of so many bytes in all, besides those that are needed for
    /// each document, for not more than `count` of anything.
    fn hold(&mut self, bytes: usize, count: usize) -> Result<()> {
        self.shelf.check_count(self.field, count as u64)?;
        let bytes = bytes as u64 + bytes_of_starts(self.documents).0;
        if bytes > self.space.bytes {
            self.wanted = bytes;
            self.space.join(self.shelf.reserve(self.field, bytes - self.space.bytes)?);
        }
        Ok(())
    }
}

fn too_large(field: &str, wanted: u64, limit: u64) -> Problem {
    let reason = format!(
        "[fielddata] Data too large, data for [{field}] would be [{wanted}b], which is larger than the limit of \
         [{limit}b]"
    );
    Problem::new(429, "circuit_breaking_exception", reason)
        .with("bytes_wanted", wanted)
        .with("bytes_limit", limit)
        .with("durability", "PERMANENT")
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use tantivy::schema::{IndexRecordOption, Schema, TextFieldIndexing, TextOptions};
    use tantivy::{Index, TantivyDocument};

    use super::*;

    const ALL: &str = "0,2147483647,0";

    fn open(shelf: &Shelf, segment: &SegmentReader, told: &str) -> Result<Option<Arc<Uninverted>>> {
        let fielddata = Fielddata::of_key(&format!("\0{told}")).unwrap();
        shelf.open(segment, &format!("t\0\0{told}"), fielddata)
    }

    /// Segments of texts that are nothing but these words.
    fn segments(texts: &[Vec<Vec<String>>]) -> Vec<SegmentReader> {
        let mut schema = Schema::builder();
        let indexing = TextFieldIndexing::default()
            .set_tokenizer("whitespace")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        let field = schema.add_text_field("t", TextOptions::default().set_indexing_options(indexing));
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 20_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for texts in texts {
            for words in texts {
                let mut document = TantivyDocument::default();
                document.add_text(field, words.join(" "));
                writer.add_document(document).unwrap();
            }
            writer.commit().unwrap();
        }
        let mut readers = index.reader().unwrap().searcher().segment_readers().to_vec();
        readers.sort_by_key(SegmentReader::max_doc);
        readers
    }

    fn random(random: &mut StdRng, documents: usize, words: u32) -> Vec<Vec<String>> {
        let of_document = |random: &mut StdRng| {
            let count = random.random_range(0..12);
            (0..count).map(|_| format!("w{}", random.random_range(0..words).pow(2) / words)).collect()
        };
        (0..documents).map(|_| of_document(random)).collect()
    }

    /// The words of each document, once and in order, if as many documents
    /// have them.
    fn expected<'t>(texts: &'t [Vec<String>], (least, most): (usize, usize)) -> Vec<Vec<&'t str>> {
        let mut documents: HashMap<&str, HashSet<usize>> = HashMap::new();
        for (number, words) in texts.iter().enumerate() {
            words.iter().for_each(|word| _ = documents.entry(word).or_default().insert(number));
        }
        let of_document = |words: &'t Vec<String>| -> Vec<&'t str> {
            let counts = |word: &&str| (least..=most).contains(&documents[word].len());
            let mut words: Vec<&str> = words.iter().map(String::as_str).filter(counts).collect();
            words.sort_unstable();
            words.dedup();
            words
        };
        texts.iter().map(of_document).collect()
    }

    /// Compares a column with the words that the documents are to have.
    fn check(made: Option<Arc<Uninverted>>, expected: &[Vec<&str>]) {
        let Some(made) = made else {
            return assert!(expected.iter().all(Vec::is_empty));
        };
        let mut known: Vec<&str> = expected.iter().flatten().copied().collect();
        known.sort_unstable();
        known.dedup();
        assert_eq!(made.len(), known.len() as u64);
        let read = |codes: &[u64]| {
            let mut read = Vec::new();
            made.read(codes, |word| read.push(String::from_utf8(word.to_vec()).unwrap())).unwrap();
            read
        };
        for (doc, expected) in expected.iter().enumerate() {
            let codes: Vec<u64> = made.ords.values_for_doc(doc as u32).collect();
            assert_eq!(read(&codes), *expected);
        }
        let every: Vec<u64> = (0..made.len()).collect();
        assert_eq!(read(&every), known);
        let mut walked = Vec::new();
        made.all(|code, word| walked.push((code, String::from_utf8(word.to_vec()).unwrap()))).unwrap();
        assert_eq!(walked, (0..).zip(read(&every)).collect::<Vec<_>>());
        for text in ["", "w1", "w10", "w17x", "w9", "w9 w", "x"] {
            let next = known.partition_point(|word| *word < text);
            let is_same = known.get(next) == Some(&text);
            assert_eq!(made.find(text).unwrap(), (next as u64, is_same), "{text}");
        }
        let pattern = tantivy_fst::Regex::new("w1.*").unwrap();
        let mut fitting = Vec::new();
        made.fitting(&pattern, |code| fitting.push(code)).unwrap();
        let begins = |(_, word): &(u64, &&str)| word.starts_with("w1");
        assert_eq!(fitting, (0..).zip(&known).filter(begins).map(|(code, _)| code).collect::<Vec<_>>());
    }

    #[test]
    fn documents_have_the_words_that_they_are_found_by() {
        let mut rng = StdRng::seed_from_u64(7);
        for (documents, words) in [(1, 3), (90, 40), (700, 3000), (3000, 500)] {
            let texts = random(&mut rng, documents, words);
            let segment = &segments(std::slice::from_ref(&texts))[0];
            for (told, limits) in [(ALL, (0, usize::MAX)), ("2,30,0", (2, 30))] {
                let shelf = Shelf::new(USUAL_LIMIT, REST);
                check(open(&shelf, segment, told).unwrap(), &expected(&texts, limits));
            }
        }
    }

    /// The beginnings of words, of `least` to `most` characters.
    fn beginnings(words: &[String], (least, most): (usize, usize)) -> Vec<String> {
        let of_word = |word: &String| -> Vec<String> {
            let sizes = least..=most.min(word.chars().count());
            sizes.map(|size| word.chars().take(size).collect()).collect()
        };
        words.iter().flat_map(of_word).collect()
    }

    /// As many words in a row as `sizes` has.
    fn rows(words: &[String], sizes: &[usize]) -> Vec<String> {
        sizes.iter().flat_map(|size| words.windows(*size).map(|row| row.join(" "))).collect()
    }

    #[test]
    fn documents_have_the_words_that_the_index_leaves_out() {
        type Making = fn(&[String]) -> Vec<String>;
        let ways: [(&str, Making); 5] = [
            ("beginnings,1,3", |words| beginnings(words, (1, 3))),
            ("beginnings,2,9", |words| beginnings(words, (2, 9))),
            ("words,2,2", |words| rows(words, &[1, 2])),
            ("words,3,4", |words| rows(words, &[1, 3, 4])),
            ("rows,2,3", |words| rows(words, &[2, 3])),
        ];
        let mut rng = StdRng::seed_from_u64(11);
        for (documents, words) in [(1, 3), (90, 12), (700, 900), (2000, 60)] {
            let mut texts = random(&mut rng, documents, words);
            // Of several bytes, some of them the same.
            texts[0].extend(["wäöü", "wäß", "日本", "日"].map(String::from));
            let segment = &segments(std::slice::from_ref(&texts))[0];
            for (way, making) in ways {
                let made: Vec<Vec<String>> = texts.iter().map(|words| making(words)).collect();
                for (told, limits) in [(ALL, (0, usize::MAX)), ("2,30,0", (2, 30))] {
                    let shelf = Shelf::new(USUAL_LIMIT, REST);
                    let column = open(&shelf, segment, &format!("{told},{way}")).unwrap();
                    let kept = column.as_ref().map_or(0, |column| column.space.bytes);
                    assert_eq!(shelf.room.taken.load(Ordering::Relaxed), kept);
                    check(column, &expected(&made, limits));
                }
            }
        }
    }

    #[test]
    fn words_that_take_too_much_to_make_are_refused() {
        let texts = random(&mut StdRng::seed_from_u64(5), 2000, 3000);
        let segment = &segments(std::slice::from_ref(&texts))[0];
        for way in ["beginnings,1,20", "words,2,3"] {
            let told = format!("{ALL},{way}");
            let shelf = Shelf::new(200_000, Duration::ZERO);
            for _ in 0..2 {
                let refused = open(&shelf, segment, &told).err().unwrap();
                assert!(refused.to_string().contains("[fielddata] Data too large"), "{refused}");
                assert_eq!(shelf.room.taken.load(Ordering::Relaxed), 0);
            }
            shelf.room.limit.store(USUAL_LIMIT, Ordering::Relaxed);
            assert!(open(&shelf, segment, &told).unwrap().is_some());
        }
    }

    #[test]
    fn what_is_too_large_is_refused_and_what_rests_makes_room() {
        let mut rng = StdRng::seed_from_u64(3);
        let texts: Vec<_> = [100, 110, 120, 4000].map(|documents| random(&mut rng, documents, 50)).into();
        let segments = segments(&texts);
        let taken = |shelf: &Shelf| shelf.room.taken.load(Ordering::Relaxed);
        let shelf = Shelf::new(12_000, Duration::ZERO);
        let open = |shelf: &Shelf, segment: usize| open(shelf, &segments[segment], ALL);

        let refused = open(&shelf, 3).err().unwrap();
        let ruskdb_common::Error::Problem(problem) = &refused else { panic!("{refused}") };
        assert_eq!((problem.status, problem.kind), (429, "circuit_breaking_exception"));
        assert!(
            problem.reason.starts_with("[fielddata] Data too large, data for [t] would be ["),
            "{refused}"
        );
        assert_eq!(taken(&shelf), 0);

        // Whoever reads one keeps it.
        let first = open(&shelf, 0).unwrap();
        let bytes = taken(&shelf);
        assert_eq!(bytes, first.as_ref().unwrap().space.bytes);
        shelf.room.limit.store(bytes + 4_000, Ordering::Relaxed);
        assert!(open(&shelf, 1).is_err());
        drop(first);
        assert!(open(&shelf, 1).is_ok());
        let held = shelf.held();
        let of =
            |segment: usize| held.iter().find(|held| held.segment == segments[segment].segment_id()).unwrap();
        assert_eq!((of(0).bytes, of(0).evictions), (0, 1));
        assert_eq!((of(1).bytes, of(1).evictions), (taken(&shelf), 0));

        // What was read just now stays, so that a request too large for the
        // memory does not go round in circles.
        let shelf = Shelf::new(bytes + 4_000, Duration::from_secs(600));
        assert!(open(&shelf, 0).is_ok());
        assert!(open(&shelf, 1).is_err());
        assert!(open(&shelf, 0).is_ok());
        shelf.clear(&HashSet::from([segments[0].segment_id()]), |field| field == "t");
        assert_eq!(taken(&shelf), 0);
        assert!(open(&shelf, 1).is_ok());
    }
}
