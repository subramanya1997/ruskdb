//! Highlighting: fragments of a hit's fields with what matched marked.
//!
//! What to mark is read from the query, per field, and found again in the
//! text of the field, which is taken apart as it was when it was indexed.
//! Nothing extra is stored in the index for this.

mod boundaries;
mod passages;
mod plain;
mod request;
mod windows;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::{FieldType, Kind, Problem, Result};
use ruskdb_split::{MappedField, Scalar};
use serde_json::{Map, Value};
use smallvec::{SmallVec, smallvec};
use tantivy::query::AllQuery;
use tantivy::schema::Field;

use crate::fetch::Held;
use crate::query::sought::{Budget, Few, Granted, Holds, How, Levels, Mark, On, Run, Sought};
use crate::query::{Occasion, QueryBuilder, Span, ToMark, only_why};
use crate::service::QueryContext;

use passages::{Cut, forth, units};
pub use request::HighlightSpec;
use request::{Asked, Reach, Scanner};
use windows::Edges;

/// Fragments that may be asked for and units of a text that are analyzed,
/// unless the index says otherwise.
const MAX_FRAGMENTS: u64 = 10_000;
const MAX_ANALYZED: u64 = 1_000_000;

/// What all hits of an index in one answer may take: about 500 MB of text,
/// or a quarter of that in fragments.
const EFFORT: u64 = 1_000_000_000;
const EFFORT_TO_READ: u64 = 2;
const EFFORT_TO_WRITE: u64 = 8;

/// Read beyond the last word that counts, as what follows a word may say
/// where it ends.
const LOOK_AHEAD: usize = 256;

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// A part of a text to show, in bytes.
#[derive(Debug, Clone)]
struct Fragment {
    start: usize,
    end: usize,
    /// Which of the marks are in it.
    marks: Range<usize>,
    score: f32,
}

/// How to cut a text into fragments.
enum Style {
    Unified(Cut),
    Plain { size: usize, simple: bool },
    Windows { size: usize, margin: usize, edges: Edges },
}

/// A field to highlight.
struct Planned {
    /// What the field was asked for by, which may be another name than its own.
    name: String,
    field: MappedField,
    /// Knows the field, which may be one of nested objects.
    builder: Arc<QueryBuilder>,
    /// The fields of a document that have its values.
    sources: Vec<String>,
    /// The value of every document, if they all have the same.
    constant: Option<Value>,
    asked: Asked,
    /// What to look for, by the field whose words are looked at.
    sought: Vec<(MappedField, Sought)>,
    how: How,
    /// The style, or why there is none, which is said once there is a hit.
    style: Result<Style, Problem>,
    /// Whether the index knows where the words are, so that a text may have
    /// any length.
    has_offsets: bool,
    /// Whether what matches in the field itself is counted twice.
    counts_twice: bool,
}

/// A value of a document, and as it is shown.
struct Given<'v> {
    value: &'v Value,
    shown: Cow<'v, str>,
}

/// Marks what matched in the fields of hits, for one request.
pub(crate) struct Highlighter {
    fields: Vec<Planned>,
    /// Units of a text that are analyzed.
    limit: usize,
    budget: Budget,
}

/// The hit whose fields are highlighted.
#[derive(Clone, Copy)]
pub(crate) struct Place<'a> {
    pub index: &'a str,
    pub doc: u32,
}

/// An option of the mapping of a field, or of the field that brings it.
fn option<'c>(ctx: &'c QueryContext, field: &MappedField, key: &str) -> &'c str {
    let own = match field.part {
        Some(_) => field.name.rsplit_once('.').map_or("", |(name, _)| name),
        None => &field.name,
    };
    ctx.config.mapping.get(own).and_then(|mapping| mapping.text(key)).unwrap_or_default()
}

fn has_vectors(ctx: &QueryContext, field: &MappedField) -> bool {
    option(ctx, field, "term_vector").starts_with("with_positions_offsets")
}

fn is_words(field: &MappedField) -> bool {
    matches!(field.field_type, FieldType::Text | FieldType::Keyword)
}

