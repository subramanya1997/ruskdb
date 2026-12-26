//! The `intervals` clause: rules on how close words stand and in which
//! order.
//!
//! A source finds the smallest stretches that fulfil a rule, none of which
//! contains another. Any that does would only be a looser way to say the
//! same.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_analysis::Analyzer;
use ruskdb_common::{FieldType, Problem, Result};
use ruskdb_script::{Asked, Context};
use serde_json::{Map, Value};
use tantivy::query::{EmptyQuery, Query};
use tantivy::schema::{Field, Schema};
use tantivy::{Score, SegmentReader, TantivyError, Term};

use super::automaton::{DEFAULT_STATES, between, prefix, states_of, wildcard};
use super::constant::{narrowed, no_match};
use super::full_text::{Typed, Way};
use super::options::{Fuzziness, Options, failed_to_create, illegal, not_yet, one_field, token, unreadable};
use super::places::{Detail, Words};
use super::positions::{Pattern, PositionalQuery, Shape, TooMany, Wanted, worth};
use super::regexp::Flags;
use super::shingles::Made;
use super::similarity::Similarity;
use super::stretches::{Finder, Found, Needs, Stretch};
use super::term_level::outside_of_operators;
use super::term_level::reach_options;
use super::typed_shingles::{Run, Start, runs};
use super::with_shingles::WithShingles;
use super::{Building, MAX_CLAUSES};
use crate::fuzzy::{Near, Reach};
use crate::scripts::Ready;
use crate::together::Segments;

/// Words a pattern may stand for.
const MAX_WORDS: usize = 1024;

