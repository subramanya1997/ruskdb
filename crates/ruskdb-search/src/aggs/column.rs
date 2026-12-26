//! The values of a field in one segment, read for blocks of documents.
//!
//! Values stay in the 64 bits the column holds them in ("raw" values, whose
//! order is that of the values): numbers under an order-preserving mapping,
//! strings and addresses as their place in the segment's dictionary. Only
//! what makes it into an answer is ever turned into a string.

use std::net::Ipv6Addr;
use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::Result;
use ruskdb_split::read_error;
use tantivy::columnar::column_index::{MultiValueIndex, OptionalIndex, Set};
use tantivy::columnar::column_values::{CompactHit, CompactSpaceU64Accessor};
use tantivy::columnar::{ColumnIndex, ColumnValues, EmptyColumnValues, MonotonicallyMappableToU64};
use tantivy::{DocId, SegmentReader};

use super::block::{BLOCK, Budget, Lease};
use super::made::{Origin, column_type};
use super::value::{Held, Key, NumberSet, hash_bytes, hash_key};
use crate::texts::Texts;

/// What stands in for the value of a document that has none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Filler {
    Raw(u64),
    Text(String),
    Address(Ipv6Addr),
}

/// What raw values stand for.
#[derive(Clone)]
enum Names {
    Numbers,
    Words(Texts),
    Addresses(Arc<CompactSpaceU64Accessor>),
}

#[derive(Clone)]
pub(crate) struct Column {
    index: ColumnIndex,
    values: Arc<dyn ColumnValues<u64>>,
    held: Held,
    names: Names,
    /// What the column holds of the raw values, if it has others besides. The
    /// first of them is the raw value zero.
    counted: Option<Range<u64>>,
    /// The raw value of documents without one.
    fill: Option<u64>,
    /// What `fill` stands for, if the segment's dictionary lacks it. Its code
    /// is where it belongs in the order, and those after it are one more than
    /// their place in the dictionary.
    foreign: Option<(u64, Key)>,
    /// Raw values are smaller than this. Only for dictionaries.
    codes: u64,
    /// Where it is from if it is not stored.
    origin: Option<Arc<Origin>>,
}

/// The values of a block of documents.
#[derive(Default)]
pub(crate) struct Fetched {
    pub raws: Vec<u64>,
    /// Whose value each is, as a position in the block, never decreasing.
    /// Stale if `aligned`.
    pub at: Vec<u32>,
    /// Every document has exactly one value.
    pub aligned: bool,
    /// Set by who does not need to know whose value each is. Then `at` may
    /// be left empty.
    pub only_values: bool,
    rows: Vec<u32>,
    /// To work with.
    found: Vec<u32>,
    starts: Vec<u32>,
}

/// Marks a document without a value among rows.
const NO_ROW: u32 = u32::MAX;

/// A view of whole numbers as fractions, for a stand-in that is one.
struct AsDouble {
    values: Arc<dyn ColumnValues<u64>>,
    held: Held,
}

impl ColumnValues<u64> for AsDouble {
    fn get_val(&self, row: u32) -> u64 {
        self.held.number(self.values.get_val(row)).to_u64()
    }

    fn min_value(&self) -> u64 {
        self.held.number(self.values.min_value()).to_u64()
    }

    fn max_value(&self) -> u64 {
        self.held.number(self.values.max_value()).to_u64()
    }

    fn num_vals(&self) -> u32 {
        self.values.num_vals()
    }
}

/// What is worked out of each value, instead of it.
struct Mapped<F> {
    values: Arc<dyn ColumnValues<u64>>,
    by: F,
    bounds: (u64, u64),
}