impl Highlighter {
    /// `query` is the one that all hits match, unless some may be there for
    /// their vectors.
    pub fn new(
        ctx: &QueryContext,
        spec: &HighlightSpec,
        query: Option<&Value>,
        beside_vectors: bool,
        occasion: &Occasion,
    ) -> Result<Self> {
        let mapper = ctx.builder.mapper();
        let budget = Budget::new(EFFORT);
        let build = |dsl: &Value| ctx.builder.build_to_mark(dsl, occasion);
        let mut query = match query {
            Some(query) if !spec.fields.is_empty() => build(query)?,
            _ => ToMark { query: Box::new(AllQuery), by_words: false },
        };
        query.by_words |= beside_vectors;
        let of_words: HashSet<Field> = mapper
            .all()
            .filter(|field| is_words(field) && field.runtime.is_none())
            .map(|field| field.field)
            .collect();
        let most = ctx.number_setting("highlight.max_number_of_fragments", MAX_FRAGMENTS);
        let mut fields: Vec<Planned> = Vec::new();
        let mut places: HashMap<&str, usize> = HashMap::new();
        for (name, asked) in &spec.fields {
            if asked.fragments as u64 > most {
                return Err(illegal(format!(
                    "The number of fragments requested for highlighting field [{name}] is [{}] but the maximum \
                     allowed is [{most}]. This maximum can be set by changing the \
                     [index.highlight.max_number_of_fragments] index level setting.",
                    asked.fragments
                ))
                .into());
            }
            let own = asked.query.as_ref().map(build).transpose().map_err(only_why)?;
            let is_own = own.is_some();
            let query = own.as_ref().unwrap_or(&query);
            let known = ctx.builder.each().flat_map(|builder| {
                let own = builder.mapper();
                let is_new = move |called: &str| {
                    builder.level() == ctx.builder.level() || mapper.mapped(called).is_none()
                };
                let is_whole = move |(field, called, _): &(&MappedField, &str, _)| {
                    is_new(called) && own.mapped(called).is_some_and(|whole| whole.name == field.name)
                };
                let known = own.holders(name).filter(is_whole);
                known.map(move |(field, called, _)| (builder, field, called))
            });
            let known = known.filter(|(_, field, _)| !name.contains('*') || fits_pattern(ctx, field, asked));
            let mut wanted: Vec<(_, Cow<'_, MappedField>, &str, Option<Value>)> =
                known.map(|(builder, field, called)| (builder, Cow::Borrowed(field), called, None)).collect();
            // No pattern finds these.
            if let Some(constant) = mapper.constant(name)
                && let Some(value) = constant.value()
            {
                let field = MappedField::of_constant(&ctx.config, constant, mapper.source_field())?;
                wanted.push((&ctx.builder, Cow::Owned(field), name, Some(value.into())));
            }
            for (builder, field, called, constant) in wanted {
                let planned = Planned::new(ctx, (builder, &field), asked, query, is_own, &of_words, &budget)?;
                let planned = Planned { name: called.to_owned(), constant, ..planned };
                // Of other objects a hit has what is in its source, and not
                // what is stored with them.
                let is_away = field.stored && builder.level() != ctx.builder.level();
                let has_none = is_away || (planned.sought.is_empty() && asked.no_match == 0);
                if planned.style.is_ok() && has_none {
                    continue;
                }
                // Of several requests for a field, the last one counts.
                match places.get(called) {
                    Some(at) => fields[*at] = planned,
                    None => {
                        places.insert(called, fields.len());
                        fields.push(planned);
                    }
                }
            }
        }
        let limit = ctx.number_setting("highlight.max_analyzed_offset", MAX_ANALYZED);
        Ok(Self { fields, limit: usize::try_from(limit).unwrap_or(usize::MAX), budget })
    }

    /// The fields that may be shown.
    pub fn fields(&self) -> impl Iterator<Item = &MappedField> {
        self.fields.iter().filter(|planned| planned.style.is_ok()).map(|planned| &planned.field)
    }

    /// `{"field": ["fragment", ...]}` for the fields that matched. `holds`
    /// says whether the hit matches a query.
    pub fn highlight(
        &self,
        ctx: &QueryContext,
        held: &Held<'_>,
        place: Place<'_>,
        holds: &mut Holds<'_>,
    ) -> Result<Option<Value>> {
        let mut out = Map::new();
        for planned in &self.fields {
            let style = planned.style.as_ref().map_err(Clone::clone)?;
            if !is_words(&planned.field) {
                continue;
            }
            let values = planned.values(held);
            if values.is_empty() {
                continue;
            }
            let bytes: usize = values.iter().map(|given| given.shown.len()).sum();
            self.budget.charge(bytes as u64 * EFFORT_TO_READ)?;
            let reach = self.reach(planned, style, &values, place)?;
            let text = Text { ctx, planned, values: &values, reach, budget: &self.budget };
            let fragments = match style {
                Style::Unified(cut) => text.unified(*cut, holds)?,
                Style::Plain { size, simple } => text.plain(*size, *simple, holds)?,
                Style::Windows { size, margin, edges } => text.windows(*size, *margin, edges)?,
            };
            let written: usize = fragments.iter().filter_map(Value::as_str).map(str::len).sum();
            self.budget.charge(written as u64 * EFFORT_TO_WRITE)?;
            if !fragments.is_empty() {
                out.insert(planned.name.clone(), fragments.into());
            }
        }
        Ok((!out.is_empty()).then_some(Value::Object(out)))
    }

    /// How far into the values words count, unless all do. Refuses values
    /// that are too long.
    fn reach(
        &self,
        planned: &Planned,
        style: &Style,
        values: &[Given<'_>],
        place: Place<'_>,
    ) -> Result<Option<usize>> {
        let reach = match planned.asked.reach {
            None => None,
            Some(Reach::Limit) => Some(self.limit),
            Some(Reach::Units(units)) => Some(units),
        };
        let lengths = values.iter().map(|given| units(&given.shown));
        let length = match style {
            Style::Windows { .. } => return Ok(None),
            Style::Unified(_) if planned.has_offsets => return Ok(reach),
            Style::Unified(_) => lengths.sum::<usize>() + values.len() - 1,
            Style::Plain { .. } => lengths.max().unwrap_or(0),
        };
        if length <= self.limit || reach.is_some_and(|units| units <= self.limit) {
            return Ok(reach);
        }
        Err(illegal(format!(
            "The length [{length}] of field [{}] in doc[{}]/index[{}] exceeds the \
             [index.highlight.max_analyzed_offset] limit [{}]. With a [max_analyzed_offset] in the request that \
             is not above the limit, only the beginning of long values is looked at.",
            planned.field.name, place.doc, place.index, self.limit
        ))
        .into())
    }
}

/// Whether a field that a pattern stands for can be highlighted.
fn fits_pattern(ctx: &QueryContext, field: &MappedField, asked: &Asked) -> bool {
    let is_plain = matches!(field.kind, Kind::Text | Kind::Keyword);
    is_plain && (asked.kind.as_deref() != Some("fvh") || has_vectors(ctx, field))
}

impl Planned {
    fn new(
        ctx: &QueryContext,
        (builder, field): (&Arc<QueryBuilder>, &MappedField),
        asked: &Asked,
        query: &ToMark,
        is_own: bool,
        of_words: &HashSet<Field>,
        budget: &Budget,
    ) -> Result<Self> {
        let style = style(ctx, field, asked);
        let mapper = builder.mapper();
        let others = || asked.matched_fields.iter().filter_map(|name| mapper.mapped(name));
        let looked_at: Vec<&MappedField> = match &style {
            Err(_) => Vec::new(),
            Ok(Style::Plain { .. }) => vec![field],
            Ok(Style::Unified(_)) => std::iter::once(field).chain(others()).collect(),
            Ok(Style::Windows { .. }) if asked.matched_fields.is_empty() => vec![field],
            Ok(Style::Windows { .. }) => others().filter(|field| has_vectors(ctx, field)).collect(),
        };
        let has_offsets = option(ctx, field, "index_options") == "offsets"
            || option(ctx, field, "term_vector").contains("offsets");
        // Elsewhere, Elasticsearch looks for the field in an index of the words
        // that it is to find, in which there are none that exclude a document.
        let granted = Granted { matches: !is_own && !query.by_words, is_included: !has_offsets };
        let by_clause = ctx.config.settings.get("highlight.weight_matches_mode.enabled");
        let by_clause = by_clause.is_none_or(|value| *value != Value::Bool(false) && *value != "false");
        let how = match style {
            Ok(Style::Unified(_)) if asked.require_field_match && by_clause && !query.by_words => How::Whole,
            Ok(Style::Unified(_)) => How::Parts,
            _ => How::Words,
        };
        let mut sought: Vec<(MappedField, Sought)> = Vec::new();
        for looked_at in looked_at.into_iter().filter(|field| is_words(field)) {
            if sought.iter().any(|(known, _)| known.name == looked_at.name) {
                continue;
            }
            let level = ctx.builder.level();
            let (on, fields) = match asked.require_field_match {
                true => (On::Field(looked_at), builder.level()),
                false => (On::Any(of_words), level),
            };
            let levels = Levels { query: level, fields };
            if let Some(found) = Sought::new(&*query.query, on, levels, how, granted, budget)? {
                sought.push((looked_at.clone(), found));
            }
        }
        Ok(Self {
            name: field.name.clone(),
            field: field.clone(),
            builder: builder.clone(),
            counts_twice: asked.matched_fields.iter().any(|name| **name == *field.name),
            sources: std::iter::once(field.source.as_str())
                .chain(ctx.copied_to(&field.source))
                .map(str::to_owned)
                .collect(),
            constant: None,
            asked: asked.clone(),
            sought,
            how,
            style,
            has_offsets,
        })
    }

    /// The values of the field that are in the index.
    fn values<'v>(&'v self, held: &'v Held<'_>) -> Few<Given<'v>> {
        let given = match &self.constant {
            Some(value) => std::iter::once(value).collect(),
            None => held.stored(&self.field).unwrap_or_else(|| {
                self.sources.iter().flat_map(|source| held.source.given(&self.field, source)).collect()
            }),
        };
        let shown = |value: &'v Value| match value {
            Value::String(text) if self.field.field_type == FieldType::Text => Some(text.as_str().into()),
            // As it is in the index, which may be in another case.
            value => match self.field.taken(value) {
                Ok(Some(Scalar::Text(word))) => Some(word.into()),
                _ => None,
            },
        };
        given.into_iter().filter_map(|value| Some(Given { value, shown: shown(value)? })).collect()
    }
}

