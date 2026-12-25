//! Fields whose values are ranges: which of them meet, lie in or hold the
//! range that a query asks for. A document matches if any one of its ranges
//! does.

use std::net::Ipv6Addr;

use ruskdb_common::{Kind, Result};
use ruskdb_split::{End, MappedField, Reading, Span, place_of_ip, upper_ends};
use serde_json::{Map, Value};
use tantivy::columnar::Column;
use tantivy::query::{
    ConstScorer, EmptyQuery, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::constant::no_match;
use super::options::{Options, failed_to_create, illegal};
use super::term_level::cannot_have;
use super::{Building, dates};

/// How a range has to lie to the one asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    Intersects,
    Within,
    Contains,
}

impl Relation {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let Some(given) = options.text("relation")? else { return Ok(Self::Intersects) };
        match given.to_ascii_lowercase().as_str() {
            "intersects" => Ok(Self::Intersects),
            "within" => Ok(Self::Within),
            "contains" => Ok(Self::Contains),
            "disjoint" => Err(illegal(format!("[range] query does not support relation [{given}]"))),
            _ => Err(illegal(format!("{given} is not a valid relation"))),
        }
    }

    fn holds(self, span: Span, asked: Span) -> bool {
        match self {
            Self::Intersects => span.from <= asked.to && span.to >= asked.from,
            Self::Within => span.from >= asked.from && span.to <= asked.to,
            Self::Contains => span.from <= asked.from && span.to >= asked.to,
        }
    }
}

/// The two columns of a field of ranges.
#[derive(Debug, Clone)]
pub(crate) enum SpanColumns {
    Numbers(Column<i64>, Column<i64>),
    Addresses(Column<Ipv6Addr>, Column<Ipv6Addr>),
}

impl SpanColumns {
    /// `None` if no document of the segment has a value.
    pub fn open(segment: &SegmentReader, name: &str) -> tantivy::Result<Option<Self>> {
        let (columns, upper) = (segment.fast_fields(), upper_ends(name));
        if let (Some(from), Some(to)) = (columns.column_opt(name)?, columns.column_opt(&upper)?) {
            return Ok(Some(Self::Numbers(from, to)));
        }
        Ok(match (columns.column_opt(name)?, columns.column_opt(&upper)?) {
            (Some(from), Some(to)) => Some(Self::Addresses(from, to)),
            _ => None,
        })
    }

    /// Runs `see` on the ranges of a document in the order they were given
    /// in, until it says that it has seen enough.
    pub fn any(&self, doc: DocId, mut see: impl FnMut(Span) -> bool) -> bool {
        match self {
            Self::Numbers(from, to) => {
                let mut both = from.values_for_doc(doc).zip(to.values_for_doc(doc));
                both.any(|(from, to)| see(Span { from: from.into(), to: to.into() }))
            }
            Self::Addresses(from, to) => {
                let mut both = from.values_for_doc(doc).zip(to.values_for_doc(doc));
                both.any(|(from, to)| see(Span { from: place_of_ip(from), to: place_of_ip(to) }))
            }
        }
    }

    /// Sorted, and each only once.
    pub fn spans(&self, doc: DocId) -> Vec<Span> {
        let mut spans = Vec::new();
        self.read(doc, &mut spans);
        spans
    }

    /// The same in place of what is in `spans`.
    pub fn read(&self, doc: DocId, spans: &mut Vec<Span>) {
        spans.clear();
        self.any(doc, |span| {
            spans.push(span);
            false
        });
        spans.sort_unstable();
        spans.dedup();
    }

    /// From the least lower end to the greatest upper one.
    pub fn reach(&self) -> Span {
        match self {
            Self::Numbers(from, to) => Span { from: from.min_value().into(), to: to.max_value().into() },
            Self::Addresses(from, to) => {
                Span { from: place_of_ip(from.min_value()), to: place_of_ip(to.max_value()) }
            }
        }
    }
}

