//! The `span_` clauses: words by where they stand, put together into larger
//! and larger stretches of a field.
//!
//! Unlike the sources of intervals, a span finds every stretch, also those
//! that contain others or are there twice, and each adds to the frequency.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Kind, Result, java_text};
use serde_json::Value;
use tantivy::query::{EmptyQuery, Query};
use tantivy::schema::{Field, Schema};
use tantivy::{Score, SegmentReader, TantivyError, Term};

use super::automaton::{DEFAULT_STATES, between, prefix, states_of, wildcard};
use super::constant::no_match;
use super::options::{
    Fuzziness, Options, failed_to_create, field_clause, illegal, not_yet, one_field, scalar_text, unreadable,
};
use super::pattern::{Rewrite, boosted};
use super::places::{Detail, Words};
use super::positions::{Pattern, PositionalQuery, Shape, TooMany, Wanted, worth};
use super::regexp::Flags;
use super::similarity::Similarity;
use super::sought::Placing;
use super::stretches::{Finder, Found, Needs, Stretch};
use super::term_level::{outside_of_operators, reach_options};
use super::{Building, MAX_CLAUSES, UNMAPPED};
use crate::fuzzy::{Near, Reach};
use crate::together::Segments;

/// The clauses that are spans.
pub(super) const SPANS: [&str; 10] = [
    "span_term",
    "span_near",
    "span_or",
    "span_not",
    "span_first",
    "span_containing",
    "span_within",
    "span_multi",
    "field_masking_span",
    "span_field_masking",
];

/// What the clause that masks a field calls itself.
const MASKING: &str = "span_field_masking";

/// The slop there may be if a gap comes first, as each place that is near
/// enough counts.
const MOST_IN_FRONT: i32 = 100;

#[derive(Debug, Clone)]
enum Span {
    Words {
        field: String,
        words: Wanted,
        /// How Lucene writes it.
        text: String,
    },
    /// On a field that is not mapped.
    Nothing {
        field: String,
        why: String,
    },
    Near {
        parts: Vec<Part>,
        slop: i32,
        in_order: bool,
    },
    Any(Vec<Span>),
    First(Box<Span>, i32),
    /// Those of the first with none of the second in them, nor so many places
    /// before and after them.
    Not(Box<Span>, Box<Span>, [i32; 2]),
    /// Those of the first with one of the second in them.
    Containing(Box<Span>, Box<Span>),
    /// Those of the second within one of the first.
    Within(Box<Span>, Box<Span>),
    /// Passes for a span on another field.
    Masked(Box<Span>, String),
}

#[derive(Debug, Clone)]
enum Part {
    Span(Span),
    /// So many places with anything in them.
    Gap(i32),
}

impl Part {
    fn span(&self) -> Option<&Span> {
        match self {
            Self::Span(span) => Some(span),
            Self::Gap(_) => None,
        }
    }
}

impl Span {
    /// The field that it is on for others.
    fn field(&self) -> &str {
        match self {
            Self::Words { field, .. } | Self::Nothing { field, .. } | Self::Masked(_, field) => field,
            Self::Near { parts, .. } => parts.iter().find_map(Part::span).map_or("", Self::field),
            Self::Any(spans) => spans.first().map_or("", Self::field),
            Self::First(span, _)
            | Self::Not(span, ..)
            | Self::Containing(span, _)
            | Self::Within(span, _) => span.field(),
        }
    }

    fn text(&self) -> String {
        let list = |each: Vec<String>| each.join(", ");
        match self {
            Self::Words { text, .. } => text.clone(),
            Self::Nothing { why, .. } => format!("SpanMatchNoDocsQuery(\"{why}\")"),
            Self::Near { parts, slop, in_order } => {
                let each = parts.iter().map(|part| match part {
                    Part::Span(span) => span.text(),
                    Part::Gap(places) => format!("SpanGap(:{places})"),
                });
                format!("spanNear([{}], {slop}, {in_order})", list(each.collect()))
            }
            Self::Any(spans) => format!("spanOr([{}])", list(spans.iter().map(Self::text).collect())),
            Self::First(span, end) => format!("spanFirst({}, {end})", span.text()),
            Self::Not(span, other, [before, after]) => {
                format!("spanNot({}, {}, {before}, {after})", span.text(), other.text())
            }
            Self::Containing(big, little) => format!("SpanContaining({}, {})", big.text(), little.text()),
            Self::Within(big, little) => format!("SpanWithin({}, {})", big.text(), little.text()),
            Self::Masked(span, field) => format!("mask({}) as {field}", span.text()),
        }
    }