fn style(ctx: &QueryContext, field: &MappedField, asked: &Asked) -> Result<Style, Problem> {
    let name = &field.name;
    match asked.kind.as_deref() {
        None | Some("unified") => {
            if !asked.matched_fields.is_empty() && !asked.require_field_match {
                let reason = "Matched fields are not supported when [require_field_match] is set to [false]";
                return Err(illegal(reason));
            }
            Ok(Style::Unified(match asked.scanner {
                Some(Scanner::Chars) => return Err(illegal("Invalid boundary scanner type: chars")),
                Some(Scanner::Word) => Cut::Words,
                _ => Cut::Sentences(usize::try_from(asked.size).ok().filter(|size| *size > 0)),
            }))
        }
        Some("plain") => {
            let simple = match asked.fragmenter.as_deref() {
                Some("simple") => true,
                None | Some("span") => false,
                Some(other) => {
                    let reason = format!("unknown fragmenter option [{other}] for the field [{name}]");
                    return Err(illegal(reason));
                }
            };
            let whole = if simple { 0 } else { usize::MAX };
            Ok(Style::Plain { size: usize::try_from(asked.size).unwrap_or(whole), simple })
        }
        Some("fvh") => {
            if !has_vectors(ctx, field) {
                return Err(illegal(format!(
                    "the field [{name}] should be indexed with term vector with position offsets to be used \
                     with fast vector highlighter"
                )));
            }
            let margin = usize::try_from(asked.margin).map_err(|_| {
                illegal(format!("margin({}) is too small. It must be 0 or higher.", asked.margin))
            })?;
            let least = margin.saturating_mul(3).max(1);
            let size = usize::try_from(asked.size).unwrap_or(0);
            if size < least && asked.fragments > 0 {
                let reason =
                    format!("fragCharSize({}) is too small. It must be {least} or higher.", asked.size);
                return Err(illegal(reason));
            }
            let edges = match asked.scanner {
                Some(Scanner::Sentence) => Edges::Sentences,
                Some(Scanner::Word) => Edges::Words,
                _ => Edges::Chars(asked.boundary_chars.clone(), asked.boundary_max_scan),
            };
            Ok(Style::Windows { size, margin, edges })
        }
        Some(other) => Err(illegal(format!("unknown highlighter type [{other}] for the field [{name}]"))),
    }
}