/// Where a stretch has to be, going by another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Relation {
    Containing,
    /// Lucene takes one that only runs into the end of the other, or lies
    /// inside of it, for one that contains it when that is not wanted.
    Meeting,
    Within,
    Overlapping,
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Source {
    Words(Wanted),
    /// One after the other.
    Ordered(Vec<Source>),
    /// The same without anything in between.
    Adjacent(Vec<Source>),
    Unordered(Vec<Source>),
    Any(Vec<Source>),
    /// So many in a row of the same.
    Repeated(Box<Source>, usize),
    /// With so many places in front of it, where words were left out.
    After(Box<Source>, u32),
    /// Words side by side that a field with shingles has as fewer words.
    Joined(Box<Source>, Joined),
    /// With at most so many places between its parts.
    Close(Box<Source>, i32),
    /// Those for which there is, or is not, one of the others.
    Filtered {
        source: Box<Source>,
        relation: Relation,
        wanted: bool,
        other: Box<Source>,
    },
    /// Those a script takes.
    Checked(Box<Source>, Ready),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Joined {
    /// How far into the first of them its own first word is.
    lead: u32,
    tokens: u32,
    fewest: u32,
    /// How far the last one goes on in the text.
    beyond: u32,
}

impl Source {
    /// How Lucene writes it.
    fn text(&self) -> String {
        let several = |name: &str, sources: &[Source]| {
            let each: Vec<String> = sources.iter().map(Source::text).collect();
            format!("{name}({})", each.join(","))
        };
        match self {
            Self::Words(words) => words.text(),
            Self::Ordered(sources) => several("ORDERED", sources),
            Self::Adjacent(sources) => several("BLOCK", sources),
            Self::Unordered(sources) => several("UNORDERED", sources),
            Self::Any(sources) => several("or", sources),
            Self::Repeated(source, times) => format!("REPEAT({},{times})", source.text()),
            Self::After(source, places) => format!("EXTEND({},{places},0)", source.text()),
            Self::Close(source, gaps) => format!("MAXGAPS/{gaps}({})", source.text()),
            Self::Joined(source, _) => source.text(),
            Self::Checked(source, script) => {
                format!("FILTER({})({})", script.script().source(), source.text())
            }
            Self::Filtered { source, relation, wanted, other } => {
                let (source, other) = (source.text(), other.text());
                let far = i32::MAX;
                match (relation, wanted) {
                    (Relation::Containing, _) => format!("CONTAINING({source},{other})"),
                    (Relation::Meeting, _) => format!("NOT_CONTAINING({source},{other})"),
                    (Relation::Within, true) => format!("CONTAINED_BY({source},{other})"),
                    (Relation::Within, false) => format!("NOT_CONTAINED_BY({source},{other})"),
                    (Relation::Overlapping, true) => format!("OVERLAPPING({source},{other})"),
                    (Relation::Overlapping, false) => format!("NON_OVERLAPPING({source},{other})"),
                    (Relation::Before, _) => {
                        format!("CONTAINED_BY({source},EXTEND(PRECEDING({other}),{far},0))")
                    }
                    (Relation::After, _) => {
                        format!("CONTAINED_BY({source},EXTEND(FOLLOWING({other}),0,{far}))")
                    }
                }
            }
        }
    }

    fn field(&self) -> Option<Field> {
        match self {
            Self::Words(words) => words.field(),
            Self::Ordered(all) | Self::Adjacent(all) | Self::Unordered(all) | Self::Any(all) => {
                all.iter().find_map(Self::field)
            }
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Joined(source, _) => source.field(),
            Self::Filtered { source, .. } | Self::Checked(source, _) => source.field(),
        }
    }

    fn nothing() -> Self {
        Self::Words(Wanted::These(Vec::new()))
    }

    fn any(sources: Vec<Source>) -> Self {
        let mut flat = Vec::with_capacity(sources.len());
        for source in sources {
            match source {
                Self::Any(inner) => flat.extend(inner),
                source => flat.push(source),
            }
        }
        match flat.len() {
            0 => Self::nothing(),
            1 => flat.pop().expect("length checked"),
            _ => Self::Any(flat),
        }
    }

    /// Any of these ways to write something.
    fn any_way(ways: Vec<Way>) -> Result<Self> {
        Ok(Self::any(ways.into_iter().map(Self::spelled).collect::<Result<_>>()?))
    }

    fn spelled(way: Way) -> Result<Self> {
        let mut next = 0;
        let word = |(at, words)| {
            let gap = at - std::mem::replace(&mut next, at + 1);
            Self::Words(words).after(gap as u32)
        };
        Self::adjacent(way.into_iter().map(word).collect())
    }

    /// Words side by side, as any number of words that a field with shingles
    /// has for them.
    fn run(run: Run) -> Result<Self> {
        let (Some((first, _)), Some((last, _))) = (run.words.first(), run.words.last()) else {
            return Ok(Self::nothing());
        };
        let (lead, length) = (*first, last + 1);
        if (lead, run.fewest, &run.tokens[..]) == (0, length, &[length]) {
            return Self::spelled(run.words);
        }
        let words = Self::spelled(run.words.into_iter().map(|(at, words)| (at - lead, words)).collect())?;
        let each = run.tokens.into_iter().map(|tokens| {
            let joined = Joined {
                lead: lead as u32,
                tokens: tokens as u32,
                fewest: run.fewest as u32,
                beyond: length.saturating_sub(tokens) as u32,
            };
            Self::Joined(Box::new(words.clone()), joined)
        });
        Ok(Self::any(each.collect()))
    }

    fn ordered(sources: Vec<Source>) -> Self {
        let mut flat: Vec<(Source, usize)> = Vec::with_capacity(sources.len());
        for source in sources {
            match flat.last_mut() {
                Some((last, times)) if *last == source => *times += 1,
                _ => flat.push((source, 1)),
            }
        }
        Self::of_several(flat, Self::Ordered)
    }

    fn unordered(sources: Vec<Source>) -> Self {
        // What a script keeps to itself has no part in whether two are equal.
        #[allow(clippy::mutable_key_type)]
        let mut times: HashMap<&Source, usize> = HashMap::with_capacity(sources.len());
        sources.iter().for_each(|source| *times.entry(source).or_default() += 1);
        let first = |source: &Source| times.remove(source).map(|times| (source.clone(), times));
        let flat = sources.iter().filter_map(first).collect();
        Self::of_several(flat, Self::Unordered)
    }

    fn of_several(sources: Vec<(Source, usize)>, make: impl FnOnce(Vec<Source>) -> Self) -> Self {
        let repeated = |(source, times)| match times {
            1 => source,
            _ => Self::Repeated(Box::new(source), times),
        };
        let mut sources: Vec<Source> = sources.into_iter().map(repeated).collect();
        if sources.len() == 1 { sources.pop().expect("length checked") } else { make(sources) }
    }

    fn adjacent(mut sources: Vec<Source>) -> Result<Self> {
        if sources.len() == 1 {
            return Ok(sources.pop().expect("length checked"));
        }
        Ok(Self::any(product(&sources, Self::Adjacent)?))
    }

    fn close(self, gaps: i32) -> Result<Self> {
        let close = |source| Self::Close(Box::new(source), gaps);
        Ok(Self::any(self.ways()?.into_iter().map(close).collect()))
    }

    fn checked(self, script: &Ready) -> Result<Self> {
        let checked = |source| Self::Checked(Box::new(source), script.clone());
        Ok(Self::any(self.ways()?.into_iter().map(checked).collect()))
    }

    fn after(self, places: u32) -> Self {
        if places == 0 { self } else { Self::After(Box::new(self), places) }
    }

    fn filtered(self, relation: Relation, wanted: bool, other: Source) -> Result<Self> {
        let filtered = |source: Source, other: Source| Self::Filtered {
            source: Box::new(source),
            relation,
            wanted,
            other: Box::new(other),
        };
        // Of the one that has to be large every way counts, not only the
        // smallest stretches of all.
        let within = self.size() + other.size();
        let each: Vec<Source> = match relation {
            Relation::Overlapping if wanted => vec![filtered(self, other)],
            Relation::Containing | Relation::Meeting | Relation::Overlapping => {
                let sources = self.ways()?;
                few(sources.len(), within)?;
                sources.into_iter().map(|source| filtered(source, other.clone())).collect()
            }
            Relation::Within | Relation::Before | Relation::After => {
                let others = other.ways()?;
                few(others.len(), within)?;
                others.into_iter().map(|other| filtered(self.clone(), other)).collect()
            }
        };
        Ok(Self::any(each))
    }

    /// The different ways to fulfil this. The smallest stretch is not always
    /// the one that also fulfils what else is asked of it. Ways that take up
    /// one place need no telling apart.
    fn ways(&self) -> Result<Vec<Source>> {
        let (short, mut ways): (Vec<_>, Vec<_>) = self.alternatives()?.into_iter().partition(Self::is_single);
        if !short.is_empty() {
            ways.insert(0, Self::any(short));
        }
        Ok(ways)
    }

    fn is_single(&self) -> bool {
        match self {
            Self::Joined(_, joined) => joined.tokens == 1,
            source => source.least() == 1,
        }
    }

    fn alternatives(&self) -> Result<Vec<Source>> {
        Ok(match self {
            Self::Any(sources) => {
                let each = sources.iter().map(Self::alternatives).collect::<Result<Vec<_>>>()?;
                each.into_iter().flatten().collect()
            }
            Self::Ordered(sources) => product(sources, Self::Ordered)?,
            Self::Adjacent(sources) => product(sources, Self::Adjacent)?,
            Self::Unordered(sources) => product(sources, Self::Unordered)?,
            Self::After(source, places) => {
                source.alternatives()?.into_iter().map(|source| source.after(*places)).collect()
            }
            source => vec![source.clone()],
        })
    }

    /// How many sources it is made of.
    fn size(&self) -> usize {
        1 + match self {
            Self::Words(_) => 0,
            Self::Ordered(sources)
            | Self::Adjacent(sources)
            | Self::Unordered(sources)
            | Self::Any(sources) => sources.iter().map(Self::size).sum(),
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Joined(source, _)
            | Self::Checked(source, _) => source.size(),
            Self::Filtered { source, other, .. } => source.size() + other.size(),
        }
    }

    /// The fewest places a stretch can take up.
    fn least(&self) -> i32 {
        let sum = |sources: &[Source]| sources.iter().map(Self::least).fold(0, i32::saturating_add);
        match self {
            Self::Words(_) => 1,
            Self::Ordered(sources) | Self::Adjacent(sources) | Self::Unordered(sources) => sum(sources),
            Self::Any(sources) => sources.iter().map(Self::least).min().unwrap_or(0),
            Self::Repeated(source, _)
            | Self::Close(source, _)
            | Self::Checked(source, _)
            | Self::Filtered { source, .. } => source.least(),
            Self::After(source, places) => source.least().saturating_add_unsigned(*places),
            Self::Joined(_, joined) => joined.fewest as i32,
        }
    }

    fn each_word(&self, all: bool, visit: &mut dyn FnMut(&Wanted)) {
        match self {
            Self::Words(words) => visit(words),
            Self::Ordered(sources)
            | Self::Adjacent(sources)
            | Self::Unordered(sources)
            | Self::Any(sources) => sources.iter().for_each(|source| source.each_word(all, visit)),
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Joined(source, _)
            | Self::Checked(source, _) => source.each_word(all, visit),
            Self::Filtered { source, other, .. } => {
                source.each_word(all, visit);
                if all {
                    other.each_word(all, visit);
                }
            }
        }
    }

    fn each_mut(
        &mut self,
        visit: &mut impl FnMut(&mut Wanted) -> tantivy::Result<()>,
    ) -> tantivy::Result<()> {
        match self {
            Self::Words(words) => visit(words),
            Self::Ordered(sources)
            | Self::Adjacent(sources)
            | Self::Unordered(sources)
            | Self::Any(sources) => sources.iter_mut().try_for_each(|source| source.each_mut(visit)),
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Joined(source, _)
            | Self::Checked(source, _) => source.each_mut(visit),
            Self::Filtered { source, other, .. } => {
                source.each_mut(visit)?;
                other.each_mut(visit)
            }
        }
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        match self {
            Self::Words(words) => words.typed(visitor),
            Self::Ordered(sources)
            | Self::Adjacent(sources)
            | Self::Unordered(sources)
            | Self::Any(sources) => sources.iter().for_each(|source| source.typed(visitor)),
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Joined(source, _)
            | Self::Checked(source, _) => source.typed(visitor),
            Self::Filtered { source, other, .. } => {
                source.typed(visitor);
                other.typed(visitor);
            }
        }
    }

    /// How many words a value must have for this, and whether they are among
    /// those that are looked for.
    fn side_by_side(&self) -> (u32, bool) {
        match self {
            Self::Words(_) => (1, true),
            Self::Joined(source, joined) => {
                let size = joined.tokens + joined.beyond;
                (size, source.least() >= size as i32)
            }
            Self::Ordered(sources) | Self::Adjacent(sources) | Self::Unordered(sources) => {
                sources.iter().map(Self::side_by_side).max().unwrap_or((0, true))
            }
            Self::Any(sources) => {
                let each = || sources.iter().map(Self::side_by_side);
                // None of nothing is ever found.
                (each().map(|(size, _)| size).min().unwrap_or(u32::MAX), each().all(|(_, found)| found))
            }
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Filtered { source, .. }
            | Self::Checked(source, _) => source.side_by_side(),
        }
    }

    /// Leaves out words side by side in fields that `is_whole` tells of. All
    /// words of a value are in one place there.
    fn without_neighbours(self, is_whole: &dyn Fn(Field) -> bool) -> Self {
        match self {
            Self::Adjacent(_) if self.unplaced(is_whole).is_some() => Self::nothing(),
            Self::Any(sources) => {
                Self::any(sources.into_iter().map(|source| source.without_neighbours(is_whole)).collect())
            }
            source => source,
        }
    }

    /// A field without places, of which `is_whole` tells, whose words are to
    /// be in an order or at a distance here.
    fn unplaced(&self, is_whole: &dyn Fn(Field) -> bool) -> Option<Field> {
        match self {
            Self::Words(_) => None,
            Self::Unordered(sources) | Self::Any(sources) => {
                sources.iter().find_map(|source| source.unplaced(is_whole))
            }
            Self::After(source, _) | Self::Joined(source, _) => source.unplaced(is_whole),
            _ => {
                let mut found = None;
                self.each_word(true, &mut |words| {
                    found = found.or(words.field().filter(|field| is_whole(*field)));
                });
                found
            }
        }
    }

    /// How far a stretch may go on in the text.
    fn beyond(&self) -> u32 {
        match self {
            Self::Words(_) => 0,
            Self::Joined(_, joined) => joined.beyond,
            Self::Ordered(sources)
            | Self::Adjacent(sources)
            | Self::Unordered(sources)
            | Self::Any(sources) => sources.iter().map(Self::beyond).max().unwrap_or(0),
            Self::Repeated(source, _)
            | Self::After(source, _)
            | Self::Close(source, _)
            | Self::Filtered { source, .. }
            | Self::Checked(source, _) => source.beyond(),
        }
    }

    /// Finds this wherever `open` finds the words. Scripts run apart from
    /// any document without a segment.
    fn finder(
        &self,
        segment: Option<&SegmentReader>,
        open: &mut dyn FnMut(&Wanted) -> tantivy::Result<Finder>,
    ) -> tantivy::Result<Finder> {
        let mut each = |sources: &[Source]| {
            sources.iter().map(|source| source.finder(segment, open)).collect::<tantivy::Result<Vec<_>>>()
        };
        Ok(match self {
            Self::Words(wanted) => {
                let words = open(wanted)?;
                match wanted {
                    Wanted::These(terms) if terms.len() <= 1 => words,
                    _ => Finder::parts(Needs::All, vec![words], |mut found| {
                        let mut found = found.pop().unwrap_or_default();
                        found.dedup();
                        found
                    }),
                }
            }
            Self::Ordered(sources) => {
                Finder::parts(Needs::All, each(sources)?, |found| in_order(&found, false))
            }
            Self::Adjacent(sources) => {
                Finder::parts(Needs::All, each(sources)?, |found| in_order(&found, true))
            }
            Self::Unordered(sources) => {
                Finder::parts(Needs::All, each(sources)?, |found| in_any_order(&found))
            }
            Self::Any(sources) => Finder::parts(Needs::Any, each(sources)?, smallest),
            Self::Repeated(source, times) => {
                let times = *times;
                Finder::parts(Needs::All, vec![source.finder(segment, open)?], move |found| {
                    let run = |run: &[Stretch]| {
                        let width = run.iter().map(|one| one.width).sum();
                        let whole = Stretch::around(run[0].start, run[times - 1].end, width);
                        Stretch { width, ..whole }
                    };
                    found[0].windows(times).map(run).collect()
                })
            }
            Self::After(source, places) => {
                let places = *places;
                Finder::parts(Needs::All, vec![source.finder(segment, open)?], move |mut found| {
                    let found = found.pop().unwrap_or_default();
                    let more = |one: Stretch| Stretch {
                        loose: one.loose,
                        ..Stretch::new(one.start.saturating_sub(places), one.end)
                    };
                    found.into_iter().map(more).collect()
                })
            }
            Self::Joined(source, joined) => {
                let Joined { lead, tokens, .. } = *joined;
                Finder::parts(Needs::All, vec![source.finder(segment, open)?], move |mut found| {
                    let found = found.pop().unwrap_or_default().into_iter();
                    let starts = found.filter_map(|one| one.start.checked_sub(lead));
                    starts.map(|start| Stretch::new(start, start + tokens)).collect()
                })
            }
            Self::Close(source, gaps) => {
                let gaps = *gaps;
                Finder::parts(Needs::All, vec![source.finder(segment, open)?], move |mut found| {
                    let mut found = found.pop().unwrap_or_default();
                    found.retain(|one| one.loose <= gaps);
                    found.iter_mut().for_each(Stretch::count_in_full);
                    found
                })
            }
            Self::Checked(source, script) => {
                let inner = Box::new(source.finder(segment, open)?);
                Finder::Checked(inner, Box::new(segment.map_or_else(|| script.apart(), |it| script.on(it))))
            }
            Self::Filtered { source, relation, wanted, other } => {
                let (relation, wanted) = (*relation, *wanted);
                let needs = if wanted { Needs::All } else { Needs::First };
                let parts = vec![source.finder(segment, open)?, other.finder(segment, open)?];
                Finder::parts(needs, parts, move |mut found| {
                    let others = found.pop().unwrap_or_default();
                    let mut found = found.pop().unwrap_or_default();
                    found.retain(|one| related(relation, one, &others) == wanted);
                    found.iter_mut().for_each(Stretch::count_in_full);
                    found
                })
            }
        })
    }
}

/// Refuses to look for so many ways to fulfil a rule, each made of so many
/// sources.
fn few(ways: usize, size: usize) -> Result<()> {
    match ways.saturating_mul(size) {
        ..=MAX_CLAUSES => Ok(()),
        _ if ways == 1 => Ok(()),
        _ => Err(failed_to_create("there are too many ways to fulfil an [intervals] rule")),
    }
}

/// Every choice of one way for each source.
fn product(sources: &[Source], make: impl Fn(Vec<Source>) -> Source) -> Result<Vec<Source>> {
    let each = sources.iter().map(Source::ways).collect::<Result<Vec<_>>>()?;
    let ways = each.iter().fold(1, |ways: usize, one| ways.saturating_mul(one.len()));
    few(ways, sources.iter().map(Source::size).sum())?;
    let mut choices = vec![Vec::with_capacity(sources.len())];
    for one in each {
        if let [only] = &one[..] {
            choices.iter_mut().for_each(|choice: &mut Vec<Source>| choice.push(only.clone()));
            continue;
        }
        let with = |choice: &Vec<Source>, source: &Source| choice.iter().chain([source]).cloned().collect();
        choices = choices.iter().flat_map(|choice| one.iter().map(|source| with(choice, source))).collect();
    }
    Ok(choices.into_iter().map(make).collect())
}

/// One of each, one after the other.
fn in_order(parts: &[Vec<Stretch>], adjacent: bool) -> Vec<Stretch> {
    let mut out: Vec<Stretch> = Vec::new();
    let mut next = vec![0; parts.len()];
    'starts: for first in &parts[0] {
        let mut end = first.end;
        let mut filled = first.width;
        for n in 1..parts.len() {
            while parts[n].get(next[n]).is_some_and(|one| one.start < end) {
                next[n] += 1;
            }
            match parts[n].get(next[n]) {
                None => break 'starts,
                Some(one) if adjacent && one.start != end => continue 'starts,
                Some(one) => {
                    end = one.end;
                    filled += one.width;
                }
            }
        }
        let whole = Stretch::around(first.start, end, filled);
        match out.last_mut() {
            // Starting later it ends in the same place.
            Some(last) if last.end == end => *last = whole,
            _ => out.push(whole),
        }
    }
    out
}

