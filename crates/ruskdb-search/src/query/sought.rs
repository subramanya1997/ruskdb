//! What a query looks for in one field, so that it can be found again in
//! the words of a document: the places that highlighting marks.
//!
//! This reads the built query, not the request, so whatever a clause may be
//! written as, the same words are found as in a search. A query of a type
//! that is not known here has the words that it says it has.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ruskdb_common::{Kind, Problem, Result};
use ruskdb_split::MappedField;
use tantivy::Term;
use tantivy::query::{
    AllQuery, BooleanQuery, EmptyQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{Field, Type};

use super::Span;
use super::automaton::Matcher;
use super::compound::DemotingQuery;
use super::constant::ConstantQuery;
use super::intervals::Intervals;
use super::kinds::ColumnPattern;
use super::pattern::PatternQuery;
use super::phrases::{Loose, Phrase, each_exact, few_repeats};
use super::positions::{PositionalQuery, Wanted};
use super::same_word::SameWordQuery;
use super::scripts::ScriptScoreQuery;
use super::shingles::{ShingledPhrase, ShingledQuery, ShingledWord};
use super::similarity::FieldQuery;
use super::stretches::Stretch;
use super::telling::{BegunQuery, BestOf, Boosted, Named};
use crate::fuzzy::{Blended, ScoredFuzzyQuery, edit_distance};
use crate::leaf::err;
use crate::phrase::PrunedPhraseQuery;
use crate::term::CachedTermQuery;

/// A match in a text, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Mark {
    pub start: usize,
    pub end: usize,
    /// What it is a match of.
    pub key: u32,
}

/// Matches in the order of the text.
#[derive(Debug, Default)]
pub(crate) struct Marks {
    pub list: Vec<Mark>,
    /// How much more or less than others a match counts, by its key.
    pub weights: Vec<f32>,
    /// Where phrases are, if every word counts as itself.
    pub phrases: Vec<Together>,
}

/// Words that were found as a phrase.
#[derive(Debug)]
pub(crate) struct Together {
    /// Every word that is one of the phrase, wherever it is, in order.
    pub words: Vec<u32>,
    /// The first and the last position of each time that the phrase occurs,
    /// in order.
    pub stretches: Vec<(u32, u32)>,
}

/// A run of words that is a match, with the parts of it that were asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Run {
    pub start: usize,
    pub end: usize,
    pub parts: Vec<(usize, usize)>,
    /// Which of the things that are looked for it is.
    pub number: u32,
    pub weight: f32,
}

/// How much work may go into something, shared by all its parts. A unit is
/// about a comparison of two words.
#[derive(Debug)]
pub(crate) struct Budget(AtomicU64);

impl Budget {
    pub fn new(units: u64) -> Self {
        Self(AtomicU64::new(units))
    }

    pub fn charge(&self, units: u64) -> Result<()> {
        let less = |left: u64| left.checked_sub(units);
        match self.0.fetch_update(Ordering::Relaxed, Ordering::Relaxed, less) {
            Ok(_) => Ok(()),
            Err(_) => {
                let reason = "there is too much to highlight: ask for fewer hits or fields, or limit the \
                              part of each text that is looked at with [max_analyzed_offset]";
                Err(Problem::bad("illegal_argument_exception", reason).into())
            }
        }
    }
}

/// The clauses to go by.
#[derive(Clone, Copy)]
pub(crate) enum On<'a> {
    Field(&'a MappedField),
    /// Those on any of these fields of text.
    Any(&'a HashSet<Field>),
}

/// What counts as a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    /// What the query asks for: a phrase is one match, and clauses that have
    /// to go together only count if they do in the document.
    Whole,
    /// Every word, where it stands as asked. What a pattern finds counts as
    /// one thing.
    Parts,
    /// The same, but every word counts as itself.
    Words,
}

/// What need not be found out about the documents that are looked at.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Granted {
    /// They match the query.
    pub matches: bool,
    /// No clause excludes one of them.
    pub is_included: bool,
}

/// Says of a query whether the document matches it.
pub(crate) type Holds<'a> = dyn FnMut(&Arc<dyn Query>) -> Result<bool> + 'a;

enum Test {
    /// The word with this number.
    Is(u32),
    AnyOf(HashSet<u32>),
    Like(Arc<Matcher>),
    Near(ScoredFuzzyQuery),
    Between(Bound<String>, Bound<String>),
}

enum Looks {
    Word(Test),
    /// Words and how far into the phrase they stand.
    Phrase(Vec<(i64, Test)>, i64),
    Intervals(Intervals),
}

struct Leaf {
    /// Which one it is of all.
    number: u32,
    looks: Looks,
}

enum Node {
    /// Matches every document, or nothing that is worth finding out.
    Always,
    Never,
    Leaf(Leaf),
    /// Only on other fields.
    Elsewhere(Arc<dyn Query>),
    Several(Several),
}