impl<F: Fn(u64) -> u64 + Send + Sync + 'static> ColumnValues<u64> for Mapped<F> {
    fn get_val(&self, row: u32) -> u64 {
        (self.by)(self.values.get_val(row))
    }

    fn get_vals(&self, rows: &[u32], out: &mut [u64]) {
        self.values.get_vals(rows, out);
        out.iter_mut().for_each(|value| *value = (self.by)(*value));
    }

    fn get_range(&self, start: u64, out: &mut [u64]) {
        self.values.get_range(start, out);
        out.iter_mut().for_each(|value| *value = (self.by)(*value));
    }

    fn min_value(&self) -> u64 {
        self.bounds.0
    }

    fn max_value(&self) -> u64 {
        self.bounds.1
    }

    fn num_vals(&self) -> u32 {
        self.values.num_vals()
    }
}

/// The raw value of a date without what is less than a millisecond.
#[inline(always)]
fn to_millis(raw: u64) -> u64 {
    Held::DateNanos.raw_of_millis(Held::DateNanos.whole(raw)).unwrap_or(raw)
}

/// The first of these numbers if each is one more than the one before.
#[inline]
fn run(numbers: &[u32]) -> Option<u32> {
    let (first, last) = (*numbers.first()?, *numbers.last()?);
    if last.wrapping_sub(first) as usize != numbers.len() - 1 {
        return None;
    }
    // Some may be there twice, and others not at all.
    let expected = (first..).zip(numbers);
    (expected.fold(0, |differs, (a, b)| differs | (a ^ b)) == 0).then_some(first)
}

impl Column {
    /// A column without any value.
    pub fn empty(docs: u32, held: Held) -> Self {
        Self {
            index: ColumnIndex::Empty { num_docs: docs },
            values: Arc::new(EmptyColumnValues),
            held,
            names: Names::Numbers,
            counted: None,
            fill: None,
            foreign: None,
            codes: 0,
            origin: None,
        }
    }

    /// The same column read as `wanted`, which is what it holds or
    /// fractions, with something for documents that have no value.
    pub fn read_as(mut self, wanted: Held, filler: Option<&Filler>) -> Result<Self> {
        if wanted != self.held && wanted == Held::Double {
            self.values = Arc::new(AsDouble { values: self.values, held: self.held });
            self.held = Held::Double;
        }
        if let Some(filler) = filler {
            self.fill_with(filler)?;
        }
        Ok(self)
    }

    pub fn made_by(self, origin: Origin) -> Self {
        Self { origin: Some(Arc::new(origin)), ..self }
    }

    pub fn of_words(words: Texts) -> Self {
        let ords = words.ords().clone();
        Self {
            index: ords.index,
            values: ords.values,
            held: Held::Word,
            codes: words.len(),
            counted: words.counted(),
            names: Names::Words(words),
            fill: None,
            foreign: None,
            origin: None,
        }
    }

    pub fn of_numbers(column: tantivy::columnar::Column<u64>, held: Held, name: &str) -> Result<Self> {
        let (mut names, mut codes) = (Names::Numbers, 0);
        if held == Held::Address {
            let Ok(addresses) = column.values.clone().downcast_arc::<CompactSpaceU64Accessor>() else {
                return Err(ruskdb_common::Error::Index(format!(
                    "unexpected column of addresses in [{name}]"
                )));
            };
            codes = addresses.max_value() + 1;
            names = Names::Addresses(addresses);
        }
        let (index, values) = (column.index, column.values);
        let (counted, fill, foreign, origin) = (None, None, None, None);
        Ok(Self { index, values, held, names, counted, fill, foreign, codes, origin })
    }

    /// Opens the column of `name`, whose values the mapping has as `held`.
    pub fn stored(segment: &SegmentReader, name: &str, held: Held) -> Result<Self> {
        let fields = segment.fast_fields();
        let docs = segment.max_doc();
        if held == Held::Word {
            let words = Texts::open(segment, name)?;
            return Ok(words.map_or_else(|| Self::empty(docs, held), Self::of_words));
        }
        let kind = [column_type(held)];
        match fields.u64_lenient_for_type(Some(&kind), name).map_err(read_error)? {
            Some((column, _)) => Self::of_numbers(column, held, name),
            None => Ok(Self::empty(docs, held)),
        }
    }