    /// The spans it is made of. What it has to be without comes last.
    fn inner(&self) -> Vec<&Span> {
        match self {
            Self::Words { .. } | Self::Nothing { .. } => Vec::new(),
            Self::Near { parts, .. } => parts.iter().filter_map(Part::span).collect(),
            Self::Any(spans) => spans.iter().collect(),
            Self::First(span, _) | Self::Masked(span, _) => vec![span],
            Self::Not(first, second, _) | Self::Containing(first, second) | Self::Within(first, second) => {
                vec![first, second]
            }
        }
    }

    /// Shows the words, and with `all` those that must not be there as well.
    fn each_word<'a>(&'a self, all: bool, visit: &mut dyn FnMut(&'a Wanted)) {
        if let Self::Words { words, .. } = self {
            visit(words);
        }
        let mut inner = self.inner();
        if !all && matches!(self, Self::Not(..)) {
            inner.pop();
        }
        inner.into_iter().for_each(|span| span.each_word(all, visit));
    }

    fn each_mut(
        &mut self,
        visit: &mut impl FnMut(&mut Wanted) -> tantivy::Result<()>,
    ) -> tantivy::Result<()> {
        match self {
            Self::Words { words, .. } => visit(words),
            Self::Nothing { .. } => Ok(()),
            Self::Near { parts, .. } => parts.iter_mut().try_for_each(|part| match part {
                Part::Span(span) => span.each_mut(visit),
                Part::Gap(_) => Ok(()),
            }),
            Self::Any(spans) => spans.iter_mut().try_for_each(|span| span.each_mut(visit)),
            Self::First(span, _) | Self::Masked(span, _) => span.each_mut(visit),
            Self::Not(first, second, _) | Self::Containing(first, second) | Self::Within(first, second) => {
                first.each_mut(visit)?;
                second.each_mut(visit)
            }
        }
    }

    /// Finds this wherever `open` finds the words.
    fn finder(&self, open: &mut dyn FnMut(&Wanted) -> tantivy::Result<Finder>) -> tantivy::Result<Finder> {
        let mut two = |first: &Span, second: &Span| {
            Ok::<_, TantivyError>(vec![first.finder(open)?, second.finder(open)?])
        };
        Ok(match self {
            Self::Words { words, .. } => open(words)?,
            Self::Nothing { .. } => Finder::Here(Vec::new()),
            Self::Masked(span, _) => span.finder(open)?,
            Self::Any(spans) => {
                let parts = spans.iter().map(|span| span.finder(open)).collect::<tantivy::Result<_>>()?;
                Finder::parts(Needs::Any, parts, all_of)
            }
            Self::Near { parts, slop, in_order } => {
                let mut gaps = Gaps { lead: None, after: Vec::with_capacity(parts.len()) };
                let mut finders = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        Part::Gap(places) => match gaps.after.last_mut() {
                            Some(after) => *after += i64::from(*places),
                            None => *gaps.lead.get_or_insert(0) += i64::from(*places),
                        },
                        Part::Span(span) => {
                            finders.push(span.finder(open)?);
                            gaps.after.push(0);
                        }
                    }
                }
                let (slop, in_order) = (i64::from(*slop), *in_order);
                Finder::parts(Needs::All, finders, move |found| match in_order {
                    true => one_after_the_other(&found, &gaps, slop),
                    false => side_by_side(&found, slop),
                })
            }
            Self::First(span, end) => {
                let end = i64::from(*end);
                Finder::parts(Needs::All, vec![span.finder(open)?], move |mut found| {
                    let mut found = found.pop().unwrap_or_default();
                    found.retain(|one| i64::from(one.end) <= end);
                    found
                })
            }
            Self::Not(span, other, around) => {
                let around = around.map(i64::from);
                Finder::parts(Needs::First, two(span, other)?, move |found| without(&found, around))
            }
            Self::Containing(big, little) => {
                Finder::parts(Needs::All, two(big, little)?, |found| containing(&found))
            }
            Self::Within(big, little) => Finder::parts(Needs::All, two(big, little)?, |found| within(&found)),
        })
    }
}

/// All of them, in the order of a text.
fn all_of(found: Vec<Vec<Stretch>>) -> Vec<Stretch> {
    let mut all: Vec<Stretch> = found.into_iter().flatten().collect();
    all.sort_by_key(|one| (one.start, one.end));
    all
}

fn loose(start: i64, end: i64, places: i64) -> Stretch {
    let place = |at: i64| at.clamp(0, u32::MAX.into()) as u32;
    let loose = places.clamp(0, i32::MAX.into()) as i32;
    Stretch { loose, ..Stretch::new(place(start), place(end)) }
}