/// Clauses that go together.
#[derive(Default)]
struct Several {
    all: Vec<Node>,
    any: Vec<Node>,
    /// How many of `any` there have to be.
    least: usize,
    /// These are asked of the document.
    also: Vec<Arc<dyn Query>>,
    or: Vec<Arc<dyn Query>>,
    not: Vec<Arc<dyn Query>>,
    /// Whether the document is known to match.
    known: bool,
}

/// Every word that is looked for as it is, with its number.
#[derive(Default)]
struct Numbers {
    list: Vec<String>,
    /// Only once they are many.
    table: HashMap<String, u32>,
}

/// So many are gone through one by one.
const FEW: usize = 8;

impl Numbers {
    fn get(&self, word: &str) -> Option<u32> {
        match self.table.is_empty() {
            true => self.list.iter().position(|known| known == word).map(|n| n as u32),
            false => self.table.get(word).copied(),
        }
    }

    fn number(&mut self, word: &str) -> u32 {
        if let Some(number) = self.get(word) {
            return number;
        }
        let number = self.list.len() as u32;
        self.list.push(word.to_string());
        if self.list.len() > FEW {
            if self.table.is_empty() {
                self.table = self.list.iter().cloned().zip(0..).collect();
            }
            self.table.insert(word.to_string(), number);
        }
        number
    }
}

/// What a query looks for in a field.
pub(crate) struct Sought {
    numbers: Numbers,
    root: Node,
    /// What matches of each word and of each leaf count.
    word_weights: Vec<f32>,
    leaf_weights: Vec<f32>,
    /// How many tests every word of a document has to go through.
    tests: usize,
    how: How,
}

impl Sought {
    /// `None` if there is nothing to find.
    pub fn new(
        query: &dyn Query,
        on: On<'_>,
        how: How,
        granted: Granted,
        budget: &Budget,
    ) -> Result<Option<Self>> {
        let mut making = Making {
            clauses: 0,
            on,
            how,
            filters: false,
            is_included: granted.is_included,
            numbers: Numbers::default(),
            word_weights: Vec::new(),
            leaf_weights: Vec::new(),
            tests: 1,
        };
        let root = making.node(query, None, 1.0, granted.matches);
        let Making { numbers, word_weights, leaf_weights, tests, clauses, .. } = making;
        budget.charge(clauses)?;
        let any =
            !leaf_weights.is_empty() && !matches!(root, Node::Always | Node::Never | Node::Elsewhere(_));
        Ok(any.then_some(Self { numbers, root, word_weights, leaf_weights, tests, how }))
    }