    fn fill_with(&mut self, filler: &Filler) -> Result<()> {
        if self.is_full() {
            return Ok(());
        }
        let ((code, exact), key) = match filler {
            Filler::Raw(raw) => {
                self.fill = Some(*raw);
                return Ok(());
            }
            Filler::Text(text) => (self.code_of_word(text)?, Key::Text(text.as_str().into())),
            Filler::Address(address) => {
                let address = u128::from(*address);
                (self.code_of_address(address), Key::Address(address))
            }
        };
        self.fill = Some(code);
        if !exact {
            self.foreign = Some((code, key));
            self.codes += 1;
        }
        Ok(())
    }

    /// The same documents, each with what `by` makes of its numbers. These
    /// are raw values of `held`, within `bounds`.
    pub fn mapped(
        self,
        held: Held,
        bounds: (u64, u64),
        by: impl Fn(u64) -> u64 + Send + Sync + 'static,
    ) -> Self {
        let fill = self.fill.map(&by);
        Self { values: Arc::new(Mapped { values: self.values, by, bounds }), held, fill, ..self }
    }

    /// Without the values that are not less than `end`.
    pub fn only_below(self, end: u64) -> Self {
        Self { counted: Some(0..end), ..self }
    }

    /// The code of an address, or of the next greater one here, and whether it
    /// is the very same. More than any there is if none is greater.
    pub fn code_of_address(&self, address: u128) -> (u64, bool) {
        let own = match &self.names {
            Names::Addresses(addresses) => match addresses.u128_to_next_compact(address) {
                CompactHit::Exact(code) => (u64::from(code), true),
                CompactHit::Next(code) => (u64::from(code), false),
                CompactHit::AfterLast => (self.codes, false),
            },
            _ => (0, false),
        };
        self.beside_foreign(own, &Key::Address(address))
    }

    /// The same for a word.
    pub fn code_of_word(&self, word: &str) -> Result<(u64, bool)> {
        let own = match &self.names {
            Names::Words(words) => words.find(word)?,
            _ => (0, false),
        };
        Ok(self.beside_foreign(own, &Key::Text(word.into())))
    }

    fn beside_foreign(&self, (code, exact): (u64, bool), key: &Key) -> (u64, bool) {
        match &self.foreign {
            None => (code.min(self.codes), exact),
            Some((foreign, stands_for)) if stands_for == key => (*foreign, true),
            Some((foreign, stands_for)) => {
                let after = code > *foreign || (code == *foreign && (exact || key > stands_for));
                ((code + u64::from(after)).min(self.codes), exact)
            }
        }
    }

    /// The raw value of a key, if the segment may have it.
    pub fn raw_of(&self, key: &Key) -> Result<Option<u64>> {
        Ok(match (key, self.held) {
            (Key::Text(word), Held::Word) => match self.code_of_word(word)? {
                (code, true) => Some(code),
                _ => None,
            },
            (Key::Address(address), Held::Address) => match self.code_of_address(*address) {
                (code, true) => Some(code),
                _ => None,
            },
            (Key::Long(number), Held::Long) => Some(number.to_u64()),
            (Key::Long(millis), held) if held.is_date() => held.raw_of_millis(*millis),
            (Key::Unsigned(number), Held::Unsigned) => Some(*number),
            (Key::Unsigned(number), Held::Long) => i64::try_from(*number).ok().map(i64::to_u64),
            (Key::Long(number), Held::Unsigned) => u64::try_from(*number).ok(),
            (key, held) if !matches!(held, Held::Word | Held::Address) => {
                key.number().and_then(|number| held.raw(number))
            }
            _ => None,
        })
    }

    /// The code of a word by its place in the dictionary.
    pub fn code_of_ord(&self, ord: u64) -> u64 {
        ord + u64::from(self.foreign.as_ref().is_some_and(|(foreign, _)| ord >= *foreign))
    }

    /// The code of an address the segment does not have but which stands in
    /// for missing ones, or of such a word, and what it is.
    pub fn foreign(&self) -> Option<&(u64, Key)> {
        self.foreign.as_ref()
    }

    pub fn held(&self) -> Held {
        self.held
    }