/// How many places there are between parts that follow each other.
struct Gaps {
    /// In front of the first, if that is asked for.
    lead: Option<i64>,
    /// After each.
    after: Vec<i64>,
}

/// One of each, one after the other. They only ever go on to where the next
/// one may be.
fn one_after_the_other(parts: &[Vec<Stretch>], gaps: &Gaps, slop: i64) -> Vec<Stretch> {
    let mut out = Vec::new();
    let mut next = vec![0; parts.len()];
    let Some((first, others)) = parts.split_first() else { return out };
    // Places in front count from each place that is near enough, once.
    let mut from = 0;
    'starts: for first in first {
        let (mut end, mut between) = (i64::from(first.end), 0);
        for (n, part) in others.iter().enumerate() {
            let from = end + gaps.after[n];
            next[n] += part[next[n]..].iter().take_while(|one| i64::from(one.start) < from).count();
            let Some(one) = part.get(next[n]) else { break 'starts };
            between += i64::from(one.start) - from;
            end = one.end.into();
        }
        let start = i64::from(first.start);
        end += gaps.after[others.len()];
        match gaps.lead {
            None if between <= slop => out.push(loose(start, end, between)),
            None => {}
            Some(lead) => {
                let last = start - lead;
                for start in from.max(last - (slop - between).max(-1))..=last {
                    out.push(loose(start, end, between + last - start));
                }
                from = from.max(last + 1);
            }
        }
    }
    out
}

/// One of each in any order, one over the other as well. Of those there are,
/// the one that starts first goes on.
fn side_by_side(parts: &[Vec<Stretch>], slop: i64) -> Vec<Stretch> {
    let mut out = Vec::new();
    if parts.iter().any(Vec::is_empty) {
        return out;
    }
    let length = |one: &Stretch| i64::from(one.length());
    let ends = |n: usize, at: usize| (parts[n][at].start, parts[n][at].end);
    // Which one of each part it is at. This is a heap, and not the one of the
    // standard library, as it is up to it which of several in the same place
    // goes on, on which the score depends.
    let mut now: Vec<((u32, u32), usize, usize)> = Vec::with_capacity(parts.len());
    for n in 0..parts.len() {
        now.push((ends(n, 0), n, 0));
        let mut at = n;
        while at > 0 && now[at].0 < now[(at - 1) / 2].0 {
            now.swap(at, (at - 1) / 2);
            at = (at - 1) / 2;
        }
    }
    let mut filled: i64 = parts.iter().map(|part| length(&part[0])).sum();
    let mut end = parts.iter().map(|part| part[0].end).max().unwrap_or(0);
    loop {
        let ((start, _), n, at) = now[0];
        let whole = i64::from(end) - i64::from(start);
        if whole - filled <= slop {
            out.push(loose(start.into(), end.into(), whole));
        }
        let Some(one) = parts[n].get(at + 1) else { return out };
        filled += length(one) - length(&parts[n][at]);
        end = end.max(one.end);
        now[0] = (ends(n, at + 1), n, at + 1);
        sink(&mut now);
    }
}

/// Puts the first entry of a heap where it belongs.
fn sink<T>(heap: &mut [((u32, u32), T, T)]) {
    let mut at = 0;
    loop {
        let (left, right) = (2 * at + 1, 2 * at + 2);
        let least = if right < heap.len() && heap[right].0 < heap[left].0 { right } else { left };
        if least >= heap.len() || heap[least].0 >= heap[at].0 {
            return;
        }
        heap.swap(at, least);
        at = least;
    }
}

/// Those of the first list with none of the second in them or that near.
fn without(found: &[Vec<Stretch>], [before, after]: [i64; 2]) -> Vec<Stretch> {
    let [found, others] = found else { return Vec::new() };
    let mut others = others.iter().peekable();
    let is_apart = |one: &&Stretch| {
        while others.next_if(|other| i64::from(other.end) <= i64::from(one.start) - before).is_some() {}
        others.peek().is_none_or(|other| i64::from(one.end) + after <= i64::from(other.start))
    };
    found.iter().filter(is_apart).copied().collect()
}

fn containing(found: &[Vec<Stretch>]) -> Vec<Stretch> {
    let [big, little] = found else { return Vec::new() };
    let mut little = little.iter().peekable();
    let has = |big: &&Stretch| {
        while little.next_if(|little| little.start < big.start).is_some() {}
        little.peek().is_some_and(|little| little.end <= big.end)
    };
    big.iter().filter(has).copied().collect()
}