    /// The matches in the words of a field, which are in order.
    pub fn find<'a>(
        &'a self,
        words: &'a [Span],
        budget: &'a Budget,
        holds: &'a mut Holds<'a>,
    ) -> Result<Marks> {
        budget.charge(self.tests as u64 * words.len() as u64)?;
        let mut finding = self.finding(words, budget, holds);
        match self.how {
            How::Whole => drop(finding.look(&self.root, false)?),
            How::Parts | How::Words => finding.look_everywhere(&self.root)?,
        }
        let Finding { mut marks, weights, phrases, .. } = finding;
        marks.sort_unstable();
        // What several clauses find counts for each of them.
        if self.how != How::Whole {
            marks.dedup();
        }
        Ok(Marks { list: marks, weights, phrases })
    }

    /// The longest runs of words that match, none of which overlap. Words
    /// that nobody asked for do not come between those that somebody did.
    pub fn runs(&self, words: &[Span], budget: &Budget) -> Result<Vec<Run>> {
        budget.charge(self.tests as u64 * words.len() as u64)?;
        let nobody = &mut |_: &Arc<dyn Query>| Ok(false);
        let finding = self.finding(words, budget, nobody);
        let mut leaves = Vec::new();
        self.root.leaves(&mut leaves);
        let mut phrases: Vec<(u32, i64, Vec<Vec<u32>>)> = Vec::new();
        for leaf in leaves {
            match &leaf.looks {
                Looks::Word(test) => phrases.push((leaf.number, 0, vec![finding.places(test)])),
                Looks::Phrase(each, slop) => {
                    let places = each.iter().map(|(_, test)| finding.places(test)).collect();
                    phrases.push((leaf.number, *slop, places));
                }
                Looks::Intervals(_) => {}
            }
        }
        // All words that are asked for, by where they stand.
        let mut asked: Vec<u32> = phrases.iter().flat_map(|(.., places)| places).flatten().copied().collect();
        budget.charge(asked.len() as u64)?;
        asked.sort_unstable();
        asked.dedup();
        let same_place = |a: &u32, b: &u32| words[*a as usize].position == words[*b as usize].position;
        let steps: Vec<&[u32]> = asked.chunk_by(same_place).collect();
        let position = |step: usize| words[steps[step][0] as usize].position as i64;
        let mut best: Vec<Option<(u32, Vec<u32>)>> = vec![None; steps.len()];
        for (number, slop, places) in &phrases {
            for first in &places[0] {
                let start = steps.partition_point(|step| step[step.len() - 1] < *first);
                let mut run = vec![*first];
                for (n, places) in places.iter().enumerate().skip(1) {
                    let here = steps
                        .get(start + n)
                        .filter(|_| (position(start + n) - position(start + n - 1) - 1).abs() <= *slop);
                    let word = here.and_then(|step| step.iter().find(|n| places.binary_search(n).is_ok()));
                    let Some(word) = word else { break };
                    run.push(*word);
                }
                let longer = best[start].as_ref().is_none_or(|(_, best)| best.len() < run.len());
                if run.len() == places.len() && longer {
                    best[start] = Some((*number, run));
                }
            }
        }
        let mut runs: Vec<Run> = Vec::new();
        let mut step = 0;
        while step < best.len() {
            let Some((number, run)) = best[step].take() else {
                step += 1;
                continue;
            };
            step += run.len();
            let each: Vec<&Span> = run.iter().map(|n| &words[*n as usize]).collect();
            let start = each[0].range.start;
            if runs.last().is_some_and(|last| start < last.end) {
                continue;
            }
            let mut parts: Vec<(usize, usize)> = Vec::new();
            let mut previous = None;
            for word in &each {
                match parts.last_mut() {
                    Some(part) if previous == word.position.checked_sub(1) => part.1 = word.range.end,
                    _ => parts.push((word.range.start, word.range.end)),
                }
                previous = Some(word.position);
            }
            let end = each[each.len() - 1].range.end;
            let weight = self.leaf_weights[number as usize];
            runs.push(Run { start, end, parts, number, weight });
        }
        Ok(runs)
    }

    fn finding<'a>(&'a self, words: &'a [Span], budget: &'a Budget, holds: &'a mut Holds<'a>) -> Finding<'a> {
        let numbered = words.iter().zip(0..);
        let mut exact: Vec<(u32, u32)> =
            numbered.filter_map(|(word, n)| Some((self.numbers.get(&word.text)?, n))).collect();
        exact.sort_unstable();
        let weights = self.word_weights.iter().chain(&self.leaf_weights).copied().collect();
        Finding {
            sought: self,
            words,
            exact,
            budget,
            holds,
            marks: Vec::new(),
            names: HashMap::new(),
            weights,
            phrases: Vec::new(),
        }
    }
}

impl Node {
    /// Whether one of these looks for the same word.
    fn is_among(&self, others: &[Node]) -> bool {
        let word = |node: &Node| match node {
            Node::Leaf(Leaf { looks: Looks::Word(Test::Is(number)), .. }) => Some(*number),
            _ => None,
        };
        word(self).is_some_and(|number| others.iter().any(|other| word(other) == Some(number)))
    }

    fn leaves<'a>(&'a self, out: &mut Vec<&'a Leaf>) {
        match self {
            Self::Leaf(leaf) => out.push(leaf),
            Self::Several(several) => {
                several.all.iter().chain(&several.any).for_each(|node| node.leaves(out));
            }
            _ => {}
        }
    }
}

struct Making<'a> {
    on: On<'a>,
    how: How,
    /// Whether scores do not count here.
    filters: bool,
    is_included: bool,
    numbers: Numbers,
    word_weights: Vec<f32>,
    leaf_weights: Vec<f32>,
    tests: usize,
    /// How many there have been so far.
    clauses: u64,
}