/// The passages of a value, its marks, and how many units are before it.
type Cuts<'a> = (&'a str, Few<Fragment>, &'a [Mark], usize);

/// The values of a field of a hit.
struct Text<'a> {
    ctx: &'a QueryContext,
    planned: &'a Planned,
    values: &'a [Given<'a>],
    /// What begins further into the text does not count, in units.
    reach: Option<usize>,
    budget: &'a Budget,
}

impl Text<'_> {
    /// The words that `field` makes of a value, up to `reach` units.
    fn words_of(&self, field: &MappedField, given: &Given<'_>, reach: Option<usize>) -> Vec<Span> {
        let text = &*given.shown;
        if field.field_type == FieldType::Keyword {
            let taken = field.taken(given.value).ok().flatten();
            let Some(Scalar::Text(word)) = taken else { return Vec::new() };
            return vec![Span { text: word, position: 0, range: 0..text.len(), joined: false }];
        }
        let last = reach.map_or(text.len(), |units| forth(text, units));
        let ahead = last.saturating_add(LOOK_AHEAD);
        let space = |(at, c): (usize, char)| (at >= ahead && c.is_whitespace()).then_some(at);
        let end = if ahead < text.len() { text.char_indices().find_map(space) } else { None };
        let mut words = self.planned.builder.spans_of_index(field, None, &text[..end.unwrap_or(text.len())]);
        words.retain(|Span { range, .. }| {
            // An empty value may be a word.
            (range.start < range.end || text.is_empty())
                && range.start <= last
                && text.is_char_boundary(range.start)
                && text.is_char_boundary(range.end)
        });
        words
    }

    /// The words of all values, up to `reach` units of each, as if they were
    /// one text with something between them that has the length of one unit.
    fn words(&self, field: &MappedField, reach: Option<usize>) -> Vec<Span> {
        if let [only] = self.values {
            return self.words_of(field, only, reach);
        }
        let gap = self.ctx.value_gap(field);
        let (mut out, mut next, mut base) = (Vec::new(), 0, 0);
        for given in self.values {
            let mut last = None;
            for mut word in self.words_of(field, given, reach) {
                word.position += next;
                word.range = base + word.range.start..base + word.range.end;
                last = last.max(Some(word.position));
                out.push(word);
            }
            next = last.map_or(next, |last| last + 1 + gap);
            base += given.shown.len() + 1;
        }
        out
    }

    /// The place so many units into all values, with one between them.
    fn place(&self, mut left: usize) -> usize {
        let mut base = 0;
        for given in self.values {
            match left.checked_sub(units(&given.shown) + 1) {
                Some(more) => left = more,
                None => return base + forth(&given.shown, left),
            }
            base += given.shown.len() + 1;
        }
        base
    }

    fn unified(&self, cut: Cut, holds: &mut Holds<'_>) -> Result<Vec<Value>> {
        let asked = &self.planned.asked;
        let mut marks: Few<Mark> = Few::new();
        let mut keys = 0;
        // Without offsets in the index, only so much of each value is read.
        let words_to = self.reach.filter(|_| !self.planned.has_offsets);
        // A word is the same whichever field it is found in.
        let mut same: HashMap<String, u32> = HashMap::new();
        for (field, sought) in &self.planned.sought {
            let words = self.words(field, words_to);
            let mut found = sought.find(&words, self.budget, &mut |query| holds(query))?;
            let count = found.weights.len() as u32;
            if self.planned.sought.len() > 1 {
                let mut known: HashMap<u32, u32> = HashMap::new();
                found.each_word(|word, key| {
                    known.insert(key, *same.entry(word.to_string()).or_insert(keys + key));
                });
                let of_all = |key: u32| known.get(&key).copied().unwrap_or(keys + key);
                found.list.iter_mut().for_each(|mark| mark.key = of_all(mark.key));
            }
            // A field that is named among those that match counts once more.
            if self.planned.counts_twice && field.name == self.planned.field.name {
                let again = found.list.clone();
                found.list.extend(again);
            }
            match marks.is_empty() {
                true => marks = found.list,
                false => marks.extend(found.list),
            }
            keys += count;
        }
        if self.planned.sought.len() > 1 || self.planned.counts_twice {
            marks.sort_unstable();
        }
        if let Some(last) = self.reach.map(|units| self.place(units)) {
            marks.retain(|mark| mark.start <= last);
        }
        // Whole values are shown as they are.
        let finished = |shown| if asked.fragments == 0 { shown } else { trimmed(shown) };
        if marks.is_empty() {
            let first = self.values.iter().map(|given| &*given.shown).find(|shown| !shown.is_empty());
            let first = first.unwrap_or_default();
            let beginning = passages::beginning(first, asked.no_match);
            if asked.no_match == 0 || first[beginning.clone()].trim_matches(is_blank).is_empty() {
                return Ok(Vec::new());
            }
            return Ok(vec![finished(self.write(first, beginning, std::iter::empty())).into()]);
        }
        let mut cuts: SmallVec<[Cuts<'_>; 1]> = SmallVec::new();
        let (mut rest, mut base, mut before) = (&mut marks[..], 0, 0);
        for (number, given) in self.values.iter().enumerate() {
            let text = &*given.shown;
            let end = base + text.len();
            // Empty values are marked too, except for the last one.
            let next = if number + 1 < self.values.len() { end + 1 } else { end };
            let (own, others) = rest.split_at_mut(rest.partition_point(|mark| mark.start < next));
            rest = others;
            for mark in &mut *own {
                mark.start -= base;
                mark.end = (mark.end - base).min(text.len());
            }
            if !own.is_empty() {
                let whole = Fragment { start: 0, end: text.len(), marks: 0..own.len(), score: 0.0 };
                let passages =
                    if asked.fragments == 0 { smallvec![whole] } else { passages::passages(text, own, cut) };
                cuts.push((text, passages, own, before));
            }
            base = end + 1;
            before += units(text) + 1;
        }
        let count: usize = cuts.iter().map(|(_, passages, ..)| passages.len()).sum();
        let most = if asked.fragments == 0 { count } else { asked.fragments };
        if asked.by_score || count > most {
            let counts = || {
                let mut counts = vec![0; keys as usize];
                cuts.iter().flat_map(|(.., marks, _)| *marks).for_each(|mark| counts[mark.key as usize] += 1);
                counts
            };
            let counts = (self.planned.how != How::Whole).then(counts);
            let whole = passages::Whole { units: before - 1, counts };
            for (text, passages, marks, offset) in &mut cuts {
                passages::score(text, passages, marks, *offset, &whole);
            }
        }
        let all = cuts.iter().flat_map(|(text, passages, marks, _)| {
            passages.iter().map(move |passage| (*text, passage, &marks[passage.marks.clone()]))
        });
        let mut best: Few<(usize, _)> = all.enumerate().collect();
        if asked.by_score || count > most {
            best.sort_by(|(_, (_, a, _)), (_, (_, b, _))| b.score.total_cmp(&a.score));
            best.truncate(most);
        }
        if !asked.by_score {
            best.sort_unstable_by_key(|(number, _)| *number);
        }
        let write = |(_, (text, passage, marks)): (usize, (&str, &Fragment, &[Mark]))| {
            finished(self.write(text, passage.start..passage.end, merged(marks, passage.end))).into()
        };
        Ok(best.into_iter().map(write).collect())
    }

    fn plain(&self, size: usize, simple: bool, holds: &mut Holds<'_>) -> Result<Vec<Value>> {
        let asked = &self.planned.asked;
        let mut found: Vec<(f32, usize, String)> = Vec::new();
        let mut before = 0;
        for given in self.values {
            let Some((field, sought)) = self.planned.sought.first() else { break };
            let text = &*given.shown;
            let words = self.words_of(field, given, self.reach);
            let marks = sought.find(&words, self.budget, &mut |query| holds(query))?;
            if asked.fragments == 0 {
                if !marks.list.is_empty() {
                    let shown = self.write(text, 0..text.len(), merged(&marks.list, text.len()));
                    found.push((plain::worth(&marks.list, &marks.weights), found.len(), shown));
                }
                continue;
            }
            let (mut best, count) = plain::fragments(text, &words, &marks, size, simple);
            best.sort_by(|(_, a), (_, b)| b.score.total_cmp(&a.score));
            best.truncate(asked.fragments);
            for (number, Fragment { start, end, marks: inside, score }) in best {
                let shown = self.write(text, start..end, merged(&marks.list[inside], end));
                found.push((score, before + number, shown));
            }
            before += count.min(asked.fragments);
        }
        if found.is_empty() && asked.no_match > 0 {
            let first = &self.values[0];
            let words = self.words_of(&self.planned.field, first, self.reach);
            let shown =
                plain::beginning(&first.shown, &words, asked.no_match).filter(|shown| !shown.is_empty());
            return Ok(shown
                .map(|shown| self.write(&first.shown, shown, std::iter::empty()).into())
                .into_iter()
                .collect());
        }
        match asked.by_score {
            true => found.sort_by(|a, b| b.0.total_cmp(&a.0)),
            false => found.sort_by_key(|(_, number, _)| *number),
        }
        if asked.fragments > 0 {
            found.truncate(asked.fragments);
        }
        Ok(found.into_iter().map(|(.., shown)| shown.into()).collect())
    }

    fn windows(&self, size: usize, margin: usize, edges: &Edges) -> Result<Vec<Value>> {
        let asked = &self.planned.asked;
        let mut runs: Vec<Run> = Vec::new();
        for (field, sought) in &self.planned.sought {
            let mut found = sought.runs(&self.words(field, None), self.budget)?;
            found.truncate(asked.phrase_limit);
            runs.append(&mut found);
        }
        if self.planned.sought.len() > 1 {
            runs = joined(runs);
        }
        if runs.is_empty() {
            if asked.no_match == 0 {
                return Ok(Vec::new());
            }
            let first = format!("{} ", self.values[0].shown);
            let shown = windows::beginning(&first, asked.no_match, edges, self.values.len() > 1);
            return Ok(shown
                .map(|shown| self.write(&first, shown, std::iter::empty()).into())
                .into_iter()
                .collect());
        }
        let mut text = String::with_capacity(self.values.iter().map(|given| given.shown.len() + 1).sum());
        let mut places: Vec<(usize, usize)> = Vec::with_capacity(self.values.len());
        for given in self.values {
            places.push((text.len(), text.len() + given.shown.len()));
            text.push_str(&given.shown);
            text.push(' ');
        }
        let marks = runs.iter().zip(0..).map(|(run, key)| Mark { start: run.start, end: run.end, key });
        let marks: Vec<Mark> = marks.collect();
        let windows = match asked.fragments {
            0 => {
                let of = |(start, end): &(usize, usize)| {
                    let first = marks.partition_point(|mark| mark.start < *start);
                    let last = marks.partition_point(|mark| mark.start < *end);
                    Fragment { start: *start, end: *end + 1, marks: first..last, score: 0.0 }
                };
                places.iter().map(of).filter(|value| !value.marks.is_empty()).collect()
            }
            most => {
                let most = if asked.by_score { usize::MAX } else { most };
                let has_gaps = |mark: &Mark| runs[mark.key as usize].parts.len() > 1;
                windows::windows(&text, &marks, has_gaps, size, margin, most)
            }
        };
        if let Edges::Chars(_, scan) = edges {
            self.budget.charge(2 * windows.len() as u64 * text.len().min(*scan) as u64)?;
        }
        let weight = |key: u32| runs[key as usize].weight;
        let mut found = windows::fragments(&text, &places, windows, &marks, weight, edges);
        // Whole values stay in their order.
        if asked.by_score && asked.fragments > 0 {
            found.sort_by(|a, b| b.score.total_cmp(&a.score));
        }
        if asked.fragments > 0 {
            found.truncate(asked.fragments);
        }
        let write = |Fragment { start, end, marks, .. }: Fragment| {
            let parts = runs[marks].iter().flat_map(|run| run.parts.iter().map(|part| (*part, run.number)));
            let within = parts.filter(|((from, to), _)| *from >= start && *from < end && from < to);
            let clipped: Vec<_> = within.map(|((from, to), n)| (from, to.min(end), n)).collect();
            self.write(&text, start..end, clipped.into_iter()).into()
        };
        Ok(found.into_iter().map(write).collect())
    }

    /// Writes a part of a text with tags around some places, which are in
    /// order. Of several tags, each number has its own.
    fn write(
        &self,
        text: &str,
        shown: Range<usize>,
        places: impl Iterator<Item = (usize, usize, u32)> + Clone,
    ) -> String {
        let asked = &self.planned.asked;
        let (before, after) = (&asked.pre_tags, &asked.post_tags);
        let length = |tags: &[String]| tags.first().map_or(0, String::len);
        let room = places.clone().count() * (length(before) + length(after));
        let mut out = String::with_capacity(shown.len() + room);
        let put = |part: &str, out: &mut String| match asked.html {
            true => part.chars().for_each(|c| match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#x27;"),
                '/' => out.push_str("&#x2F;"),
                c => out.push(c),
            }),
            false => out.push_str(part),
        };
        let mut at = shown.start;
        for (start, end, number) in places {
            put(&text[at..start], &mut out);
            out.push_str(tag(before, number));
            put(&text[start..end], &mut out);
            out.push_str(tag(after, number));
            at = end;
        }
        put(&text[at..shown.end], &mut out);
        out
    }
}