/// One of each, wherever they are.
fn in_any_order(parts: &[Vec<Stretch>]) -> Vec<Stretch> {
    let mut out: Vec<Stretch> = Vec::new();
    let mut next = vec![0; parts.len()];
    let at = |next: &[usize], n: usize| parts[n][next[n]];
    let entry = |one: Stretch, n: usize| Reverse((one.start, Reverse(one.end), n));
    let mut ahead: BinaryHeap<_> = (0..parts.len()).map(|n| entry(parts[n][0], n)).collect();
    let mut end = parts.iter().map(|part| part[0].end).max().unwrap_or(0);
    let mut filled: i32 = parts.iter().map(|part| part[0].width).sum();
    while let Some(Reverse((start, _, n))) = ahead.pop() {
        let whole = Stretch::around(start, end, filled);
        match out.last_mut() {
            Some(last) if last.end == end => *last = whole,
            // One word was two of the parts, and only one of them went on.
            Some(last) if last.start == start => {}
            _ => out.push(whole),
        }
        // Going on, the one that starts first is replaced by the next one.
        filled -= at(&next, n).width;
        next[n] += 1;
        let Some(one) = parts[n].get(next[n]) else { break };
        filled += one.width;
        end = end.max(one.end);
        ahead.push(entry(*one, n));
    }
    out
}