impl Making<'_> {
    /// `named` says that the clause is known to be on the field.
    fn node(&mut self, query: &dyn Query, named: Option<&Named>, weight: f32, known: bool) -> Node {
        self.clauses += 1;
        if let Some(named) = query.downcast_ref::<Named>() {
            if matches!(self.on, On::Field(field) if *field.name != *named.name) {
                return elsewhere(query, known);
            }
            if let Some(words) = &named.words {
                let test = self.test(words);
                return self.leaf(Looks::Word(test), weight);
            }
            return self.node(&*named.inner, Some(named), weight, known);
        }
        if let Some(boosted) = query.downcast_ref::<Boosted>() {
            return self.node(boosted.inner(), named, weight * boosted.boost(), known);
        }
        if let Some(constant) = query.downcast_ref::<ConstantQuery>() {
            // A filter counts nothing for the score, but as a match.
            let score = Some(constant.score()).filter(|score| *score > 0.0).unwrap_or(1.0);
            return self.within(true, |making| making.node(constant.inner(), named, weight * score, known));
        }
        if let Some(inner) = query.downcast_ref::<FieldQuery>() {
            return self.node(inner.inner(), named, weight, known);
        }
        // Shingles are made of words that are marked anyway.
        if let Some(shingled) = query.downcast_ref::<ShingledQuery>() {
            return self.node(shingled.inner(), named, weight, known);
        }
        if let Some(shingled) = query.downcast_ref::<ShingledPhrase>() {
            return self.node(shingled.inner(), named, weight, known);
        }
        if let Some(blended) = query.downcast_ref::<Blended>() {
            return self.node(blended.inner(), named, weight, known);
        }
        if let Some(demoting) = query.downcast_ref::<DemotingQuery>() {
            return self.node(&*demoting.positive, named, weight, known);
        }
        if let Some(scripted) = query.downcast_ref::<ScriptScoreQuery>() {
            return self.node(scripted.inner(), named, weight, known);
        }
        if let Some(query) = query.downcast_ref::<BooleanQuery>() {
            let least = query.get_minimum_number_should_match();
            let clauses = query.clauses().iter().map(|(occur, clause)| (*occur, &**clause)).collect();
            return match self.several(clauses, least, named, weight, known) {
                Some(node) => node,
                None => elsewhere(query, known),
            };
        }
        if let Some(best) = query.downcast_ref::<BestOf>() {
            let clauses = best.each().map(|clause| (Occur::Should, clause)).collect();
            return match self.within(false, |making| making.several(clauses, 1, named, weight, known)) {
                Some(node) => node,
                None => elsewhere(query, known),
            };
        }
        if query.is::<AllQuery>() {
            return Node::Always;
        }
        if query.is::<EmptyQuery>() {
            return Node::Never;
        }
        match self.looks(query, named.is_some()).filter(|looks| !self.is_apart(looks)) {
            Some(looks) => self.leaf(looks, weight),
            None => elsewhere(query, known),
        }
    }

    /// Goes into a clause in which scores do or do not count.
    fn within<T>(&mut self, filters: bool, work: impl FnOnce(&mut Self) -> T) -> T {
        let before = std::mem::replace(&mut self.filters, filters);
        let out = work(self);
        self.filters = before;
        out
    }

    /// Whether this is about words that were only begun, for which a field
    /// that is searched as one types has a field of its own.
    fn is_apart(&self, looks: &Looks) -> bool {
        let is_begun = |test: &Test| matches!(test, Test::Near(near) if near.is_prefix());
        let has_own = matches!(self.on, On::Field(field) if field.kind == Kind::SearchAsYouType);
        has_own
            && match looks {
                Looks::Word(test) => is_begun(test),
                // Within a phrase there is no other use for a pattern.
                Looks::Phrase(places, _) => {
                    places.iter().any(|(_, test)| is_begun(test) || matches!(test, Test::Like(_)))
                }
                Looks::Intervals(_) => false,
            }
    }

    fn leaf(&mut self, looks: Looks, weight: f32) -> Node {
        if let Looks::Word(Test::Is(number)) = &looks {
            self.word_weights[*number as usize] = weight;
        }
        let number = self.leaf_weights.len() as u32;
        self.leaf_weights.push(weight);
        Node::Leaf(Leaf { number, looks })
    }

    /// Clauses that go together, or `None` if there is nothing to mark.
    fn several(
        &mut self,
        clauses: Vec<(Occur, &dyn Query)>,
        least: usize,
        named: Option<&Named>,
        weight: f32,
        known: bool,
    ) -> Option<Node> {
        let required = clauses.iter().filter(|(occur, _)| *occur == Occur::Must).count();
        let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
        let least = if required == 0 { least.max(1) } else { least };
        let mut out = Several { known, least, ..Several::default() };
        // A filter does not look at what may match or not.
        let is_idle = self.how == How::Whole && self.filters && least == 0;
        for (occur, clause) in clauses {
            match occur {
                Occur::Should if is_idle => {}
                Occur::MustNot if known || self.is_included => {}
                Occur::MustNot => out.not.push(clause.box_clone().into()),
                Occur::Must => match self.node(clause, named, weight, known) {
                    Node::Always => {}
                    Node::Never => return Some(Node::Never),
                    Node::Elsewhere(query) => out.also.push(query),
                    node if node.is_among(&out.all) => {}
                    node => out.all.push(node),
                },
                Occur::Should => match self.node(clause, named, weight, known && least == optional) {
                    Node::Always => out.least = out.least.saturating_sub(1),
                    Node::Never => {}
                    Node::Elsewhere(query) => out.or.push(query),
                    node if least <= 1 && node.is_among(&out.any) => {}
                    node => out.any.push(node),
                },
            }
        }
        if out.all.is_empty() && out.any.is_empty() {
            return None;
        }
        let alone = out.also.is_empty() && out.or.is_empty() && out.not.is_empty();
        if alone && out.all.len() + out.any.len() == 1 && (out.any.is_empty() || out.least <= 1) {
            return out.all.pop().or(out.any.pop());
        }
        Some(Node::Several(out))
    }

    /// Whether a word is one of the field.
    fn has(&self, term: &Term, named: bool) -> bool {
        let is_word = term.value().typ() == Type::Str;
        is_word
            && match self.on {
                On::Field(field) => named || field.field == term.field(),
                On::Any(fields) => fields.contains(&term.field()),
            }
    }

    /// What a query on one field looks for, if that is the field.
    fn looks(&mut self, query: &dyn Query, named: bool) -> Option<Looks> {
        if let Some(query) = query.downcast_ref::<CachedTermQuery>() {
            return self.word(query.term(), named);
        }
        if let Some(query) = query.downcast_ref::<TermQuery>() {
            return self.word(query.term(), named);
        }
        if let Some(query) = query.downcast_ref::<ScoredFuzzyQuery>() {
            let has = self.has(query.term(), named);
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Near(query.clone())));
        }
        if let Some(query) = query.downcast_ref::<BegunQuery>() {
            let has = self.has(query.term(), named);
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Near(ScoredFuzzyQuery::prefix(query.term().clone()))));
        }
        if let Some(query) = query.downcast_ref::<PatternQuery>() {
            let has = match self.on {
                On::Field(field) => named || field.field == query.field(),
                On::Any(fields) => fields.contains(&query.field()),
            };
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Like(query.matcher().clone())));
        }
        if let Some(query) = query.downcast_ref::<ColumnPattern>() {
            self.tests += 1;
            return named.then(|| Looks::Word(Test::Like(query.matcher.clone())));
        }
        if let Some(query) = query.downcast_ref::<PrunedPhraseQuery>() {
            return self.phrase(query.terms(), 0, named);
        }
        if let Some(query) = query.downcast_ref::<PhraseQuery>() {
            let terms: Vec<(usize, Term)> = query.phrase_terms().into_iter().enumerate().collect();
            return self.phrase(&terms, 0, named);
        }
        if let Some(query) = query.downcast_ref::<PhrasePrefixQuery>() {
            let mut terms: Vec<(usize, Term)> = query.phrase_terms().into_iter().enumerate().collect();
            let (at, last) = terms.pop()?;
            let Looks::Phrase(mut places, slop) = self.phrase(&terms, 0, named)? else { return None };
            places.push((at as i64, Test::Near(ScoredFuzzyQuery::prefix(last))));
            self.tests += 1;
            return Some(Looks::Phrase(places, slop));
        }
        if let Some(PositionalQuery(shingled)) = query.downcast_ref::<PositionalQuery<ShingledWord>>() {
            return self.word(&shingled.word, named);
        }
        if let Some(PositionalQuery(phrase)) = query.downcast_ref::<PositionalQuery<Phrase>>() {
            let has = match self.on {
                On::Field(field) => named || field.field == phrase.field,
                On::Any(fields) => fields.contains(&phrase.field),
            };
            let place = |place: &super::phrases::Place| (i64::from(place.offset), self.test(&place.words));
            let places: Vec<(i64, Test)> = phrase.places.iter().map(place).collect();
            return has.then_some(Looks::Phrase(places, i64::from(phrase.slop)));
        }
        if let Some(PositionalQuery(intervals)) = query.downcast_ref::<PositionalQuery<Intervals>>() {
            // Its words may be of several fields, which only the name tells.
            if !named {
                return None;
            }
            intervals.each_word(true, &mut |words| drop(self.test(words)));
            return Some(Looks::Intervals(intervals.clone()));
        }
        if let Some(query) = query.downcast_ref::<SameWordQuery>() {
            return self.any_of(query.terms().iter(), named);
        }
        let mut terms = Vec::new();
        query.query_terms(&mut |term, _| terms.push(term));
        self.any_of(terms.into_iter(), named)
    }

    fn word(&mut self, term: &Term, named: bool) -> Option<Looks> {
        if !self.has(term, named) {
            return None;
        }
        Some(Looks::Word(Test::Is(self.number(term))))
    }

    fn number(&mut self, term: &Term) -> u32 {
        let value = term.value();
        let number = self.numbers.number(value.as_str().unwrap_or_default());
        self.word_weights.resize(self.numbers.list.len(), 1.0);
        number
    }

    fn any_of<'t>(&mut self, terms: impl Iterator<Item = &'t Term>, named: bool) -> Option<Looks> {
        let terms: Vec<&Term> = terms.filter(|term| self.has(term, named)).collect();
        let numbers: HashSet<u32> = terms.into_iter().map(|term| self.number(term)).collect();
        (!numbers.is_empty()).then_some(Looks::Word(Test::AnyOf(numbers)))
    }

    fn phrase(&mut self, terms: &[(usize, Term)], slop: i64, named: bool) -> Option<Looks> {
        if !self.has(&terms.first()?.1, named) {
            return None;
        }
        let places = terms.iter().map(|(at, term)| (*at as i64, Test::Is(self.number(term))));
        Some(Looks::Phrase(places.collect(), slop))
    }

    fn test(&mut self, words: &Wanted) -> Test {
        if !matches!(words, Wanted::These(_)) {
            self.tests += 1;
        }
        match words {
            Wanted::These(terms) => match &terms[..] {
                [only] => Test::Is(self.number(only)),
                terms => Test::AnyOf(terms.iter().map(|term| self.number(term)).collect()),
            },
            Wanted::Like { matcher, .. } => Test::Like(matcher.clone()),
            Wanted::Near(near) => Test::Near(near.clone()),
            Wanted::Between { lower, upper, .. } => Test::Between(lower.clone(), upper.clone()),
        }
    }
}

