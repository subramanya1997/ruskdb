//! `bitmap_terms`: documents whose number is in a set that comes as a Roaring
//! bitmap, which may have millions of them.

use std::sync::Arc;

use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use ruskdb_common::{Kind, Result, java_text};
use serde_json::Value;
use tantivy::columnar::{Cardinality, Column, MonotonicallyMappableToU64};
use tantivy::postings::Postings;
use tantivy::query::{
    BitSetDocSet, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, Term};
use tantivy_common::BitSet;

use super::Building;
use super::constant::no_match;
use super::options::{Options, failed_to_create, unreadable};
use crate::roaring::{Roaring, Width};

/// Some encoders leave out the signs that fill up the last group.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Of the text of a bitmap, before it is read: what Elasticsearch takes for a
/// whole request.
const MAX_BYTES: usize = 100 << 20;

/// How many documents can be looked at in the time it takes to look up a
/// number in the index.
const LOOKUP: u64 = 64;

impl Building<'_> {
    pub(super) fn bitmap_terms(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("bitmap_terms", body)?;
        options.only(&["field", "value"])?;
        let text = |key: &str| match options.get(key) {
            None => Err(unreadable(format!("[bitmap_terms] requires a [{key}]"))),
            Some(value @ (Value::Null | Value::Array(_) | Value::Object(_))) => {
                let token = match value {
                    Value::Null => "VALUE_NULL",
                    Value::Array(_) => "START_ARRAY",
                    _ => "START_OBJECT",
                };
                Err(unreadable(format!("[bitmap_terms] unknown token [{token}] after [{key}]")))
            }
            Some(value) => Ok(java_text(value)),
        };
        let (name, value) = (text("field")?, text("value")?);
        let field = self.index.mapper.mapped(&name).filter(|field| field.indexed && field.runtime.is_none());
        let held = field.map(|field| (field.kind, field.fast));
        let Some((kind @ (Kind::Integer | Kind::Long), has_column)) = held else {
            return Err(failed_to_create(format!(
                "[bitmap_terms] query is not supported on field [{name}]: only supported on [integer] and [long] \
                 fields indexed with points or terms"
            )));
        };
        let (width, most, what) = match kind {
            Kind::Integer => (Width::Half, i32::MAX as u64, "RoaringBitmap"),
            _ => (Width::Full, i64::MAX as u64, "64-bit RoaringBitmap in the portable format"),
        };
        if value.len() > MAX_BYTES {
            return Err(failed_to_create(format!(
                "[bitmap_terms] query value has [{}] bytes, which is more than the limit of [{MAX_BYTES}]",
                value.len()
            )));
        }
        let bytes = BASE64.decode(value).map_err(|_| {
            failed_to_create("[bitmap_terms] query expects a base64-encoded RoaringBitmap value")
        })?;
        let numbers = Roaring::read(&bytes, width).ok_or_else(|| {
            failed_to_create(format!("[bitmap_terms] query value is not a valid serialized {what}"))
        })?;
        if numbers.last().is_some_and(|last| last > most) {
            return Err(failed_to_create(format!(
                "[bitmap_terms] query on [{}] field only supports non-negative values (0 to {most})",
                kind.name()
            )));
        }
        let query = self.lenient_field(&name, || {
            let (field, _) = self.index.field(&name)?;
            let name = self.index.mapper.own_name(&name).to_string();
            Ok(Box::new(BitmapQuery { field, name, has_column, width, numbers: numbers.into() }))
        })?;
        self.finish(&options, query)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BitmapQuery {
    field: Field,
    name: String,
    has_column: bool,
    width: Width,
    numbers: Arc<Roaring>,
}

impl BitmapQuery {
    pub fn text(&self) -> String {
        let kind = if self.width == Width::Half { "IntBitmap" } else { "LongBitmap" };
        let shown = |number: Option<u64>| number.map_or("none".to_string(), |number| number.to_string());
        let (count, first, last) = (self.numbers.len(), self.numbers.first(), self.numbers.last());
        format!(
            "BitmapTermsQuery(field={}, {kind}(cardinality={count}, first={}, last={}))",
            self.name,
            shown(first),
            shown(last)
        )
    }

    /// Looks up each number.
    fn looked_up(&self, segment: &SegmentReader, first: u64, last: u64) -> tantivy::Result<BitSet> {
        let index = segment.inverted_index(self.field)?;
        let mut found = BitSet::with_max_value(segment.max_doc());
        let mut next = self.numbers.next_from(first);
        while let Some(number) = next.filter(|number| *number <= last) {
            let term = Term::from_field_i64(self.field, number as i64);
            if let Some(mut docs) = index.read_postings(&term, IndexRecordOption::Basic)? {
                add(&mut docs, &mut found);
            }
            next = number.checked_add(1).and_then(|after| self.numbers.next_from(after));
        }
        Ok(found)
    }

    /// Goes through all numbers of the index, where there is no column.
    fn gone_through(&self, segment: &SegmentReader, first: u64, last: u64) -> tantivy::Result<BitSet> {
        let index = segment.inverted_index(self.field)?;
        let mut found = BitSet::with_max_value(segment.max_doc());
        let key = |number: u64| (number as i64).to_u64().to_be_bytes();
        let mut numbers = index.terms().range().ge(key(first)).le(key(last)).into_stream()?;
        while numbers.advance() {
            let Ok(key) = numbers.key().try_into() else { continue };
            if self.numbers.contains(i64::from_u64(u64::from_be_bytes(key)) as u64) {
                let info = numbers.value().clone();
                add(&mut index.read_postings_from_terminfo(&info, IndexRecordOption::Basic)?, &mut found);
            }
        }
        Ok(found)
    }
}

fn add(docs: &mut impl Postings, found: &mut BitSet) {
    let mut doc = docs.doc();
    while doc != TERMINATED {
        found.insert(doc);
        doc = docs.advance();
    }
}

impl Query for BitmapQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for BitmapQuery {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let (Some(first), Some(last)) = (self.numbers.first(), self.numbers.last()) else {
            return Ok(Box::new(EmptyScorer));
        };
        // Asking for a column that no segment has is an error.
        let column = match self.has_column {
            true => segment.fast_fields().column_opt::<i64>(&self.name)?,
            false => None,
        };
        let found = match column {
            Some(column) => {
                let (least, most) = (column.min_value().max(0) as u64, column.max_value());
                if most < 0 || (most as u64) < first || least > last {
                    return Ok(Box::new(EmptyScorer));
                }
                let end = segment.max_doc();
                if self.numbers.len() > u64::from(end) / LOOKUP {
                    let is_multi = column.get_cardinality() == Cardinality::Multivalued;
                    let numbers = self.numbers.clone();
                    let mut docs = Docs { column, is_multi, numbers, doc: 0, end };
                    docs.go_on_from(0);
                    return Ok(Box::new(ConstScorer::new(docs, boost)));
                }
                self.looked_up(segment, least.max(first), last.min(most as u64))?
            }
            None if self.numbers.len() > u64::from(segment.max_doc()) / LOOKUP => {
                self.gone_through(segment, first, last)?
            }
            None => self.looked_up(segment, first, last)?,
        };
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(found), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(segment, 1.0)?;
        let at = if scorer.doc() < doc { scorer.seek(doc) } else { scorer.doc() };
        match at == doc {
            true => Ok(Explanation::new_with_string(self.text(), 1.0)),
            false => Err(no_match(doc)),
        }
    }
}

/// Looks at the numbers of each document that others do not rule out.
struct Docs {
    column: Column<i64>,
    is_multi: bool,
    numbers: Arc<Roaring>,
    doc: DocId,
    end: DocId,
}

impl Docs {
    fn go_on_from(&mut self, first: DocId) -> DocId {
        let has = |number: i64| number >= 0 && self.numbers.contains(number as u64);
        let next = match self.is_multi {
            true => (first..self.end).find(|doc| self.column.values_for_doc(*doc).any(has)),
            false => (first..self.end).find(|doc| self.column.first(*doc).is_some_and(has)),
        };
        self.doc = next.unwrap_or(TERMINATED);
        self.doc
    }
}

impl DocSet for Docs {
    fn advance(&mut self) -> DocId {
        match self.doc {
            TERMINATED => TERMINATED,
            doc => self.go_on_from(doc + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.doc { self.doc } else { self.go_on_from(target) }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    /// All are looked at, so others should go first.
    fn size_hint(&self) -> u32 {
        self.end
    }
}