    pub fn words(&self) -> Option<&Texts> {
        match &self.names {
            Names::Words(words) => Some(words),
            _ => None,
        }
    }

    /// Whether it is known that no document here has a value, not even a
    /// stand-in.
    pub fn is_empty(&self) -> bool {
        let fails = || self.origin.as_ref().is_some_and(|origin| origin.fails());
        matches!(self.index, ColumnIndex::Empty { .. }) && self.fill.is_none() && !fails()
    }

    /// To be called before [`has`](Self::has). Has the request fail if it is
    /// not known what one of the documents has.
    pub fn check(&self, docs: &[DocId]) {
        if let Some(origin) = &self.origin {
            origin.check(docs);
        }
    }

    /// The same for all documents that values were asked of.
    pub fn check_all(&self) {
        if let Some(origin) = &self.origin {
            origin.check_all();
        }
    }

    /// Whether a document has a value, or a stand-in.
    #[inline]
    pub fn has(&self, doc: DocId) -> bool {
        if let (Some(counted), None) = (&self.counted, self.fill) {
            return self.index.value_row_ids(doc).any(|row| counted.contains(&self.values.get_val(row)));
        }
        self.fill.is_some()
            || match &self.index {
                ColumnIndex::Full => true,
                ColumnIndex::Empty { .. } => false,
                ColumnIndex::Optional(present) => present.contains(doc),
                index @ ColumnIndex::Multivalued(_) => !index.value_row_ids(doc).is_empty(),
            }
    }

    /// Whether every document has exactly one value, as stored.
    pub fn is_full(&self) -> bool {
        matches!(self.index, ColumnIndex::Full) && self.counted.is_none()
    }

    pub fn is_multivalued(&self) -> bool {
        matches!(self.index, ColumnIndex::Multivalued(_))
    }