/// A clause with nothing to mark, which is only kept if somebody may want to
/// know whether it matches.
fn elsewhere(query: &dyn Query, known: bool) -> Node {
    if known { Node::Always } else { Node::Elsewhere(query.box_clone().into()) }
}

struct Finding<'a> {
    sought: &'a Sought,
    words: &'a [Span],
    /// The numbers of words that are looked for as they are, and where in
    /// `words` they are.
    exact: Vec<(u32, u32)>,
    budget: &'a Budget,
    holds: &'a mut Holds<'a>,
    marks: Vec<Mark>,
    /// Keys of words found by a pattern.
    names: HashMap<&'a str, u32>,
    weights: Vec<f32>,
    phrases: Vec<Together>,
}

impl<'a> Finding<'a> {
    /// Marks what matches if the clause does as a whole, and says if so. If
    /// that is not `needed`, only marks count.
    fn look(&mut self, node: &Node, needed: bool) -> Result<bool> {
        let several = match node {
            Node::Always => return Ok(true),
            Node::Never => return Ok(false),
            Node::Elsewhere(query) => return if needed { (self.holds)(query) } else { Ok(false) },
            Node::Leaf(leaf) => return self.leaf(leaf),
            Node::Several(several) => several,
        };
        let before = self.marks.len();
        let holds = self.several(several, needed)?;
        if !holds {
            self.marks.truncate(before);
        }
        Ok(holds)
    }