fn within(found: &[Vec<Stretch>]) -> Vec<Stretch> {
    let [big, little] = found else { return Vec::new() };
    let mut big = big.iter().peekable();
    let is_in = |little: &&Stretch| {
        while big.next_if(|big| big.end < little.end).is_some() {}
        big.peek().is_some_and(|big| big.start <= little.start)
    };
    little.iter().filter(is_in).copied().collect()
}

/// A span with the field whose lengths and documents its score goes by.
#[derive(Debug, Clone)]
pub(super) struct Spans {
    span: Span,
    field: Field,
}

impl Placing for Spans {
    fn each_word(&self, all: bool, visit: &mut dyn FnMut(&Wanted)) {
        self.span.each_word(all, &mut |words| visit(words));
    }

    fn beyond(&self) -> u32 {
        0
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn stretches(&self, places: &mut dyn FnMut(&Wanted) -> Vec<Stretch>) -> tantivy::Result<Vec<Stretch>> {
        Ok(self.span.finder(&mut |words| Ok(Finder::Here(places(words))))?.stretches(0))
    }
}

impl Shape for Spans {
    fn field(&self) -> Option<Field> {
        Some(self.field)
    }

    fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self> {
        let mut span = self.span.clone();
        let mut all = 0;
        span.each_mut(&mut |words| {
            *words = words.resolve(segments)?;
            all += words.terms().len();
            match all {
                ..=MAX_CLAUSES => Ok(()),
                _ => Err(TantivyError::InvalidArgument(format!(
                    "the patterns of a query stand for too many words, more than {MAX_CLAUSES}"
                ))),
            }
        })?;
        Ok(Self { span, field: self.field })
    }

    fn is_open(&self) -> bool {
        // Stops at the first pattern.
        let closed = |words: &mut Wanted| if words.is_open() { Err(no_match(0)) } else { Ok(()) };
        self.span.clone().each_mut(&mut { closed }).is_err()
    }

    fn text(&self, _: &Schema) -> String {
        self.span.text()
    }

    fn terms(&self) -> Vec<Term> {
        let mut terms = BTreeSet::new();
        self.span.each_word(false, &mut |words| terms.extend(words.terms().iter().cloned()));
        terms.into_iter().collect()
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.span.each_word(false, &mut |words| words.typed(visitor));
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let mut open = |words: &Wanted| Ok(Finder::Words(Words::open(segment, words, Detail::Places)?));
        let weigh = |one: &Stretch| 1.0 / (1.0 + one.loose as Score);
        Ok(Found::boxed(self.span.finder(&mut open)?, weigh))
    }

    fn similarity(&self, segments: &Segments<'_>) -> tantivy::Result<Option<Similarity>> {
        let mut places: Vec<&Wanted> = Vec::new();
        self.span.each_word(false, &mut |words| {
            if !places.contains(&words) {
                places.push(words);
            }
        });
        worth(segments, self.field, &places)
    }
}

/// A clause that has been read, with what is for the clause as a whole.
struct Read {
    span: Span,
    boost: f32,
    name: Option<String>,
}

impl Read {
    fn new(span: Span, options: &Options<'_>) -> Result<Self> {
        Ok(Self { span, boost: options.boost()?, name: options.name()? })
    }
}

/// The only entry of an object.
fn only_entry(value: &Value) -> Option<(&str, &Value)> {
    let mut entries = value.as_object()?.iter();
    let (key, value) = entries.next()?;
    entries.next().is_none().then_some((key.as_str(), value))
}

fn same_field(spans: &[&Span], why: &str) -> Result<()> {
    match spans.windows(2).all(|two| two[0].field() == two[1].field()) {
        true => Ok(()),
        false => Err(failed_to_create(why)),
    }
}

impl Building<'_> {
    pub(super) fn span_clause(&self, kind: &str, body: &Value) -> Result<Box<dyn Query>> {
        let read = self.read_span(kind, body)?;
        let query = boosted(self.span_query(&read.span)?, read.boost);
        self.named_as(&read.name, query)
    }

    fn span_query(&self, span: &Span) -> Result<Box<dyn Query>> {
        // On its own it is on the field that it is on.
        if let Span::Masked(inner, _) = span {
            return self.span_query(inner);
        }
        let name = span.field();
        let field = match self.index.type_of(name) {
            Ok(FieldType::Text | FieldType::Keyword) => self.index.field(name)?.0,
            Err(Error::Problem(problem)) if problem.kind == UNMAPPED => {
                let mut has_words = false;
                span.each_word(true, &mut |_| has_words = true);
                return match has_words {
                    true => Err(failed_to_create(format!("there is no field [{name}] to score spans by"))),
                    false => Ok(Box::new(EmptyQuery)),
                };
            }
            other => {
                other?;
                return Err(failed_to_create(format!("spans cannot be scored by the field [{name}]")));
            }
        };
        let query = PositionalQuery::boxed(Spans { span: span.clone(), field }, self.splits());
        Ok(self.on(name, || None, self.beside_shingles(name, field, query)))
    }

