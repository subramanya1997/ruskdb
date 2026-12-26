//! What a query looks for in one field, so that it can be found again in
//! the words of a document: the places that highlighting marks.
//!
//! This reads the built query, not the request, so whatever a clause may be
//! written as, the same words are found as in a search. A query of a type
//! that is not known here has the words that it says it has.

mod finding;
mod reading;

use std::collections::{HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ruskdb_common::{Problem, Result};
use ruskdb_split::MappedField;
use smallvec::SmallVec;
use tantivy::query::Query;
use tantivy::schema::Field;

use self::finding::Finding;
use self::reading::Making;
use super::Span;
use super::automaton::Matcher;
use super::positions::Wanted;
use super::stretches::Stretch;
use crate::fuzzy::Near;

/// A match in a text, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Mark {
    pub start: usize,
    pub end: usize,
    /// What it is a match of.
    pub key: u32,
}

/// Few enough for most texts to need no memory of their own, of which every
/// field of every hit would need some.
pub(crate) type Few<T> = SmallVec<[T; 8]>;

/// Matches in the order of the text.
#[derive(Debug, Default)]
pub(crate) struct Marks<'a> {
    pub list: Few<Mark>,
    /// How much more or less than others a match counts, by its key.
    pub weights: Few<f32>,
    /// The words that the first keys stand for, and others by their keys.
    pub words: &'a [String],
    pub names: HashMap<&'a str, u32>,
    /// Where phrases are, if every word counts as itself.
    pub phrases: Vec<Together>,
}

impl Marks<'_> {
    /// Every key that stands for one word.
    pub fn each_word(&self, mut on: impl FnMut(&str, u32)) {
        self.words.iter().zip(0..).for_each(|(word, key)| on(word, key));
        self.names.iter().for_each(|(word, key)| on(word, *key));
    }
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

    #[allow(deprecated)] // Later versions of Rust call it `try_update`.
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

/// The nested objects that a query and the fields to go by are about, by the
/// number of their level. `None` for documents.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Levels {
    pub query: Option<usize>,
    pub fields: Option<usize>,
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
    /// No clause about the field itself excludes one of them.
    pub is_included: bool,
}

/// Says of a query whether the document matches it.
pub(crate) type Holds<'a> = dyn FnMut(&Arc<dyn Query>) -> Result<bool> + 'a;

/// Words that are found by where they stand.
pub(super) trait Placing: Send + Sync {
    /// The words it is about, and with `all` those that others are only
    /// compared with as well.
    fn each_word(&self, all: bool, visit: &mut dyn FnMut(&Wanted));

    /// How many words after a stretch may still belong to it.
    fn beyond(&self) -> u32;

    /// Whether its words are only marked where they stand as asked, whatever
    /// else counts as a match.
    fn is_strict(&self) -> bool;

    /// Where it is, given where each of its words stands.
    fn stretches(&self, places: &mut dyn FnMut(&Wanted) -> Vec<Stretch>) -> tantivy::Result<Vec<Stretch>>;
}

#[derive(Clone)]
enum Test {
    /// The word with this number.
    Is(u32),
    AnyOf(HashSet<u32>),
    Like(Arc<Matcher>),
    Near(Near),
    Between(Bound<String>, Bound<String>),
}

enum Looks {
    Word(Test),
    /// Words and how far into the phrase they stand.
    Phrase(Vec<(i64, Test)>, i64),
    Places(Box<dyn Placing>),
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
    /// Whether what one of `any` finds counts beside what others do.
    apart: bool,
    /// Whether several of `any` may look for the same words, which count once
    /// if one of these clauses is enough.
    is_mixed: bool,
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
        levels: Levels,
        how: How,
        granted: Granted,
        budget: &Budget,
    ) -> Result<Option<Self>> {
        let mut making = Making::new(on, levels, how, granted.is_included);
        let root = making.node(query, None, 1.0, granted.matches);
        let Making { numbers, word_weights, leaf_weights, tests, clauses, .. } = making;
        budget.charge(clauses)?;
        let any =
            !leaf_weights.is_empty() && !matches!(root, Node::Always | Node::Never | Node::Elsewhere(_));
        Ok(any.then_some(Self { numbers, root, word_weights, leaf_weights, tests, how }))
    }

    /// The matches in the words of a field, which are in order.
    pub fn find<'a, 'h>(
        &'a self,
        words: &'a [Span],
        budget: &'h Budget,
        holds: &'h mut Holds<'h>,
    ) -> Result<Marks<'a>> {
        budget.charge(self.tests as u64 * words.len() as u64)?;
        let mut finding = Finding::new(self, words, budget, holds);
        match self.how {
            How::Whole => drop(finding.look(&self.root, false)?),
            How::Parts | How::Words => finding.look_everywhere(&self.root)?,
        }
        let Finding { mut marks, weights, names, phrases, .. } = finding;
        marks.sort_unstable();
        // What several clauses find counts for each of them.
        if self.how != How::Whole {
            marks.dedup();
        }
        Ok(Marks { list: marks, weights, words: &self.numbers.list, names, phrases })
    }

    /// The longest runs of words that match, none of which overlap. Words
    /// that nobody asked for do not come between those that somebody did.
    pub fn runs(&self, words: &[Span], budget: &Budget) -> Result<Vec<Run>> {
        budget.charge(self.tests as u64 * words.len() as u64)?;
        let nobody = &mut |_: &Arc<dyn Query>| Ok(false);
        let finding = Finding::new(self, words, budget, nobody);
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
                Looks::Places(_) => {}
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
}

impl Several {
    /// Whether it is nothing but clauses of which one has to match, which are
    /// then as good as clauses of what this is one of.
    fn is_choice(&self) -> bool {
        self.least <= 1
            && !self.apart
            && self.all.is_empty()
            && self.also.is_empty()
            && self.or.is_empty()
            && self.not.is_empty()
    }

    fn may_repeat(&self) -> bool {
        let of_words = || self.any.iter().filter(|node| node.is_of_words());
        let is_exact = |node: &Node| matches!(node, Node::Leaf(Leaf { looks: Looks::Word(Test::Is(_)), .. }));
        self.least <= 1 && !self.apart && of_words().count() > 1 && !of_words().all(is_exact)
    }
}

impl Node {
    /// Whether it looks for single words, each of which counts once for all
    /// that look for it.
    fn is_of_words(&self) -> bool {
        match self {
            Self::Leaf(Leaf { looks: Looks::Word(test), .. }) => match test {
                Test::Is(_) => true,
                Test::Near(near) => !near.is_prefix(),
                _ => false,
            },
            Self::Several(several) => several.is_choice() && several.any.iter().all(Self::is_of_words),
            _ => false,
        }
    }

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
