//! The values of a field in one segment, read for blocks of documents.
//!
//! Values stay in the 64 bits the column holds them in ("raw" values, whose
//! order is that of the values): numbers under an order-preserving mapping,
//! strings and addresses as their place in the segment's dictionary. Only
//! what makes it into an answer is ever turned into a string.

use std::net::Ipv6Addr;
use std::sync::Arc;

use ruskdb_common::Result;
use ruskdb_split::read_error;
use tantivy::columnar::column_index::Set;
use tantivy::columnar::column_values::CompactSpaceU64Accessor;
use tantivy::columnar::{
    ColumnIndex, ColumnType, ColumnValues, EmptyColumnValues, MonotonicallyMappableToU64, StrColumn,
};
use tantivy::{DocId, SegmentReader};

use super::value::{Held, Key, hash_bytes, hash_key};

/// What stands in for the value of a document that has none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Filler {
    Raw(u64),
    Text(String),
    Address(Ipv6Addr),
}

/// What raw values stand for.
enum Names {
    Numbers,
    Words(StrColumn),
    Addresses(Arc<CompactSpaceU64Accessor>),
}

pub(crate) struct Column {
    index: ColumnIndex,
    values: Arc<dyn ColumnValues<u64>>,
    held: Held,
    names: Names,
    /// The raw value of documents without one.
    fill: Option<u64>,
    /// What `fill` stands for, if the segment's dictionary lacks it.
    foreign: Option<(u64, Key)>,
    /// Raw values are smaller than this. Only for dictionaries.
    codes: u64,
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
    rows: Vec<u32>,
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

/// The raw value of a date without what is less than a millisecond.
#[inline(always)]
fn to_millis(raw: u64) -> u64 {
    Held::Date.raw_of_millis(Held::Date.whole(raw)).unwrap_or(raw)
}

impl Column {
    /// A column without any value.
    fn empty(docs: u32, held: Held) -> Self {
        Self {
            index: ColumnIndex::Empty { num_docs: docs },
            values: Arc::new(EmptyColumnValues),
            held,
            names: Names::Numbers,
            fill: None,
            foreign: None,
            codes: 0,
        }
    }

    /// Opens the column of `name`, whose values the mapping has as `held`.
    /// `wanted` differs from that if they are to be read as fractions.
    pub fn open(
        segment: &SegmentReader,
        name: Option<&str>,
        held: Held,
        wanted: Held,
        filler: Option<&Filler>,
    ) -> Result<Self> {
        let mut column = match name {
            Some(name) => Self::stored(segment, name, held)?,
            None => Self::empty(segment.max_doc(), held),
        };
        if wanted != held && wanted == Held::Double {
            column.values = Arc::new(AsDouble { values: column.values, held });
            column.held = Held::Double;
        }
        if let Some(filler) = filler {
            column.fill_with(filler)?;
        }
        Ok(column)
    }

    fn stored(segment: &SegmentReader, name: &str, held: Held) -> Result<Self> {
        let fields = segment.fast_fields();
        let docs = segment.max_doc();
        if held == Held::Word {
            let Some(words) = fields.str(name).map_err(read_error)? else {
                return Ok(Self::empty(docs, held));
            };
            let ords = words.ords().clone();
            let codes = words.num_terms() as u64;
            let names = Names::Words(words);
            return Ok(Self {
                index: ords.index,
                values: ords.values,
                held,
                names,
                fill: None,
                foreign: None,
                codes,
            });
        }
        let kind = match held {
            Held::Long => ColumnType::I64,
            Held::Unsigned => ColumnType::U64,
            Held::Double => ColumnType::F64,
            Held::Boolean => ColumnType::Bool,
            Held::Date | Held::DateNanos => ColumnType::DateTime,
            Held::Address => ColumnType::IpAddr,
            Held::Word => unreachable!("handled above"),
        };
        let Some((column, _)) = fields.u64_lenient_for_type(Some(&[kind]), name).map_err(read_error)? else {
            return Ok(Self::empty(docs, held));
        };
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
        Ok(Self { index: column.index, values: column.values, held, names, fill: None, foreign: None, codes })
    }

