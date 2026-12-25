//! The texts in a column of a segment: all of them, or those that a
//! flattened field has under one key.

use std::ops::Range;

use ruskdb_common::Result;
use ruskdb_split::{column_and_key, read_error, value_range};
use tantivy::columnar::{Column, StrColumn, TermOrdHit};
use tantivy::{DocId, SegmentReader};
use tantivy_fst::Automaton;

/// Each text goes by its code: its place among them, in ascending order.
#[derive(Clone)]
pub(crate) struct Texts {
    column: StrColumn,
    under: Option<Box<Under>>,
}

/// A stretch of the dictionary with the values of a key.
#[derive(Clone)]
struct Under {
    ords: Range<u64>,
    /// What comes before each value.
    key: String,
}

fn place(column: &StrColumn, text: &str) -> Result<(u64, bool)> {
    Ok(match column.dictionary().term_ord_or_next(text).map_err(read_error)? {
        TermOrdHit::Exact(ord) => (ord, true),
        TermOrdHit::Next(ord) => (ord.min(column.num_terms() as u64), false),
    })
}

/// Whether an automaton for a dictionary of words takes this one.
pub(crate) fn accepts<A: Automaton>(pattern: &A, text: &[u8]) -> bool {
    let end = text.iter().fold(pattern.start(), |at, byte| pattern.accept(&at, *byte));
    pattern.is_match(&end)
}

impl From<StrColumn> for Texts {
    fn from(column: StrColumn) -> Self {
        Self { column, under: None }
    }
}

impl Texts {
    /// Opens the column that `name` [stands for](column_and_key). `None` if
    /// no document of the segment has a value there.
    pub fn open(segment: &SegmentReader, name: &str) -> Result<Option<Self>> {
        let (name, key) = column_and_key(name);
        let Some(column) = segment.fast_fields().str(name).map_err(read_error)? else { return Ok(None) };
        let Some(key) = key else { return Ok(Some(Self { column, under: None })) };
        let (first, after) = value_range(key);
        let ords = place(&column, &first)?.0..place(&column, &after)?.0;
        Ok((!ords.is_empty()).then_some(Self { column, under: Some(Under { ords, key: first }.into()) }))
    }

    /// The column as it is, which has codes unless only some of its values
    /// [count](Self::counted).
    pub fn ords(&self) -> &Column<u64> {
        self.column.ords()
    }

    /// The values in the column that count, if not all do. The first of them
    /// has the code zero.
    pub fn counted(&self) -> Option<Range<u64>> {
        self.under.as_ref().map(|under| under.ords.clone())
    }

    pub fn len(&self) -> u64 {
        match &self.under {
            Some(under) => under.ords.end - under.ords.start,
            None => self.column.num_terms() as u64,
        }
    }

    /// The codes of a document, in no order.
    pub fn codes(&self, doc: DocId) -> impl Iterator<Item = u64> + '_ {
        let ords = self.under.as_ref().map(|under| &under.ords);
        self.column.term_ords(doc).filter_map(move |ord| match ords {
            None => Some(ord),
            Some(ords) => ords.contains(&ord).then(|| ord - ords.start),
        })
    }

    /// The code of a text, or of the next greater one here, and whether it is
    /// the very same. More than any there is if none is greater.
    pub fn find(&self, text: &str) -> Result<(u64, bool)> {
        let Some(under) = &self.under else { return place(&self.column, text) };
        let Under { ords, key } = &**under;
        let (ord, exact) = place(&self.column, &format!("{key}{text}"))?;
        Ok((ord.clamp(ords.start, ords.end) - ords.start, exact))
    }

    /// Calls `each` with the texts of some codes, which have to be in
    /// ascending order.
    pub fn read(&self, codes: &[u64], mut each: impl FnMut(&[u8])) -> Result<()> {
        let dictionary = self.column.dictionary();
        let done = match &self.under {
            None => dictionary.sorted_ords_to_term_cb(codes, each),
            Some(under) => {
                let Under { ords, key } = &**under;
                let codes: Vec<u64> = codes.iter().map(|code| code + ords.start).collect();
                dictionary.sorted_ords_to_term_cb(&codes, |text| each(text.get(key.len()..).unwrap_or(text)))
            }
        };
        done.map(drop).map_err(read_error)
    }

    pub fn text(&self, code: u64) -> Result<String> {
        let mut text = String::new();
        self.read(&[code], |bytes| text = String::from_utf8_lossy(bytes).into_owned())?;
        Ok(text)
    }

    /// Calls `each` with every text and its code, in ascending order.
    pub fn all(&self, mut each: impl FnMut(u64, &[u8])) -> Result<()> {
        let dictionary = self.column.dictionary();
        let (first, skipped, stream) = match &self.under {
            None => (0, 0, dictionary.stream()),
            Some(under) => {
                (under.ords.start, under.key.len(), dictionary.prefix_range(&under.key).into_stream())
            }
        };
        let mut stream = stream.map_err(read_error)?;
        while stream.advance() {
            let text = stream.key();
            each(stream.term_ord() - first, text.get(skipped..).unwrap_or(text));
        }
        Ok(())
    }

    /// Calls `each` with the codes of the texts that `pattern` accepts.
    pub fn fitting<A>(&self, pattern: &A, mut each: impl FnMut(u64)) -> Result<()>
    where
        A: Automaton<State: Clone>,
    {
        if self.under.is_some() {
            return self.all(|code, text| {
                if accepts(pattern, text) {
                    each(code);
                }
            });
        }
        let mut stream = self.column.dictionary().search(pattern).into_stream().map_err(read_error)?;
        while stream.advance() {
            each(stream.term_ord());
        }
        Ok(())
    }
}