    /// The least and greatest raw value of the segment, the stand-in
    /// included. `None` if there is none.
    pub fn bounds(&self) -> Option<(u64, u64)> {
        let read = |raw: u64| if self.held == Held::DateNanos { to_millis(raw) } else { raw };
        let stored = match &self.counted {
            Some(counted) => Some((0, counted.end - counted.start - 1)),
            None if self.values.num_vals() == 0 => None,
            None => Some((read(self.values.min_value()), read(self.values.max_value()))),
        };
        let fill = self.fill.map(|fill| (fill, fill));
        match (stored, fill) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (some, other) => some.or(other),
        }
    }

    /// How many different raw values there can be, counted from zero. Only
    /// for strings and addresses.
    pub fn codes(&self) -> Option<u64> {
        matches!(self.held, Held::Word | Held::Address).then_some(self.codes)
    }

    /// How many different raw values there can be.
    pub fn possible(&self) -> u64 {
        let between = |(least, most): (u64, u64)| (most - least).saturating_add(1);
        self.codes().unwrap_or_else(|| self.bounds().map_or(0, between))
    }

    /// Reads the values of `docs`, which never decrease. Dates with
    /// nanoseconds lose them.
    pub fn fetch(&self, docs: &[DocId], out: &mut Fetched) {
        self.check(docs);
        self.read(docs, out);
        if self.held == Held::DateNanos {
            out.raws.iter_mut().for_each(|raw| *raw = to_millis(*raw));
        }
    }

    fn read(&self, docs: &[DocId], out: &mut Fetched) {
        let Some(counted) = &self.counted else { return self.read_stored(docs, self.fill, out) };
        let only_values = std::mem::replace(&mut out.only_values, false);
        self.read_stored(docs, None, out);
        out.only_values = only_values;
        out.keep(counted);
        if let Some(fill) = self.fill {
            if let Some((foreign, _)) = &self.foreign {
                out.raws.iter_mut().for_each(|raw| *raw += u64::from(*raw >= *foreign));
            }
            out.fill(docs.len(), fill);
        }
    }

    fn read_stored(&self, docs: &[DocId], fill: Option<u64>, out: &mut Fetched) {
        out.aligned = false;
        match &self.index {
            ColumnIndex::Full => {
                out.aligned = true;
                self.read_rows(docs, &mut out.raws);
            }
            ColumnIndex::Empty { .. } => {
                out.raws.clear();
                if let Some(fill) = fill {
                    out.raws.resize(docs.len(), fill);
                    out.aligned = true;
                }
                out.at.clear();
            }
            ColumnIndex::Optional(present) => {
                out.rows.clear();
                out.at.clear();
                if let Some(fill) = fill {
                    out.rows.extend(docs.iter().map(|&doc| present.rank_if_exists(doc).unwrap_or(NO_ROW)));
                    self.read_filled(&out.rows, fill, &mut out.raws);
                    out.aligned = true;
                    return;
                }
                out.find(present, docs, !out.only_values);
                self.read_rows(&out.rows, &mut out.raws);
            }
            ColumnIndex::Multivalued(index) if fill.is_none() => {
                out.find_all(index, docs);
                self.read_rows(&out.rows, &mut out.raws);
            }
            index @ ColumnIndex::Multivalued(_) => {
                out.rows.clear();
                out.at.clear();
                for (at, &doc) in docs.iter().enumerate() {
                    let rows = index.value_row_ids(doc);
                    if rows.is_empty() {
                        out.rows.push(NO_ROW);
                        out.at.push(at as u32);
                    }
                    for row in rows {
                        out.rows.push(row);
                        out.at.push(at as u32);
                    }
                }
                self.read_filled(&out.rows, fill.unwrap_or_default(), &mut out.raws);
            }
        }
    }

    /// What `by` makes of the values that documents have, of which the segment
    /// has `docs`: each once, in ascending order, with a lease for the list.
    pub fn occurring(
        &self,
        docs: DocId,
        budget: &Arc<Budget>,
        by: impl Fn(u64) -> u64,
    ) -> Result<(Vec<u64>, Lease)> {
        let (mut seen, mut lease) = (NumberSet::default(), Lease::new(budget));
        let mut fetched = Fetched { only_values: true, ..Fetched::default() };
        let mut block = Vec::with_capacity(BLOCK);
        for from in (0..docs).step_by(BLOCK) {
            block.clear();
            block.extend(from..docs.min(from + BLOCK as u32));
            self.fetch(&block, &mut fetched);
            seen.extend(fetched.raws.iter().map(|raw| by(*raw)));
            lease.hold(16 * seen.capacity())?;
        }
        let mut list: Vec<u64> = seen.into_iter().collect();
        list.sort_unstable();
        lease.hold(8 * list.capacity())?;
        Ok((list, lease))
    }

    /// Like [`fetch`](Self::fetch), with each value once per document and in
    /// ascending order.
    pub fn fetch_distinct(&self, docs: &[DocId], out: &mut Fetched) {
        self.fetch(docs, out);
        if self.is_multivalued() {
            out.sort_each(true);
        }
    }

    /// Every value a document has. Only runtime fields can have the same word
    /// or address several times.
    pub fn fetch_kept(&self, docs: &[DocId], out: &mut Fetched) {
        match self.origin {
            Some(_) => self.fetch(docs, out),
            None => self.fetch_distinct(docs, out),
        }
    }

    /// Like [`fetch`](Self::fetch), with the values of each document in
    /// ascending order.
    pub fn fetch_sorted(&self, docs: &[DocId], out: &mut Fetched) {
        self.fetch(docs, out);
        if self.is_multivalued() {
            out.sort_each(false);
        }
    }

    fn read_rows(&self, rows: &[u32], raws: &mut Vec<u64>) {
        // Every element is overwritten.
        raws.resize(rows.len(), 0);
        match run(rows) {
            Some(first) => self.values.get_range(u64::from(first), raws),
            None if rows.is_empty() => {}
            None => self.values.get_vals(rows, raws),
        }
    }

    fn read_filled(&self, rows: &[u32], fill: u64, raws: &mut Vec<u64>) {
        let foreign = self.foreign.as_ref().map_or(u64::MAX, |(code, _)| *code);
        raws.clear();
        raws.extend(rows.iter().map(|&row| match row {
            NO_ROW => fill,
            row => {
                let raw = self.values.get_val(row);
                raw + u64::from(raw >= foreign && foreign != u64::MAX)
            }
        }));
    }

    /// Hashes of what raw values stand for, the same in every segment. They
    /// must be in ascending order.
    pub fn hashes(&self, raws: &[u64]) -> Result<Vec<u64>> {
        if let (Names::Words(words), None) = (&self.names, &self.foreign) {
            let mut hashes = Vec::with_capacity(raws.len());
            words.read(raws, |word| hashes.push(hash_bytes(word)))?;
            return Ok(hashes);
        }
        Ok(self.keys(raws)?.iter().map(hash_key).collect())
    }

    /// What raw values stand for. They must be in ascending order.
    pub fn keys(&self, raws: &[u64]) -> Result<Vec<Key>> {
        debug_assert!(raws.is_sorted());
        let Some((foreign, key)) = &self.foreign else { return self.own_keys(raws) };
        let own = raws.iter().filter(|raw| *raw != foreign).map(|raw| raw - u64::from(raw > foreign));
        let mut keys = self.own_keys(&own.collect::<Vec<_>>())?;
        let at = raws.partition_point(|raw| raw < foreign);
        let same = raws.len() - keys.len();
        keys.splice(at..at, std::iter::repeat_n(key.clone(), same));
        Ok(keys)
    }

    fn own_keys(&self, raws: &[u64]) -> Result<Vec<Key>> {
        let mut keys = Vec::with_capacity(raws.len());
        match &self.names {
            Names::Numbers => keys.extend(raws.iter().map(|&raw| self.held.key(raw))),
            Names::Addresses(addresses) => {
                keys.extend(raws.iter().map(|&raw| Key::Address(addresses.compact_to_u128(raw as u32))));
            }
            Names::Words(words) => {
                words.read(raws, |word| keys.push(Key::Text(String::from_utf8_lossy(word).into())))?;
            }
        }
        if keys.len() != raws.len() {
            return Err(ruskdb_common::Error::Index("a column refers to a word its dictionary lacks".into()));
        }
        Ok(keys)
    }
}