impl Building<'_> {
    /// How the ends of the ranges in a field are read, if it has ranges.
    pub(super) fn ends(&self, name: &str) -> Option<(&MappedField, &Reading)> {
        let field = self.index.mapper.mapped(name)?;
        Some((field, field.reading().ends.as_deref()?))
    }

    /// Ranges that lie to the one in `options` as they are to.
    pub(super) fn spans(
        &self,
        field: &MappedField,
        ends: &Reading,
        options: &Options<'_>,
        relation: Relation,
    ) -> Result<Box<dyn Query>> {
        let name = &field.name;
        if !field.indexed {
            return Err(failed_to_create(format!(
                "Cannot search on field [{name}] since it is not indexed."
            )));
        }
        let (from, to) = match ends.kind {
            Kind::Date => dates::ends(field, options, self.now)?,
            _ => {
                let end = |included: &str, excluded: &str| -> Result<End> {
                    let given = match (options.get(included), options.get(excluded)) {
                        (Some(value), _) => Some((value, true)),
                        (None, Some(value)) => Some((value, false)),
                        (None, None) => None,
                    };
                    let place = |(value, included)| {
                        let place = ends.asked_end(value).map_err(|why| cannot_have(name, why))?;
                        Ok((place, included))
                    };
                    given.map(place).transpose()
                };
                (end("gte", "gt")?, end("lte", "lt")?)
            }
        };
        ends.check_order(from, to).map_err(|why| cannot_have(name, why))?;
        let Some(asked) = ends.between(from, to) else { return Ok(Box::new(EmptyQuery)) };
        Ok(Box::new(SpanQuery { name: name.clone(), asked, relation }))
    }

    /// Ranges with `value` in them, or a part of it if that is a day.
    pub(super) fn spans_with(
        &self,
        field: &MappedField,
        ends: &Reading,
        value: &Value,
    ) -> Result<Box<dyn Query>> {
        let both = ["gte", "lte"].map(|end| (end.to_string(), value.clone()));
        let both = Map::from_iter(both);
        self.spans(field, ends, &Options::of("term", &both), Relation::Intersects)
    }
}

/// Looks at the ranges of each document that others do not rule out.
#[derive(Debug, Clone)]
struct SpanQuery {
    name: String,
    asked: Span,
    relation: Relation,
}

impl Query for SpanQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for SpanQuery {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let columns = SpanColumns::open(segment, &self.name)?;
        // Whatever the relation, the two have to meet.
        let columns = columns.filter(|columns| Relation::Intersects.holds(columns.reach(), self.asked));
        let Some(columns) = columns else { return Ok(Box::new(EmptyScorer)) };
        let mut docs =
            SpanDocs { columns, asked: self.asked, relation: self.relation, doc: 0, end: segment.max_doc() };
        docs.go_on_from(0);
        Ok(Box::new(ConstScorer::new(docs, boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let columns = SpanColumns::open(segment, &self.name)?;
        let holds = |span| self.relation.holds(span, self.asked);
        match columns.is_some_and(|columns| columns.any(doc, holds)) {
            true => {
                let how = match self.relation {
                    Relation::Intersects => "meets",
                    Relation::Within => "is within",
                    Relation::Contains => "contains",
                };
                let what = format!("a range in [{}] that {how} the one asked for", self.name);
                Ok(Explanation::new_with_string(what, 1.0))
            }
            false => Err(no_match(doc)),
        }
    }
}

struct SpanDocs {
    columns: SpanColumns,
    asked: Span,
    relation: Relation,
    doc: DocId,
    end: DocId,
}

impl SpanDocs {
    fn go_on_from(&mut self, first: DocId) -> DocId {
        let holds = |span| self.relation.holds(span, self.asked);
        let next = (first..self.end).find(|doc| self.columns.any(*doc, holds));
        self.doc = next.unwrap_or(TERMINATED);
        self.doc
    }
}

impl DocSet for SpanDocs {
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