    fn read_span(&self, kind: &str, body: &Value) -> Result<Read> {
        self.deeper(|| match kind {
            "span_term" => self.span_term(body),
            "span_multi" => self.span_multi(body),
            "span_near" => self.span_near(body),
            "span_or" => {
                let options = Options::body(kind, body)?;
                options.only(&["clauses"])?;
                let spans = self.span_clauses(&options)?;
                let spans = spans.into_iter().map(|clause| self.inner_span(kind, "clauses", clause));
                let spans = spans.collect::<Result<Vec<_>>>()?;
                same_field(&spans.iter().collect::<Vec<_>>(), "Clauses must have same field.")?;
                Read::new(Span::Any(spans), &options)
            }
            "span_first" => {
                let options = Options::body(kind, body)?;
                options.only(&["match", "end"])?;
                let Some(inner) = options.get("match") else {
                    return Err(unreadable("span_first must have [match] span query clause"));
                };
                let inner = self.inner_span(kind, "match", inner)?;
                let end = options.whole("end")?;
                let end = end.ok_or_else(|| unreadable("span_first must have [end] set for it"))?;
                if end < 0 {
                    return Err(illegal("parameter [end] needs to be positive."));
                }
                Read::new(Span::First(inner.into(), end), &options)
            }
            "span_not" => self.span_not(body),
            "span_containing" | "span_within" => {
                let options = Options::body(kind, body)?;
                options.only(&["big", "little"])?;
                let part = |key| match options.get(key) {
                    Some(inner) => self.inner_span(kind, key, inner).map(Box::new),
                    None if kind == "span_within" => {
                        Err(unreadable(format!("span_within must include [{key}]")))
                    }
                    None => Err(illegal(format!("inner clause [{key}] cannot be null."))),
                };
                let (big, little) = (part("big")?, part("little")?);
                same_field(&[&big, &little], "big and little not same field")?;
                let span = match kind {
                    "span_within" => Span::Within(big, little),
                    _ => Span::Containing(big, little),
                };
                Read::new(span, &options)
            }
            _ => {
                let options = Options::body(MASKING, body)?;
                options.only(&["query", "field"])?;
                let Some(inner) = options.get("query") else {
                    return Err(unreadable("span_field_masking must have [query] span query clause"));
                };
                let inner = self.inner_span(MASKING, "query", inner)?;
                let Some(field) = options.text("field")? else {
                    return Err(unreadable("span_field_masking must have [field] set for it"));
                };
                Read::new(Span::Masked(inner.into(), field), &options)
            }
        })
    }

    /// A span that is a part of another one.
    fn inner_span(&self, outer: &str, key: &str, body: &Value) -> Result<Span> {
        if !body.is_object() {
            return Err(unreadable(format!("[{outer}] query does not support [{key}]")));
        }
        let Some((kind, inner)) = only_entry(body).filter(|(kind, _)| SPANS.contains(kind)) else {
            // Which is wrong in itself, unless it is another sort of clause.
            self.clause(body)?;
            return Err(unreadable(match outer {
                MASKING => format!("[{MASKING}] query must be of type span query"),
                _ => format!("{outer} [{key}] must be of type span query"),
            }));
        };
        let read = self.read_span(kind, inner)?;
        if read.boost != 1.0 {
            return Err(unreadable(format!(
                "{outer} [{key}] as a nested span clause can't have non-default boost value [{}]",
                java_text(&f64::from(read.boost).into())
            )));
        }
        if read.name.is_some() {
            self.named_as(&read.name, self.span_query(&read.span)?)?;
        }
        Ok(read.span)
    }