impl Fetched {
    /// One value for each document.
    #[cfg(test)]
    pub fn one_each(raws: Vec<u64>) -> Self {
        Self { raws, aligned: true, ..Self::default() }
    }

    /// Finds the rows of documents that have up to one, and with `places`
    /// whose they are.
    fn find(&mut self, present: &OptionalIndex, docs: &[DocId], places: bool) {
        self.rows.clear();
        self.at.clear();
        if let Some(first) = run(docs) {
            let rows = present.rank(first)..present.rank(first + docs.len() as u32);
            if rows.len() == docs.len() {
                self.rows.extend(rows);
                self.aligned = true;
                return;
            }
        }
        self.found.clear();
        present.rank_if_exists_batch(docs, &mut self.found, &mut self.rows);
        self.aligned = self.found.len() == docs.len();
        if places && !self.aligned {
            // Most often all of a stretch have a value, or few do.
            const STRETCH: usize = 16;
            let (mut at, mut kept) = (0, 0);
            while kept < self.found.len() {
                let same = |docs: &[DocId], found: &[DocId]| {
                    docs.iter().zip(found).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
                };
                if let (Some(docs), Some(found)) =
                    (docs.get(at..at + STRETCH), self.found.get(kept..kept + STRETCH))
                    && same(docs, found)
                {
                    self.at.extend(at as u32..(at + STRETCH) as u32);
                    (at, kept) = (at + STRETCH, kept + STRETCH);
                    continue;
                }
                let stretch = self.found.len().min(kept + STRETCH);
                self.at.extend(self.found[kept..stretch].iter().map(|doc| {
                    while docs[at] != *doc {
                        at += 1;
                    }
                    at += 1;
                    at as u32 - 1
                }));
                kept = stretch;
            }
        }
    }