/// Those that contain no other.
fn smallest(found: Vec<Vec<Stretch>>) -> Vec<Stretch> {
    let mut all: Vec<Stretch> = found.into_iter().flatten().collect();
    all.sort_by_key(|one| (one.end, Reverse(one.start)));
    let mut out: Vec<Stretch> = Vec::with_capacity(all.len());
    for one in all {
        if out.last().is_none_or(|last| one.start > last.start) {
            out.push(one);
        }
    }
    out
}

/// Whether one of `others` is where `relation` says. They are in order, and
/// none contains another.
fn related(relation: Relation, one: &Stretch, others: &[Stretch]) -> bool {
    let from = |start| others.partition_point(|other| other.start < start);
    match relation {
        Relation::Containing => others.get(from(one.start)).is_some_and(|other| other.end <= one.end),
        Relation::Meeting => {
            let first = others.partition_point(|other| other.start < one.start && other.end < one.end);
            others.get(first).is_some_and(|other| other.start < one.end)
        }
        Relation::Within => {
            let first = others.partition_point(|other| other.end < one.end);
            others.get(first).is_some_and(|other| other.start <= one.start)
        }
        Relation::Overlapping => {
            let first = others.partition_point(|other| other.end <= one.start);
            others.get(first).is_some_and(|other| other.start < one.end)
        }
        // To Lucene the first word of a text is even before itself.
        Relation::Before => others.last().is_some_and(|other| one.end <= other.start.max(1)),
        Relation::After => others.first().is_some_and(|other| other.end <= one.start),
    }
}