    /// The `clauses` of a clause, at least one.
    fn span_clauses<'v>(&self, options: &Options<'v>) -> Result<Vec<&'v Value>> {
        let clause = options.clause;
        match options.get("clauses") {
            Some(Value::Array(clauses)) if !clauses.is_empty() => Ok(clauses.iter().collect()),
            None | Some(Value::Array(_)) => Err(unreadable(format!("{clause} must include [clauses]"))),
            Some(_) => Err(unreadable(format!("[{clause}] query does not support [clauses]"))),
        }
    }

    fn span_near(&self, body: &Value) -> Result<Read> {
        let options = Options::body("span_near", body)?;
        options.only(&["clauses", "slop", "in_order"])?;
        let slop = options.whole("slop")?.unwrap_or(0);
        let in_order = options.flag("in_order", true)?;
        let mut parts = Vec::new();
        // The field of the first of them, gaps included.
        let mut field: Option<String> = None;
        for clause in self.span_clauses(&options)? {
            let (part, name) = match only_entry(clause) {
                Some(("span_gap", body)) => {
                    let (name, _) = one_field("span_gap", body)?;
                    let places = Options::body("span_gap", body)?.whole(name)?;
                    let places = places.ok_or_else(|| illegal("value cannot be null"))?;
                    if places < 0 {
                        return Err(not_yet("[span_gap] with less than no places"));
                    }
                    (Part::Gap(places), name.to_string())
                }
                _ => {
                    let span = self.inner_span("span_near", "clauses", clause)?;
                    let name = span.field().to_string();
                    (Part::Span(span), name)
                }
            };
            let first = field.get_or_insert_with(|| name.clone());
            match &part {
                Part::Span(span) if *first != name => {
                    let why = format!("Cannot add clause {} to SpanNearQuery for field {first}", span.text());
                    return Err(failed_to_create(why));
                }
                Part::Gap(_) if *first != name => {
                    return Err(failed_to_create("[span_near] clauses must have same field"));
                }
                Part::Gap(_) if !in_order => {
                    return Err(failed_to_create("Gaps can only be added to ordered near queries"));
                }
                _ => parts.push(part),
            }
        }
        if matches!(parts[0], Part::Gap(_)) && slop > MOST_IN_FRONT {
            let why = format!("[span_near] with a gap in front and a [slop] above {MOST_IN_FRONT}");
            return Err(not_yet(why));
        }
        let field = field.unwrap_or_default();
        let span = match parts.iter().filter_map(Part::span).count() {
            0 => Span::Nothing { field, why: "only gaps".to_string() },
            1 if parts.len() == 1 => match parts.pop() {
                Some(Part::Span(only)) => only,
                _ => unreachable!("it was counted"),
            },
            _ => Span::Near { parts, slop, in_order },
        };
        Read::new(span, &options)
    }

    fn span_not(&self, body: &Value) -> Result<Read> {
        let options = Options::body("span_not", body)?;
        options.only(&["include", "exclude", "dist", "pre", "post"])?;
        let part = |key| match options.get(key) {
            Some(inner) => self.inner_span("span_not", key, inner).map(Box::new),
            None => Err(unreadable(format!("span_not must have [{key}] span query clause"))),
        };
        let (include, exclude) = (part("include")?, part("exclude")?);
        let around = match (options.whole("dist")?, options.whole("pre")?, options.whole("post")?) {
            (Some(both), None, None) => [both, both],
            (None, before, after) => [before.unwrap_or(0), after.unwrap_or(0)],
            _ => {
                let why = "span_not can either use [dist] or [pre] & [post] (or none)";
                return Err(unreadable(why));
            }
        };
        same_field(&[&include, &exclude], "Clauses must have same field.")?;
        Read::new(Span::Not(include, exclude, around.map(|places| places.max(0))), &options)
    }

    /// A field with the places of its words, or none if it is not mapped.
    fn spanned(&self, clause: &str, name: &str) -> Result<Option<Field>> {
        let field_type = match self.index.type_of(name) {
            Err(Error::Problem(problem)) if problem.kind == UNMAPPED => return Ok(None),
            field_type => field_type?,
        };
        let is_kept = || {
            let is_whole = self.index.mapped(name).is_none_or(|field| field.kind != Kind::MatchOnlyText);
            let field = self.index.field(name).ok().map(|(field, _)| field);
            field.filter(|field| is_whole && !self.index.refuses_positions(name, *field))
        };
        match (field_type == FieldType::Text).then(is_kept).flatten() {
            Some(field) => Ok(Some(field)),
            None => Err(failed_to_create(format!(
                "Span {clause} query requires position data, but field {name} was indexed without position data"
            ))),
        }
    }

    fn span_term(&self, body: &Value) -> Result<Read> {
        // The word goes by two names.
        let key = match one_field("span_term", body)?.1 {
            Value::Object(map) if !map.contains_key("value") && map.contains_key("term") => "term",
            _ => "value",
        };
        let (name, value, options) = field_clause("span_term", body, key, &[])?;
        let word = scalar_text(value)?;
        let field_name = name.to_string();
        let span = match self.spanned("term", name)? {
            None => Span::Nothing { why: format!("unmapped field: {name}"), field: field_name },
            Some(field) => {
                self.whole_words(name, "span_term", &word)?;
                let words = match self.index.beginnings(name) {
                    Some(lengths) => self.with_beginnings(field, lengths, &[&word], false)?,
                    None => Wanted::These(vec![Term::from_field_text(field, &word)]),
                };
                Span::Words { field: field_name, words, text: format!("{name}:{word}") }
            }
        };
        Read::new(span, &options)
    }

    fn span_multi(&self, body: &Value) -> Result<Read> {
        let options = Options::body("span_multi", body)?;
        options.only(&["match"])?;
        let (kind, inner) = match options.get("match") {
            None => return Err(unreadable("[span_multi] must have [match] multi term query clause")),
            Some(inner @ Value::Object(_)) => match only_entry(inner) {
                Some((kind @ ("prefix" | "wildcard" | "regexp" | "fuzzy" | "range"), inner)) => (kind, inner),
                _ => {
                    self.clause(inner)?;
                    return Err(unreadable("[span_multi] [match] must be of type multi term query"));
                }
            },
            Some(_) => return Err(unreadable("[span_multi] query does not support [match]")),
        };
        // Finds what is wrong with it.
        self.clause(options.get("match").expect("just read"))?;
        let (name, _) = one_field(kind, inner)?;
        let span = match self.spanned("multi term", name)? {
            Some(field) => {
                let (words, text) = self.words_of_pattern(kind, inner, name, field)?;
                let text = format!("SpanMultiTermQueryWrapper({name}:{text})");
                Span::Words { field: name.to_string(), words, text }
            }
            // This one is on no field, not even its own.
            None => {
                Span::Nothing { field: String::new(), why: "Inner query rewrote to match_none".to_string() }
            }
        };
        Read::new(span, &options)
    }

    /// The words of a field that a clause with a pattern finds, and how
    /// Lucene writes that.
    fn words_of_pattern(
        &self,
        kind: &str,
        body: &Value,
        name: &str,
        field: Field,
    ) -> Result<(Wanted, String)> {
        if kind == "range" {
            return self.words_between(body, name, field);
        }
        let key = match one_field(kind, body)?.1 {
            Value::Object(map) if !map.contains_key("value") && map.contains_key("wildcard") => "wildcard",
            _ => "value",
        };
        let known = [
            "case_insensitive",
            "rewrite",
            "flags",
            "max_determinized_states",
            "fuzziness",
            "prefix_length",
            "max_expansions",
            "transpositions",
        ];
        let (_, value, options) = field_clause(kind, body, key, &known)?;
        let asked = scalar_text(value)?;
        self.whole_words(name, kind, &asked)?;
        let rewrite = Rewrite::parse(options.text("rewrite")?)?;
        let folds = options.flag("case_insensitive", false)?;
        let beginnings = self.index.beginnings(name);
        let matcher = match kind {
            "prefix" => {
                let text = self.as_indexed(name, asked)?;
                self.compile(states_of(&text), |effort| prefix(&text, folds, effort))?
            }
            "wildcard" => {
                let text = outside_of_operators(&asked, |part| self.as_indexed(name, part))?;
                self.compile(DEFAULT_STATES, |effort| wildcard(&text, folds, effort))?
            }
            "regexp" => {
                self.not_too_long(&asked, "regex ", "Regexp Query request")?;
                let flags = options.text("flags")?;
                let flags = flags.map_or(Ok(Flags::ALL), |flags| Flags::parse(&flags));
                let flags = flags.map_err(|unknown| illegal(format!("Unknown regexp flag [{unknown}]")))?;
                let states = options.whole("max_determinized_states")?.unwrap_or(DEFAULT_STATES as i32);
                self.expression(&asked, flags, folds, states.max(0) as u32)?
            }
            _ => {
                let text = self.as_indexed(name, asked)?;
                let (same, expansions, swaps) = reach_options(&options)?;
                let fuzziness = match options.get("fuzziness") {
                    None => Fuzziness::AUTO,
                    some => Fuzziness::parse(some)?,
                };
                let edits = fuzziness.edits(&text);
                let reach = Reach { same, expansions, swaps, ..Reach::edits(edits) };
                let shown = format!("{text}~{edits}");
                if beginnings.is_none() {
                    let near = Near { term: Term::from_field_text(field, &text), reach };
                    return Ok((Wanted::Near(near), shown));
                }
                self.near_matcher(&text, reach)?
            }
        };
        let text = matcher.text.clone();
        if let Some(beginnings) = beginnings {
            let matcher = Arc::new(beginnings.among(matcher));
            return Ok((Wanted::Every { field, matcher, typed: Vec::new() }, text));
        }
        let (most, too_many) = match rewrite {
            Some(few @ (Rewrite::Top(_) | Rewrite::TopConstant(_) | Rewrite::TopBlended(_))) => {
                (few.limit(), TooMany::KeepFirst)
            }
            _ => (MAX_CLAUSES, TooMany::Refuse),
        };
        Ok((Wanted::Like { field, matcher: Arc::new(matcher), most, too_many }, text))
    }

    fn words_between(&self, body: &Value, name: &str, field: Field) -> Result<(Wanted, String)> {
        let options = Options::body("range", one_field("range", body)?.1)?;
        let end = |with: &str, without: &str| -> Result<Bound<String>> {
            Ok(match (options.text(with)?, options.text(without)?) {
                (None, Some(text)) => Bound::Excluded(self.as_indexed(name, text)?),
                (Some(text), _) => Bound::Included(self.as_indexed(name, text)?),
                (None, None) => Bound::Unbounded,
            })
        };
        let (lower, upper) = (end("gte", "gt")?, end("lte", "lt")?);
        let words = match self.index.beginnings(name) {
            None => Wanted::Between { field, lower, upper, most: MAX_CLAUSES },
            Some(beginnings) => {
                let ends = (lower.as_ref().map(String::as_str), upper.as_ref().map(String::as_str));
                let matcher = self.compile(DEFAULT_STATES, |effort| between(ends.0, ends.1, effort))?;
                let matcher = Arc::new(beginnings.among(matcher));
                Wanted::Every { field, matcher, typed: Vec::new() }
            }
        };
        let text = words.text();
        Ok((words, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each as where it starts, where it ends and how loose it is.
    type Shown = (u32, u32, i32);

    fn at(places: &[(u32, u32)]) -> Vec<Stretch> {
        places.iter().map(|(start, end)| Stretch::new(*start, *end)).collect()
    }

    fn shown(found: &[Stretch]) -> Vec<Shown> {
        found.iter().map(|one| (one.start, one.end, one.loose)).collect()
    }

    fn words(places: &[u32]) -> Vec<Stretch> {
        places.iter().map(|place| Stretch::new(*place, place + 1)).collect()
    }

    #[test]
    fn spans_near_each_other() {
        let in_order = |parts: &[Vec<Stretch>], lead: Option<i64>, after: &[i64], slop: i64| {
            shown(&one_after_the_other(parts, &Gaps { lead, after: after.to_vec() }, slop))
        };
        let two = [words(&[0, 5, 6]), words(&[2, 7])];
        assert_eq!(in_order(&two, None, &[0, 0], 1), [(0, 3, 1), (5, 8, 1), (6, 8, 0)]);
        assert_eq!(in_order(&two, None, &[1, 2], 0), [(0, 5, 0), (5, 10, 0)]);
        // The second word has none after it any more.
        assert_eq!(in_order(&[words(&[0, 5]), words(&[2])], None, &[0, 0], 9), [(0, 3, 1)]);
        let one = [words(&[0, 3, 4])];
        assert_eq!(in_order(&one, Some(2), &[0], 0), [(1, 4, 0), (2, 5, 0)]);
        assert_eq!(in_order(&one, Some(2), &[0], 9), [(0, 4, 1), (1, 4, 0), (2, 5, 0)]);

        let two = [words(&[1, 9]), words(&[0, 2])];
        assert_eq!(shown(&side_by_side(&two, 0)), [(0, 2, 2), (1, 3, 2)]);
        // The same word is near itself.
        assert_eq!(shown(&side_by_side(&[words(&[4]), words(&[4])], -1)), [(4, 5, 1)]);
    }

    #[test]
    fn spans_in_and_around_others() {
        let big = at(&[(0, 4), (5, 9)]);
        let little = words(&[2, 4, 7]);
        assert_eq!(shown(&containing(&[big.clone(), little.clone()])), [(0, 4, 0), (5, 9, 0)]);
        assert_eq!(shown(&within(&[big, little.clone()])), [(2, 3, 0), (7, 8, 0)]);
        let others = words(&[5]);
        assert_eq!(
            shown(&without(&[little.clone(), others.clone()], [0, 0])),
            [(2, 3, 0), (4, 5, 0), (7, 8, 0)]
        );
        assert_eq!(shown(&without(&[little.clone(), others.clone()], [0, 1])), [(2, 3, 0), (7, 8, 0)]);
        assert_eq!(shown(&without(&[little, others], [2, 0])), [(2, 3, 0), (4, 5, 0)]);
        let all = all_of(vec![words(&[3, 5]), words(&[3])]);
        assert_eq!(shown(&all), [(3, 4, 0), (3, 4, 0), (5, 6, 0)]);
    }
}