    /// Finds the rows of documents that may have several.
    fn find_all(&mut self, index: &MultiValueIndex, docs: &[DocId]) {
        // Which of all lists of rows are theirs.
        match index {
            MultiValueIndex::MultiValueIndexV1(_) => {
                self.rows.clear();
                self.rows.extend_from_slice(docs);
                self.aligned = true;
            }
            MultiValueIndex::MultiValueIndexV2(index) => self.find(&index.optional_index, docs, true),
        }
        let starts = index.get_start_index_column();
        let lists = std::mem::take(&mut self.rows);
        let count = lists.len();
        self.starts.resize(2 * count + 1, 0);
        let ends = match run(&lists) {
            Some(first) => {
                starts.get_range(u64::from(first), &mut self.starts[..count + 1]);
                1
            }
            None => {
                self.found.clear();
                self.found.extend(lists.iter().map(|list| list + 1));
                let (from, to) = self.starts.split_at_mut(count);
                starts.get_vals(&lists, from);
                starts.get_vals(&self.found, &mut to[..count]);
                count
            }
        };
        self.rows = lists;
        self.rows.clear();
        let whose = std::mem::take(&mut self.at);
        self.found.clear();
        let bounds = self.starts[..count].iter().zip(&self.starts[ends..]);
        for (i, (&start, &end)) in bounds.enumerate() {
            let at = if self.aligned { i as u32 } else { whose[i] };
            for row in start..end {
                self.rows.push(row);
                self.found.push(at);
            }
        }
        self.at = std::mem::replace(&mut self.found, whose);
        self.aligned = false;
    }

    /// Orders the values of each document, and drops repeated ones with
    /// `distinct`.
    pub fn sort_each(&mut self, distinct: bool) {
        if self.at.is_sorted_by(|a, b| a < b) {
            return;
        }
        let (mut from, mut kept) = (0, 0);
        while from < self.at.len() {
            let at = self.at[from];
            let mut to = from + 1;
            while to < self.at.len() && self.at[to] == at {
                to += 1;
            }
            match to - from {
                1 => {}
                2 if self.raws[from] > self.raws[from + 1] => self.raws.swap(from, from + 1),
                2 => {}
                _ => self.raws[from..to].sort_unstable(),
            }
            for read in from..to {
                if distinct && read > from && self.raws[read] == self.raws[kept - 1] {
                    continue;
                }
                // Only ever writes to what has been read.
                self.at[kept] = at;
                self.raws[kept] = self.raws[read];
                kept += 1;
            }
            from = to;
        }
        self.at.truncate(kept);
        self.raws.truncate(kept);
    }

    /// Drops the values that are not among `counted`, and counts the others
    /// from its first.
    fn keep(&mut self, counted: &Range<u64>) {
        if std::mem::replace(&mut self.aligned, false) {
            self.at.clear();
            self.at.extend(0..self.raws.len() as u32);
        }
        let mut kept = 0;
        for read in 0..self.raws.len() {
            if counted.contains(&self.raws[read]) {
                (self.at[kept], self.raws[kept]) = (self.at[read], self.raws[read] - counted.start);
                kept += 1;
            }
        }
        self.at.truncate(kept);
        self.raws.truncate(kept);
    }

    /// Drops values that are the same as the one before of a document.
    pub fn drop_repeated(&mut self) {
        if self.aligned {
            return;
        }
        let mut kept = 0;
        for read in 0..self.raws.len() {
            let (at, raw) = (self.at[read], self.raws[read]);
            if kept == 0 || (self.at[kept - 1], self.raws[kept - 1]) != (at, raw) {
                (self.at[kept], self.raws[kept]) = (at, raw);
                kept += 1;
            }
        }
        self.at.truncate(kept);
        self.raws.truncate(kept);
    }

    /// Gives this value to each of `docs` documents that has none.
    pub fn fill(&mut self, docs: usize, raw: u64) {
        if self.aligned {
            return;
        }
        let (at, raws) = (std::mem::take(&mut self.at), std::mem::take(&mut self.raws));
        let mut own = at.into_iter().zip(raws).peekable();
        for doc in 0..docs as u32 {
            if own.peek().is_none_or(|(at, _)| *at != doc) {
                self.at.push(doc);
                self.raws.push(raw);
            }
            while let Some((at, raw)) = own.next_if(|(at, _)| *at == doc) {
                self.at.push(at);
                self.raws.push(raw);
            }
        }
    }