#[derive(Debug, Clone)]
pub(super) struct Intervals {
    source: Source,
    /// Where to score the stretches like a word of this field.
    field: Option<Field>,
}

impl Intervals {
    /// The words it is about, and with `all` those that others are only
    /// compared with as well.
    pub fn each_word(&self, all: bool, visit: &mut dyn FnMut(&Wanted)) {
        self.source.each_word(all, visit);
    }

    /// How many words after a stretch may still belong to it.
    pub fn beyond(&self) -> u32 {
        self.source.beyond()
    }

    /// Whether it stands for a phrase that can be written in several ways.
    pub fn is_phrase(&self) -> bool {
        self.field.is_some()
    }

    /// Where it is, given where each of its words stands.
    pub fn stretches(
        &self,
        places: &mut dyn FnMut(&Wanted) -> Vec<Stretch>,
    ) -> tantivy::Result<Vec<Stretch>> {
        Ok(self.source.finder(None, &mut |words| Ok(Finder::Here(places(words))))?.stretches(0))
    }
}

impl Shape for Intervals {
    fn text(&self, schema: &Schema) -> String {
        let field = self.source.field().map_or("", |field| schema.get_field_name(field));
        format!("{field}:{}", self.source.text())
    }

    fn field(&self) -> Option<Field> {
        self.field
    }

    fn is_open(&self) -> bool {
        // Stops at the first pattern.
        self.source
            .clone()
            .each_mut(&mut |words| if words.is_open() { Err(no_match(0)) } else { Ok(()) })
            .is_err()
    }

    fn resolve(&self, segments: &Segments<'_>) -> tantivy::Result<Self> {
        let mut source = self.source.clone();
        let mut all = 0;
        source.each_mut(&mut |words| {
            *words = words.resolve(segments)?;
            all += words.terms().len();
            match all {
                ..=MAX_CLAUSES => Ok(()),
                _ => Err(TantivyError::InvalidArgument(format!(
                    "the patterns of a query stand for too many words, more than {MAX_CLAUSES}"
                ))),
            }
        })?;
        Ok(Self { source, field: self.field })
    }

    fn terms(&self) -> Vec<Term> {
        let mut terms = BTreeSet::new();
        let mut add = |words: &mut Wanted| {
            terms.extend(words.terms().iter().cloned());
            Ok(())
        };
        self.source.clone().each_mut(&mut add).expect("adding a word cannot fail");
        terms.into_iter().collect()
    }

    fn typed<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.source.typed(visitor);
    }

    fn similarity(&self, segments: &Segments<'_>) -> tantivy::Result<Option<Similarity>> {
        let Some(field) = self.field else { return Ok(None) };
        let mut places = Vec::new();
        self.each_word(true, &mut |words| {
            if !places.contains(words) {
                places.push(words.clone());
            }
        });
        worth(segments, field, &places.iter().collect::<Vec<_>>())
    }

    fn open(&self, segment: &SegmentReader) -> tantivy::Result<Box<dyn Pattern>> {
        let mut open = |words: &Wanted| Ok(Finder::Words(Words::open(segment, words, Detail::Places)?));
        let finder = self.source.finder(Some(segment), &mut open)?;
        if self.field.is_some() {
            return Ok(Found::boxed(finder, |_| 1.0));
        }
        let least = self.source.least();
        let weigh = move |one: &Stretch| 1.0 / (one.length() - least + 1).max(1) as Score;
        Ok(Found::boxed(finder, weigh))
    }
}