/// Where to put tags for marks that may overlap, none of them behind `end`.
fn merged(marks: &[Mark], end: usize) -> impl Iterator<Item = (usize, usize, u32)> + Clone {
    let mut rest = marks.iter().peekable();
    std::iter::from_fn(move || {
        let first = rest.next()?;
        let mut last = first.end;
        while let Some(mark) = rest.next_if(|mark| mark.start < last) {
            last = last.max(mark.end);
        }
        Some((first.start, last.min(end), 0))
    })
}

/// Of several tags, the one for this number.
fn tag(tags: &[String], number: u32) -> &str {
    tags.get(number as usize % tags.len().max(1)).map_or("", String::as_str)
}

/// Runs that were found in several fields, those that overlap as one.
fn joined(mut runs: Vec<Run>) -> Vec<Run> {
    runs.sort_by_key(|run| (run.start, run.end));
    let mut out: Vec<Run> = Vec::with_capacity(runs.len());
    for run in runs {
        match out.last_mut() {
            Some(last) if run.start < last.end => {
                last.end = last.end.max(run.end);
                last.weight += run.weight;
                last.parts.extend(run.parts);
            }
            _ => out.push(run),
        }
    }
    for run in &mut out {
        run.parts.sort_unstable();
        let mut parts: Vec<(usize, usize)> = Vec::with_capacity(run.parts.len());
        for part in run.parts.drain(..) {
            match parts.last_mut() {
                Some(last) if part.0 < last.1 => last.1 = last.1.max(part.1),
                _ => parts.push(part),
            }
        }
        run.parts = parts;
    }
    out
}

fn is_blank(c: char) -> bool {
    c <= ' '
}

/// Without the spaces around it.
fn trimmed(mut text: String) -> String {
    text.truncate(text.trim_end_matches(is_blank).len());
    let blank = text.len() - text.trim_start_matches(is_blank).len();
    text.drain(..blank);
    text
}