    fn fill_with(&mut self, filler: &Filler) -> Result<()> {
        let code = match filler {
            Filler::Raw(raw) => {
                self.fill = Some(*raw);
                return Ok(());
            }
            Filler::Text(text) => match &self.names {
                Names::Words(words) => words.dictionary().term_ord(text.as_bytes()).map_err(read_error)?,
                _ => None,
            },
            Filler::Address(address) => {
                self.code_of_address(u128::from(*address)).filter(|(_, exact)| *exact).map(|(code, _)| code)
            }
        };
        let key = match filler {
            Filler::Text(text) => Key::Text(text.as_str().into()),
            Filler::Address(address) => Key::Address(u128::from(*address)),
            Filler::Raw(_) => return Ok(()),
        };
        self.fill = Some(code.unwrap_or(self.codes));
        if code.is_none() {
            self.foreign = Some((self.codes, key));
            self.codes += 1;
        }
        Ok(())
    }

    /// The code of an address, or of the next greater one the segment has,
    /// and whether it is the very same.
    pub fn code_of_address(&self, address: u128) -> Option<(u64, bool)> {
        let Names::Addresses(addresses) = &self.names else { return None };
        match addresses.u128_to_next_compact(address) {
            tantivy::columnar::column_values::CompactHit::Exact(code) => Some((u64::from(code), true)),
            tantivy::columnar::column_values::CompactHit::Next(code) => Some((u64::from(code), false)),
            tantivy::columnar::column_values::CompactHit::AfterLast => None,
        }
    }

    /// The code of an address the segment does not have, but which stands in
    /// for missing ones, or of such a word.
    pub fn foreign(&self) -> Option<&(u64, Key)> {
        self.foreign.as_ref()
    }

    pub fn held(&self) -> Held {
        self.held
    }

    pub fn words(&self) -> Option<&StrColumn> {
        match &self.names {
            Names::Words(words) => Some(words),
            _ => None,
        }
    }

    /// Whether no document here has a value, not even a stand-in.
    pub fn is_empty(&self) -> bool {
        matches!(self.index, ColumnIndex::Empty { .. }) && self.fill.is_none()
    }

    /// Whether a document has a value, or a stand-in.
    #[inline]
    pub fn has(&self, doc: DocId) -> bool {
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
        matches!(self.index, ColumnIndex::Full)
    }

    pub fn is_multivalued(&self) -> bool {
        matches!(self.index, ColumnIndex::Multivalued(_))
    }

    /// The least and greatest raw value of the segment, the stand-in
    /// included. `None` if there is none.
    pub fn bounds(&self) -> Option<(u64, u64)> {
        let read = |raw: u64| if self.held == Held::DateNanos { to_millis(raw) } else { raw };
        let stored = (self.values.num_vals() > 0)
            .then(|| (read(self.values.min_value()), read(self.values.max_value())));
        let fill = self.fill.map(|fill| (fill, fill));
        match (stored, fill) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (some, other) => some.or(other),
        }
    }

    /// How many different raw values there can be, counted from zero. Only
    /// for strings and addresses.
    pub fn codes(&self) -> Option<u64> {
        matches!(self.names, Names::Words(_) | Names::Addresses(_)).then_some(self.codes)
    }

    /// Reads the values of `docs`, which never decrease. Dates with
    /// nanoseconds lose them.
    pub fn fetch(&self, docs: &[DocId], out: &mut Fetched) {
        self.read(docs, out);
        if self.held == Held::DateNanos {
            out.raws.iter_mut().for_each(|raw| *raw = to_millis(*raw));
        }
    }