    /// Which document of the block the value at `i` belongs to.
    #[inline(always)]
    pub fn at(&self, i: usize) -> usize {
        if self.aligned { i } else { self.at[i] as usize }
    }
}

#[cfg(test)]
impl Column {
    /// A number for each document.
    pub fn of_test(numbers: Vec<u64>) -> Self {
        struct Numbers(Vec<u64>);
        impl ColumnValues<u64> for Numbers {
            fn get_val(&self, row: u32) -> u64 {
                self.0[row as usize]
            }
            fn min_value(&self) -> u64 {
                self.0.iter().copied().min().unwrap_or(0)
            }
            fn max_value(&self) -> u64 {
                self.0.iter().copied().max().unwrap_or(0)
            }
            fn num_vals(&self) -> u32 {
                self.0.len() as u32
            }
        }
        let (index, held) = (ColumnIndex::Full, Held::Unsigned);
        Self { index, values: Arc::new(Numbers(numbers)), ..Self::empty(0, held) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows found for whole blocks are those found one by one.
    #[test]
    fn blocks_find_the_rows_of_each_document() {
        // How many values each document has: stretches of none, one and some.
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed = crate::aggs::value::mix(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
            seed % below
        };
        let mut counts: Vec<u32> = Vec::new();
        while counts.len() < 5000 {
            let (most, length) = ([1, 2, 4][random(3) as usize], random(400));
            let least = random(most);
            counts.extend((0..length).map(|_| (least + random(most - least)) as u32));
        }
        let starts: Vec<u32> = std::iter::once(0)
            .chain(counts.iter().scan(0, |sum, count| {
                *sum += count;
                Some(*sum)
            }))
            .collect();
        let several = MultiValueIndex::for_test(&starts);
        let with: Vec<u32> = (0..counts.len() as u32).filter(|doc| counts[*doc as usize] > 0).collect();
        let upto_one = OptionalIndex::for_test(counts.len() as u32, &with);
        for round in 0..400 {
            let mut doc = random(counts.len() as u64 - 1) as u32;
            let mut docs = Vec::new();
            while docs.len() < 100 && (doc as usize) < counts.len() {
                docs.push(doc);
                doc += match round % 4 {
                    // A run, one with repeated and left out documents, gaps.
                    0 => 1,
                    1 => random(3) as u32,
                    _ => 1 + random(50) as u32,
                };
            }
            let mut found = Fetched::default();
            let at = |found: &Fetched| (0..found.rows.len()).map(|i| found.at(i) as u32).collect::<Vec<_>>();
            found.find_all(&several, &docs);
            let one_by_one = docs.iter().zip(0..).flat_map(|(doc, at)| {
                (starts[*doc as usize]..starts[*doc as usize + 1]).map(move |row| (row, at))
            });
            let (rows, whose): (Vec<u32>, Vec<u32>) = one_by_one.unzip();
            assert_eq!((&found.rows, at(&found)), (&rows, whose), "{docs:?}");
            found.find(&upto_one, &docs, true);
            let one_by_one =
                docs.iter().zip(0..).filter_map(|(doc, at)| Some((upto_one.rank_if_exists(*doc)?, at)));
            let (rows, whose): (Vec<u32>, Vec<u32>) = one_by_one.unzip();
            assert_eq!((&found.rows, at(&found)), (&rows, whose), "{docs:?}");
        }
    }

    #[test]
    fn only_runs_are_runs() {
        assert_eq!(run(&[4, 5, 6]), Some(4));
        assert_eq!(run(&[4]), Some(4));
        for other in [&[][..], &[1, 2, 2, 4], &[1, 1, 3], &[1, 3]] {
            assert_eq!(run(other), None, "{other:?}");
        }
    }
}