    fn several(&mut self, clauses: &Several, needed: bool) -> Result<bool> {
        let before = self.marks.len();
        for node in &clauses.all {
            if !self.look(node, true)? {
                return Ok(false);
            }
        }
        let mut matching = 0;
        for node in &clauses.any {
            matching += usize::from(self.look(node, clauses.least > 0)?);
        }
        if clauses.known {
            return Ok(true);
        }
        if !needed && self.marks.len() == before {
            return Ok(false);
        }
        for query in &clauses.or {
            if matching >= clauses.least {
                break;
            }
            matching += usize::from((self.holds)(query)?);
        }
        if matching < clauses.least {
            return Ok(false);
        }
        for query in &clauses.also {
            if !(self.holds)(query)? {
                return Ok(false);
            }
        }
        for query in &clauses.not {
            if (self.holds)(query)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn look_everywhere(&mut self, node: &Node) -> Result<()> {
        let mut leaves = Vec::new();
        node.leaves(&mut leaves);
        leaves.into_iter().try_for_each(|leaf| self.leaf(leaf).map(drop))
    }

    fn add(&mut self, word: u32, key: u32) {
        let range = &self.words[word as usize].range;
        self.marks.push(Mark { start: range.start, end: range.end, key });
    }

    /// The key of a word that counts by itself.
    fn key_of(&mut self, word: u32, weight: f32) -> u32 {
        let text = self.words[word as usize].text.as_str();
        if let Some(number) = self.sought.numbers.get(text) {
            return number;
        }
        *self.names.entry(text).or_insert_with(|| {
            self.weights.push(weight);
            self.weights.len() as u32 - 1
        })
    }

    fn leaf(&mut self, leaf: &Leaf) -> Result<bool> {
        let weight = self.sought.leaf_weights[leaf.number as usize];
        let key = self.sought.numbers.list.len() as u32 + leaf.number;
        let before = self.marks.len();
        match &leaf.looks {
            Looks::Word(Test::Is(number)) => {
                for n in self.range(*number) {
                    self.add(self.exact[n].1, *number);
                }
            }
            Looks::Word(test) => {
                let one_by_one = match (self.sought.how, test) {
                    (How::Whole, Test::Near(near)) => !near.is_prefix(),
                    (how, _) => how == How::Words,
                };
                for word in self.places(test) {
                    let likeness = match (self.sought.how, test) {
                        (How::Words, Test::Near(near)) => likeness(near, &self.words[word as usize].text),
                        _ => 1.0,
                    };
                    if likeness > 0.0 {
                        let key = if one_by_one { self.key_of(word, weight * likeness) } else { key };
                        self.add(word, key);
                    }
                }
            }
            Looks::Phrase(places, slop) => self.phrase(places, *slop, key, weight)?,
            Looks::Intervals(intervals) => self.intervals(intervals, weight)?,
        }
        Ok(self.marks.len() > before)
    }

    fn range(&self, number: u32) -> std::ops::Range<usize> {
        let start = self.exact.partition_point(|(n, _)| *n < number);
        let length = self.exact[start..].iter().take_while(|(n, _)| *n == number).count();
        start..start + length
    }

    /// Which words pass a test.
    fn places(&self, test: &Test) -> Vec<u32> {
        let like = |passes: &dyn Fn(&str) -> bool| {
            self.words.iter().zip(0..).filter(|(word, _)| passes(&word.text)).map(|(_, n)| n).collect()
        };
        match test {
            Test::Is(number) => self.exact[self.range(*number)].iter().map(|(_, word)| *word).collect(),
            Test::AnyOf(numbers) => {
                let found = self.exact.iter().filter(|(number, _)| numbers.contains(number));
                let mut found: Vec<u32> = found.map(|(_, word)| *word).collect();
                found.sort_unstable();
                found
            }
            Test::Like(matcher) => like(&|word| matcher.matches(word)),
            Test::Near(near) => like(&|word| near.takes(word)),
            Test::Between(lower, upper) => {
                let ends = (lower.as_ref().map(String::as_str), upper.as_ref().map(String::as_str));
                like(&|word| RangeBounds::<str>::contains(&ends, word))
            }
        }
    }

    fn position(&self, word: u32) -> u32 {
        self.words[word as usize].position as u32
    }

    fn positions(&self, words: &[u32]) -> Vec<u32> {
        words.iter().map(|word| self.position(*word)).collect()
    }

    fn phrase(&mut self, places: &[(i64, Test)], slop: i64, key: u32, weight: f32) -> Result<()> {
        // The same words are read once, however many places they have.
        let mut known: HashMap<u32, usize> = HashMap::new();
        let mut found: Vec<Vec<u32>> = Vec::new();
        let mut of = Vec::with_capacity(places.len());
        for (_, test) in places {
            let at = match test {
                Test::Is(number) => *known.entry(*number).or_insert(found.len()),
                _ => found.len(),
            };
            if at == found.len() {
                found.push(self.places(test));
            }
            if found[at].is_empty() {
                return Ok(());
            }
            of.push(at);
        }
        self.budget.charge(of.iter().map(|at| found[*at].len() as u64).sum())?;
        let positions: Vec<Vec<u32>> = found.iter().map(|words| self.positions(words)).collect();
        let offsets: Vec<i64> = places.iter().map(|(offset, _)| *offset).collect();
        let ends = |first: u32, last: u32| {
            (self.words[first as usize].range.start, self.words[last as usize].range.end)
        };
        let mut marks: Vec<(usize, usize)> = Vec::new();
        let mut single: Vec<u32> = Vec::new();
        let mut stretches: Vec<(u32, u32)> = Vec::new();
        match (self.sought.how, slop) {
            (How::Whole, 0) => each_exact(&positions, &of, &offsets, |at| {
                let last = of.len() - 1;
                marks.push(ends(found[of[0]][at[0]], found[of[last]][at[last]]));
                true
            }),
            (How::Whole, slop) => {
                let sets: Vec<&[u32]> = of.iter().map(|at| &found[*at][..]).collect();
                let groups = few_repeats(&sets).map_err(err)?;
                let mut loose = Loose::new(offsets, of.clone(), groups, slop);
                loose.each_match(&positions, |all, _, (first, taken)| {
                    let first = (first, taken - 1);
                    let others = all.standing().enumerate().filter(|(place, _)| *place != first.0);
                    let words = std::iter::once(first).chain(others).map(|(place, n)| found[of[place]][n]);
                    let each: Vec<(usize, usize)> = words.map(|word| ends(word, word)).collect();
                    let start = each.iter().map(|(start, _)| *start).min().unwrap_or(0);
                    marks.push((start, each.iter().map(|(_, end)| *end).max().unwrap_or(0)));
                    true
                });
            }
            (_, 0) => each_exact(&positions, &of, &offsets, |at| {
                single.extend(at.iter().zip(&of).map(|(n, of)| found[*of][*n]));
                let last = of.len() - 1;
                stretches.push((positions[of[0]][at[0]], positions[of[last]][at[last]]));
                true
            }),
            (_, slop) => {
                let near = near(&of.iter().map(|at| &positions[*at][..]).collect::<Vec<_>>(), slop);
                single.extend(within(found.iter().flatten().copied(), |word| self.position(word), &near));
                stretches = near;
            }
        }
        if self.sought.how == How::Words && !stretches.is_empty() {
            let mut words: Vec<u32> = found.concat();
            words.sort_unstable();
            stretches.sort_unstable();
            self.phrases.push(Together { words, stretches });
        }
        self.marks.extend(marks.into_iter().map(|(start, end)| Mark { start, end, key }));
        self.add_words(single, weight);
        Ok(())
    }

    fn add_words(&mut self, mut words: Vec<u32>, weight: f32) {
        words.sort_unstable();
        words.dedup();
        for word in words {
            let key = self.key_of(word, weight);
            self.add(word, key);
        }
    }

    fn intervals(&mut self, intervals: &Intervals, weight: f32) -> Result<()> {
        let mut words: Vec<u32> = Vec::new();
        intervals.each_word(false, &mut |wanted| words.extend(self.wanted(wanted)));
        words.sort_unstable();
        words.dedup();
        if self.sought.how != How::Whole && !intervals.is_phrase() {
            self.add_words(words, weight);
            return Ok(());
        }
        let mut stretches = |wanted: &Wanted| {
            let mut places = self.positions(&self.wanted(wanted));
            places.dedup();
            places.into_iter().map(|place| Stretch::new(place, place + 1)).collect()
        };
        let found = intervals.stretches(&mut stretches).map_err(err)?;
        let found: Vec<(u32, u32)> = found.iter().map(|one| (one.start, one.end - 1)).collect();
        if self.sought.how != How::Whole {
            let inside = within(words.into_iter(), |word| self.position(word), &found).collect();
            self.add_words(inside, weight);
            return Ok(());
        }
        // A word counts for each stretch that it is in.
        for (start, end) in found {
            let first = words.partition_point(|word| self.position(*word) < start);
            let count = words[first..].iter().take_while(|word| self.position(**word) <= end).count();
            self.budget.charge(count as u64)?;
            for word in &words[first..first + count] {
                let key = self.key_of(*word, weight);
                self.add(*word, key);
            }
        }
        Ok(())
    }

    /// The places of words that were numbered when this was made.
    fn wanted(&self, words: &Wanted) -> Vec<u32> {
        match words {
            Wanted::These(terms) => {
                let numbers = terms.iter().filter_map(|term| self.sought.numbers.get(term.value().as_str()?));
                self.places(&Test::AnyOf(numbers.collect()))
            }
            Wanted::Like { matcher, .. } => self.places(&Test::Like(matcher.clone())),
            Wanted::Near(near) => self.places(&Test::Near(near.clone())),
            Wanted::Between { lower, upper, .. } => self.places(&Test::Between(lower.clone(), upper.clone())),
        }
    }
}

/// How much a word is like the one it stands for, from 0 to 1.
fn likeness(near: &ScoredFuzzyQuery, word: &str) -> f32 {
    let value = near.term().value();
    let typed = value.as_str().unwrap_or_default();
    if near.is_prefix() || typed == word {
        return 1.0;
    }
    let letters = typed.chars().count().min(word.chars().count());
    // A few letters more or less are nothing to such a word.
    if letters > 200 {
        return 1.0;
    }
    1.0 - edit_distance(typed, word) as f32 / letters.max(1) as f32
}

/// Those of some words that stand in one of these stretches, both ends of
/// which belong to it.
fn within<'a>(
    words: impl Iterator<Item = u32> + 'a,
    position: impl Fn(u32) -> u32 + 'a,
    stretches: &[(u32, u32)],
) -> impl Iterator<Item = u32> + 'a {
    let mut sorted = stretches.to_vec();
    sorted.sort_unstable();
    let mut apart: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        match apart.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => apart.push((start, end)),
        }
    }
    words.filter(move |word| {
        let position = position(*word);
        let next = apart.partition_point(|(_, end)| *end < position);
        apart.get(next).is_some_and(|(start, _)| *start <= position)
    })
}

/// Where one word of each kind stand with at most `slop` places between
/// them, in any order.
fn near(positions: &[&[u32]], slop: i64) -> Vec<(u32, u32)> {
    use std::cmp::Reverse;
    let mut out = Vec::new();
    let mut last = positions.iter().map(|places| places[0]).max().unwrap_or(0);
    let mut ahead: BinaryHeap<Reverse<(u32, usize, usize)>> =
        positions.iter().enumerate().map(|(kind, places)| Reverse((places[0], kind, 0))).collect();
    while let Some(Reverse((first, kind, n))) = ahead.pop() {
        if i64::from(last) + 1 - i64::from(first) - positions.len() as i64 <= slop {
            out.push((first, last));
        }
        let Some(next) = positions[kind].get(n + 1) else { break };
        last = last.max(*next);
        ahead.push(Reverse((*next, kind, n + 1)));
    }
    out
}