    fn read(&self, docs: &[DocId], out: &mut Fetched) {
        out.aligned = false;
        match &self.index {
            ColumnIndex::Full => {
                out.aligned = true;
                self.read_rows(docs, &mut out.raws);
            }
            ColumnIndex::Empty { .. } => {
                out.raws.clear();
                if let Some(fill) = self.fill {
                    out.raws.resize(docs.len(), fill);
                    out.aligned = true;
                }
                out.at.clear();
            }
            ColumnIndex::Optional(present) => {
                out.rows.clear();
                out.at.clear();
                if let Some(fill) = self.fill {
                    out.rows.extend(docs.iter().map(|&doc| present.rank_if_exists(doc).unwrap_or(NO_ROW)));
                    self.read_filled(&out.rows, fill, &mut out.raws);
                    out.aligned = true;
                    return;
                }
                for (at, &doc) in docs.iter().enumerate() {
                    if let Some(row) = present.rank_if_exists(doc) {
                        out.rows.push(row);
                        out.at.push(at as u32);
                    }
                }
                out.aligned = out.rows.len() == docs.len();
                self.read_rows(&out.rows, &mut out.raws);
            }
            index @ ColumnIndex::Multivalued(_) => {
                out.rows.clear();
                out.at.clear();
                for (at, &doc) in docs.iter().enumerate() {
                    let rows = index.value_row_ids(doc);
                    if rows.is_empty() && self.fill.is_some() {
                        out.rows.push(NO_ROW);
                        out.at.push(at as u32);
                    }
                    for row in rows {
                        out.rows.push(row);
                        out.at.push(at as u32);
                    }
                }
                match self.fill {
                    Some(fill) => self.read_filled(&out.rows, fill, &mut out.raws),
                    None => self.read_rows(&out.rows, &mut out.raws),
                }
            }
        }
    }

    /// Like [`fetch`](Self::fetch), with each value once per document and in
    /// ascending order.
    pub fn fetch_distinct(&self, docs: &[DocId], out: &mut Fetched) {
        self.fetch(docs, out);
        if self.is_multivalued() {
            out.sort_each(true);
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
        let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else { return };
        // Rows come in ascending order, so if as many as there are lie
        // between the ends, they are all of them.
        if rows.len() > 1 && (last - first) as usize == rows.len() - 1 && rows[1] == first + 1 {
            self.values.get_range(u64::from(first), raws);
        } else {
            self.values.get_vals(rows, raws);
        }
    }

    fn read_filled(&self, rows: &[u32], fill: u64, raws: &mut Vec<u64>) {
        raws.clear();
        raws.extend(rows.iter().map(|&row| if row == NO_ROW { fill } else { self.values.get_val(row) }));
    }

    /// Hashes of what raw values stand for, the same in every segment. They
    /// must be in ascending order.
    pub fn hashes(&self, raws: &[u64]) -> Result<Vec<u64>> {
        if let (Names::Words(words), None) = (&self.names, &self.foreign) {
            let mut hashes = Vec::with_capacity(raws.len());
            let mut push = |word: &[u8]| hashes.push(hash_bytes(word));
            words.dictionary().sorted_ords_to_term_cb(raws, &mut push).map_err(read_error)?;
            return Ok(hashes);
        }
        Ok(self.keys(raws)?.iter().map(hash_key).collect())
    }

    /// What raw values stand for. They must be in ascending order.
    pub fn keys(&self, raws: &[u64]) -> Result<Vec<Key>> {
        debug_assert!(raws.is_sorted());
        let mut keys = Vec::with_capacity(raws.len());
        match &self.names {
            Names::Numbers => keys.extend(raws.iter().map(|&raw| self.held.key(raw))),
            Names::Addresses(addresses) => {
                let own = raws.iter().take_while(|raw| self.foreign.as_ref().is_none_or(|(f, _)| *raw < f));
                keys.extend(own.map(|&raw| Key::Address(addresses.compact_to_u128(raw as u32))));
            }
            Names::Words(words) => {
                let own = match &self.foreign {
                    Some((foreign, _)) => &raws[..raws.partition_point(|raw| raw < foreign)],
                    None => raws,
                };
                let mut push = |word: &[u8]| keys.push(Key::Text(String::from_utf8_lossy(word).into()));
                words.dictionary().sorted_ords_to_term_cb(own, &mut push).map_err(read_error)?;
            }
        }
        if let Some((_, key)) = &self.foreign {
            keys.resize(raws.len(), key.clone());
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

    /// Orders the values of each document, and drops repeated ones with
    /// `distinct`.
    fn sort_each(&mut self, distinct: bool) {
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
            if to - from > 1 {
                self.raws[from..to].sort_unstable();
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

    /// Which document of the block the value at `i` belongs to.
    #[inline(always)]
    pub fn at(&self, i: usize) -> usize {
        if self.aligned { i } else { self.at[i] as usize }
    }
}