/// The names of the rules, as errors list them.
const RULES: &str = "match, any_of, all_of, prefix, wildcard, regexp, range";

fn malformed(why: String) -> ruskdb_common::Error {
    Problem::bad("x_content_parse_exception", why).into()
}

/// The options of a rule, all of which are known.
fn rule<'a>(kind: &'a str, body: &'a Value, known: &[&str]) -> Result<Options<'a>> {
    let Value::Object(map) = body else {
        return Err(malformed(format!(
            "[{kind}] Expected START_OBJECT but was: {}",
            super::options::token(body)
        )));
    };
    match map.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(malformed(format!("[{kind}] unknown field [{key}]"))),
        None => Ok(Options::of(kind, map)),
    }
}

fn required(options: &Options<'_>, key: &str) -> Result<String> {
    options.text(key)?.ok_or_else(|| illegal(format!("Required [{key}]")))
}

impl Building<'_> {
    pub(super) fn intervals(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, body) = one_field("intervals", body)?;
        let Value::Object(map) = body else {
            return Err(unreadable("Expected [START_OBJECT] in [intervals] query"));
        };
        let mut rules = map.iter().filter(|(key, _)| !matches!(key.as_str(), "boost" | "_name"));
        let (kind, rule) = match (rules.next(), rules.next()) {
            (Some(only), None) => only,
            (None, _) => return Err(unreadable("Missing intervals from interval query definition")),
            (Some((first, _)), Some((second, _))) => {
                return Err(unreadable(format!(
                    "Only one interval rule can be specified, found [{first}] and [{second}]"
                )));
            }
        };
        let source = self.source(name, kind, rule)?;
        let query = self.lenient_field(name, || match source {
            Some(source) => self.placed_somewhere(source),
            None => Ok(Box::new(EmptyQuery)),
        })?;
        self.finish(&Options::of("intervals", map), query)
    }

    fn placed_somewhere(&self, source: Source) -> Result<Box<dyn Query>> {
        let is_whole = |field| !self.index.has_positions(field);
        let source = source.without_neighbours(&is_whole);
        if let Some(field) = source.unplaced(&is_whole) {
            let name = self.index.mapper.schema().get_field_name(field);
            return Err(not_yet(format!(
                "[intervals] that go by the places of the values of [{name}], which are indexed whole,"
            )));
        }
        let mut fields = BTreeSet::new();
        source.each_word(false, &mut |words| fields.extend(words.field()));
        let narrowed_to = match (source.side_by_side(), fields.pop_first()) {
            ((size, false), Some(field)) if fields.is_empty() => {
                Some(WithShingles { field, size: size as usize })
            }
            _ => None,
        };
        let found = PositionalQuery::boxed(Intervals { source, field: None }, self.splits());
        Ok(match narrowed_to {
            Some(having) => narrowed(found, Box::new(having)),
            None => found,
        })
    }

    /// A phrase some of whose words can be written as several, scored like
    /// one word.
    pub(super) fn any_spelling(&self, field: Field, typed: Vec<Typed>) -> Result<Box<dyn Query>> {
        let start = typed.first().map_or(0, |first| first.at);
        let sources = self.in_places(typed, start)?;
        let shape = Intervals { source: Source::adjacent(sources)?, field: Some(field) };
        Ok(PositionalQuery::boxed(shape, self.splits()))
    }

    /// The field that a rule is about, or none if it is not mapped.
    fn field_of(&self, name: &str, options: &Options<'_>) -> Result<Option<(String, Field)>> {
        let name = options.text("use_field")?.unwrap_or_else(|| name.to_string());
        if self.index.is_constant(&name) {
            return Err(failed_to_create(format!(
                "Can only use interval queries on text fields - not on [{name}] which is of type [{}]",
                self.type_name(&name)
            )));
        }
        let (field, field_type) = match self.index.field(&name) {
            Err(ruskdb_common::Error::Problem(problem)) if problem.kind == super::UNMAPPED => {
                return Ok(None);
            }
            field => field?,
        };
        if field_type != FieldType::Text {
            let holder = self.index.mapped(&name).map_or(&name, |field| &field.name);
            return Err(failed_to_create(format!(
                "Can only use interval queries on text fields - not on [{holder}] which is of type [{}]",
                self.type_name(&name)
            )));
        }
        self.no_part(&name, "intervals")?;
        if self.index.refuses_positions(&name, field) {
            let why = format!("Cannot create intervals over field [{name}] with no positions indexed");
            return Err(failed_to_create(why));
        }
        Ok(Some((name, field)))
    }

    /// A rule. `None` if it is about a field that is not mapped.
    fn source(&self, name: &str, kind: &str, body: &Value) -> Result<Option<Source>> {
        self.deeper(|| match kind {
            "match" => {
                let known = ["query", "max_gaps", "ordered", "analyzer", "filter", "use_field"];
                let options = rule(kind, body, &known)?;
                let text = required(&options, "query")?;
                let gaps = options.whole("max_gaps")?.unwrap_or(-1);
                let ordered = options.flag("ordered", false)?;
                let analyzer = self.named_analyzer(&options)?;
                let found = match self.field_of(name, &options)? {
                    Some((name, field)) => {
                        let sources = self.of_text(&name, field, &text, analyzer.as_ref())?;
                        Some(self.combined(sources, gaps, ordered)?)
                    }
                    None => None,
                };
                self.filtered(name, &options, found)
            }
            "all_of" => {
                let known = ["intervals", "max_gaps", "ordered", "mode", "filter"];
                let options = rule(kind, body, &known)?;
                if options.has("mode") {
                    return Err(not_yet("[mode] of [all_of]"));
                }
                let gaps = options.whole("max_gaps")?.unwrap_or(-1);
                let ordered = options.flag("ordered", false)?;
                let sources = self.sources(name, &options)?;
                let found = self.combined(sources, gaps, ordered)?;
                self.filtered(name, &options, Some(found))
            }
            "any_of" => {
                let options = rule(kind, body, &["intervals", "filter"])?;
                let found = Source::any(self.sources(name, &options)?);
                self.filtered(name, &options, Some(found))
            }
            "prefix" | "wildcard" | "regexp" | "fuzzy" | "range" => self.words_like(name, kind, body),
            _ => Err(unreadable(format!("Unknown interval type [{kind}], expecting one of [{RULES}]"))),
        })
    }

    fn sources(&self, name: &str, options: &Options<'_>) -> Result<Vec<Source>> {
        let rules = match options.get("intervals") {
            None => return Err(illegal("Required [intervals]")),
            Some(Value::Array(rules)) => &rules[..],
            Some(one) => std::slice::from_ref(one),
        };
        let one = |body: &Value| {
            let map = body.as_object().filter(|map| map.len() == 1);
            let (kind, body) = map.and_then(|map| map.iter().next()).ok_or_else(|| {
                malformed(format!("[{}] failed to parse field [intervals]", options.clause))
            })?;
            Ok(self.source(name, kind, body)?.unwrap_or_else(Source::nothing))
        };
        rules.iter().map(one).collect()
    }

    fn combined(&self, mut sources: Vec<Source>, gaps: i32, ordered: bool) -> Result<Source> {
        if sources.len() <= 1 {
            return Ok(sources.pop().unwrap_or_else(Source::nothing));
        }
        match (ordered, gaps) {
            (true, 0) => Source::adjacent(sources),
            (true, -1) => Ok(Source::ordered(sources)),
            (false, -1) => Ok(Source::unordered(sources)),
            (true, _) => Source::ordered(sources).close(gaps),
            (false, _) => Source::unordered(sources).close(gaps),
        }
    }

    /// The words of a text, one source for each place.
    fn of_text(
        &self,
        name: &str,
        field: Field,
        text: &str,
        analyzer: Option<&Analyzer>,
    ) -> Result<Vec<Source>> {
        let steps = self.typed(name, field, self.pieces_of(name, text, analyzer)?, None, false)?;
        let indexed = self.index.shingles(name);
        let typed = match analyzer.filter(|_| !self.index.is_old()) {
            Some(analyzer) => Made::of(analyzer.expansion()),
            None => self.index.searched_shingles(name),
        };
        let single = |made: Option<Made>| made.is_none_or(|made| made.words);
        if (typed.is_none() && single(indexed)) || !steps.iter().all(Typed::is_one_word) {
            return self.in_places(steps, 0);
        }
        let runs: Vec<Run> = match (typed, indexed) {
            // An analyzer may leave several words as one.
            (None, Some(made)) => steps.iter().map(|step| Start::of_step(field, step, made).into()).collect(),
            (typed, indexed) => {
                let end = self.end_of(name, text, analyzer, &steps);
                runs(&steps, end, typed.unwrap_or(Made::WORDS), indexed.unwrap_or(Made::WORDS))
            }
        };
        let (mut out, mut expected) = (Vec::with_capacity(runs.len()), 0);
        for run in runs {
            let gap = run.at.saturating_sub(expected) as u32;
            expected = run.at + run.tokens.first().unwrap_or(&1);
            out.push(Source::run(run)?.after(gap));
        }
        Ok(out)
    }

    /// The same from the place `expected` on.
    fn in_places(&self, typed: Vec<Typed>, mut expected: usize) -> Result<Vec<Source>> {
        let mut out = Vec::with_capacity(typed.len());
        for step in typed {
            let source = Source::any_way(step.ways)?;
            // Several words in one place are looked up together.
            out.push(source.after(step.at.saturating_sub(expected) as u32));
            expected = step.at + step.length;
        }
        Ok(out)
    }

    /// The words of the field that a pattern stands for.
    fn words_like(&self, name: &str, kind: &str, body: &Value) -> Result<Option<Source>> {
        let own: &[&str] = match kind {
            "prefix" => &["prefix"],
            "wildcard" | "regexp" => &["pattern"],
            "fuzzy" => &["term", "prefix_length", "transpositions", "fuzziness"],
            _ => &["gte", "gt", "lte", "lt"],
        };
        let options = rule(kind, body, &[own, &["analyzer", "use_field"]].concat())?;
        let analyzer = self.named_analyzer(&options)?;
        let text = if kind == "range" { String::new() } else { required(&options, own[0])? };
        let ends = if kind == "range" { Some(ends(&options)?) } else { None };
        let fuzziness = Fuzziness::parse(options.get("fuzziness").or(Some(&Value::from("AUTO"))))?;
        let Some((name, field)) = self.field_of(name, &options)? else { return Ok(None) };
        let folded = |text: String| match &analyzer {
            Some(analyzer) => Ok(Analyzer::fold(analyzer, &text)),
            None => self.as_indexed(&name, text),
        };
        let beginnings = self.index.beginnings(&name);
        let text = if kind == "prefix" { folded(text)? } else { text };
        match self.index.shingles(&name) {
            Some(made) if kind == "prefix" && (!made.words || text.contains(' ')) => {
                return self.begun_run(field, made, &text).map(Some);
            }
            Some(_) if kind != "prefix" => self.whole_words(&name, kind, &text)?,
            _ => {}
        }
        let matcher = match kind {
            "prefix" => self.compile(states_of(&text), |effort| prefix(&text, false, effort))?,
            "wildcard" => {
                let text = match &analyzer {
                    Some(_) => folded(text)?,
                    None => outside_of_operators(&text, |part| self.as_indexed(&name, part))?,
                };
                self.compile(DEFAULT_STATES, |effort| wildcard(&text, false, effort))?
            }
            "regexp" => self.expression(&text, Flags::ALL, false, DEFAULT_STATES)?,
            "fuzzy" => {
                let text = folded(text)?;
                let (same, _, swaps) = reach_options(&options.called("fuzzy"))?;
                let reach = Reach { edits: fuzziness.edits(&text), same, swaps, ..Reach::edits(0) };
                if beginnings.is_none() {
                    let near = Near { term: Term::from_field_text(field, &text), reach };
                    return Ok(Some(Source::Words(Wanted::Near(near))));
                }
                self.near_matcher(&text, reach)?
            }
            _ => {
                let (lower, upper) = ends.expect("read above");
                let fold = |bound: Bound<String>| {
                    Ok::<_, ruskdb_common::Error>(match bound {
                        Bound::Included(text) => Bound::Included(folded(text)?),
                        Bound::Excluded(text) => Bound::Excluded(folded(text)?),
                        Bound::Unbounded => Bound::Unbounded,
                    })
                };
                let (lower, upper) = (fold(lower)?, fold(upper)?);
                if beginnings.is_none() {
                    return Ok(Some(Source::Words(Wanted::Between { field, lower, upper, most: MAX_WORDS })));
                }
                let ends = (lower.as_ref().map(String::as_str), upper.as_ref().map(String::as_str));
                self.compile(DEFAULT_STATES, |effort| between(ends.0, ends.1, effort))?
            }
        };
        if let Some(beginnings) = beginnings {
            let matcher = Arc::new(beginnings.among(matcher));
            return Ok(Some(Source::Words(Wanted::Every { field, matcher, typed: Vec::new() })));
        }
        Ok(Some(Source::Words(Wanted::Like {
            field,
            matcher: Arc::new(matcher),
            most: MAX_WORDS,
            too_many: TooMany::Refuse,
        })))
    }

    /// The shingles that begin with `text`, which has several words.
    fn begun_run(&self, field: Field, made: Made, text: &str) -> Result<Source> {
        let words: Vec<&str> = text.split(' ').take(made.sizes.max + 1).collect();
        let Some((last, others)) = words.split_last().filter(|_| words.len() <= made.sizes.max) else {
            return Ok(Source::nothing());
        };
        let word = |word: &&str| Wanted::These(vec![Term::from_field_text(field, word)]);
        let mut words: Way = others.iter().map(word).enumerate().collect();
        words.push((words.len(), self.beginning_of(field, &[last], MAX_WORDS)?));
        let size = if made.has(words.len()) { words.len() } else { made.sizes.min };
        let joined = Joined { lead: 0, tokens: 1, fewest: 1, beyond: size as u32 - 1 };
        Ok(Source::Joined(Box::new(Source::spelled(words)?), joined))
    }

    /// What is left of `source` after the filter of its rule.
    fn filtered(&self, name: &str, options: &Options<'_>, source: Option<Source>) -> Result<Option<Source>> {
        let Some(filter) = options.get("filter") else { return Ok(source) };
        let only = |map: &Value| match map.as_object().map(Map::iter) {
            Some(mut entries) if entries.len() == 1 => entries.next().map(|(k, v)| (k.clone(), v.clone())),
            _ => None,
        };
        let broken = || malformed(format!("[{}] failed to parse field [filter]", options.clause));
        let (kind, body) = only(filter).ok_or_else(broken)?;
        if kind == "script" {
            if !body.is_object() {
                let cause = format!("[script] Expected START_OBJECT but was: {}", token(&body));
                let cause = Problem::bad("x_content_parse_exception", cause);
                let reason = format!("[{}] failed to parse field [filter]", options.clause);
                return Err(Problem::bad("x_content_parse_exception", reason).because(cause).into());
            }
            let script = self.compiled(Asked::read(&body)?, Context::Interval)?;
            return source.map(|source| source.checked(&script)).transpose();
        }
        let (rule, body) = only(&body).ok_or_else(broken)?;
        let other = self.source(name, &rule, &body)?.unwrap_or_else(Source::nothing);
        let (relation, wanted) = match kind.as_str() {
            "containing" => (Relation::Containing, true),
            "contained_by" => (Relation::Within, true),
            "not_containing" => (Relation::Meeting, false),
            "not_contained_by" => (Relation::Within, false),
            "overlapping" => (Relation::Overlapping, true),
            "not_overlapping" => (Relation::Overlapping, false),
            "before" => (Relation::Before, true),
            "after" => (Relation::After, true),
            _ => return Err(failed_to_create(format!("Unknown filter type [{kind}]"))),
        };
        source.map(|source| source.filtered(relation, wanted, other)).transpose()
    }
}

/// The ends of a `range` rule, both of which have to be there.
fn ends(options: &Options<'_>) -> Result<(Bound<String>, Bound<String>)> {
    let end = |with: &str, without: &str| -> Result<Bound<String>> {
        match (options.text(with)?, options.text(without)?) {
            (Some(text), None) => Ok(Bound::Included(text)),
            (None, Some(text)) => Ok(Bound::Excluded(text)),
            (given, _) => {
                let how = if given.is_some() { "but not both" } else { "one of them must be provided" };
                let cause = Problem::bad(
                    "illegal_argument_exception",
                    format!("Either [{with}] or [{without}], {how}"),
                );
                let why = "Failed to build [range] after last required field arrived";
                Err(Problem::bad("x_content_parse_exception", why).because(cause).into())
            }
        }
    };
    Ok((end("gte", "gt")?, end("lte", "lt")?))
}
