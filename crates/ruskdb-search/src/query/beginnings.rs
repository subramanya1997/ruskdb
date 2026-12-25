//! Fields whose words are analyzed into their beginnings, as for looking them
//! up while somebody types. The index holds the words as they are, and which
//! of them begin as asked is found out when it is searched.

use std::sync::Arc;

use ruskdb_analysis::{Expansion, Piece};
use ruskdb_common::Result;
use tantivy::Term;
use tantivy::query::{EmptyQuery, Query};
use tantivy::schema::Field;

use super::automaton::{self, Matcher, exactly, prefixes, states_of};
use super::pattern::{PatternQuery, Rewrite};
use super::phrases::{Phrase, Place};
use super::positions::{PositionalQuery, Wanted};
use super::telling::BestOf;
use super::{Building, QueryBuilder, boosted};
use crate::fuzzy::{Reach, ScoredFuzzyQuery};

/// How many letters the beginnings of words have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lengths {
    min: usize,
    max: usize,
}

impl Lengths {
    pub fn of(expansion: Option<Expansion>) -> Option<Self> {
        match expansion {
            Some(Expansion::Prefix { min, max }) => Some(Self { min, max }),
            _ => None,
        }
    }

    pub fn has(self, text: &str) -> bool {
        (self.min..=self.max).contains(&text.chars().count())
    }

    /// What `matcher` finds among them.
    pub fn among(self, matcher: Matcher) -> Matcher {
        matcher.of_beginnings(self.min, self.max)
    }

    /// What is left of a typed word that is cut into these, for a field whose
    /// words are cut into `indexed`.
    fn cut(self, word: &str, indexed: Option<Self>) -> Vec<String> {
        let letters = word.chars().count();
        let first = |letters: usize| word.chars().take(letters).collect::<String>();
        let longest = self.max.min(letters);
        match indexed {
            _ if letters < self.min => Vec::new(),
            None => (self.min..=longest).map(first).collect(),
            // What has a longer one has the shortest.
            Some(indexed) => vec![first(self.min.max(indexed.min).min(longest))],
        }
    }

    /// The same for all words of a text. A [`Piece::Word`] is one that is cut
    /// into a single beginning.
    pub fn cut_all(self, pieces: Vec<Piece>, indexed: Option<Self>) -> Vec<Piece> {
        let is_single = |word: &str| self.max.min(word.chars().count()) == self.min;
        let cut = |piece: Piece| {
            let (position, length, ways) = match piece {
                Piece::Word { position, text } => (position, 1, vec![vec![(0, text)]]),
                Piece::Any { position, length, alternatives } => (position, length, alternatives),
            };
            let single = match &ways[..] {
                [only] => length == 1 && matches!(&only[..], [(0, text)] if is_single(text)),
                _ => false,
            };
            let mut alternatives: Vec<Vec<(usize, String)>> = Vec::new();
            for way in ways {
                match &way[..] {
                    [(at, word)] => {
                        alternatives.extend(self.cut(word, indexed).into_iter().map(|word| vec![(*at, word)]))
                    }
                    words => {
                        // Side by side, the shortest that the index has says it all.
                        let shortest = indexed.or(Some(self));
                        let words = words.iter().flat_map(|(at, word)| {
                            self.cut(word, shortest).into_iter().map(move |word| (*at, word))
                        });
                        alternatives.push(words.collect());
                    }
                }
            }
            alternatives.retain(|way| !way.is_empty());
            match &mut alternatives[..] {
                [] => None,
                [only] if single => {
                    let (_, text) = only.pop()?;
                    Some(Piece::Word { position, text })
                }
                _ => Some(Piece::Any { position, length, alternatives }),
            }
        };
        pieces.into_iter().filter_map(cut).collect()
    }
}

impl QueryBuilder {
    /// How long the beginnings are that a field has of its words. Older
    /// indexes only know of them in `match`.
    pub(super) fn beginnings(&self, name: &str) -> Option<Lengths> {
        Lengths::of(self.mapper.index_expansion(name)).filter(|_| !self.is_old() && self.part(name).is_none())
    }
}

impl Building<'_> {
    /// Words with any of `texts` for a beginning, each of which counts as one
    /// word. If they are only `begun`, the beginning may be longer.
    pub(super) fn with_beginnings(
        &self,
        field: Field,
        lengths: Lengths,
        texts: &[&str],
        begun: bool,
    ) -> Result<Wanted> {
        let states = texts.iter().map(|text| states_of(text)).fold(0, u32::saturating_add);
        let matcher = self.compile(states, |effort| match begun {
            true => prefixes(texts, false, effort),
            false => exactly(texts, effort),
        })?;
        let typed = texts.iter().map(|text| Term::from_field_text(field, text)).collect();
        Ok(Wanted::Every { field, matcher: Arc::new(lengths.among(matcher)), typed })
    }

    /// Documents that have `text` for the beginning of a word.
    pub(super) fn beginning(&self, field: Field, lengths: Lengths, text: &str) -> Box<dyn Query> {
        match lengths.has(text) {
            true => Box::new(ScoredFuzzyQuery::prefix(Term::from_field_text(field, text), self.splits())),
            false => Box::new(EmptyQuery),
        }
    }

    /// The same where it may be longer, all as good as each other.
    pub(super) fn begun_beginning(
        &self,
        field: Field,
        lengths: Lengths,
        text: &str,
    ) -> Result<Box<dyn Query>> {
        let matcher = self.compile(states_of(text), |effort| prefixes(&[text], false, effort))?;
        Ok(PatternQuery::boxed(field, lengths.among(matcher), Rewrite::Constant, self.splits()))
    }

    /// Words with a beginning not far from `text`. A document counts by the
    /// nearest it has.
    pub(super) fn near_beginning(
        &self,
        field: Field,
        lengths: Lengths,
        text: &str,
        reach: Reach,
    ) -> Result<Box<dyn Query>> {
        let letters = text.chars().count();
        if letters > lengths.max.saturating_add(usize::from(reach.edits)) {
            return Ok(Box::new(EmptyQuery));
        }
        let mut each = Vec::new();
        for edits in 0..=reach.edits {
            let near = self.near_matcher(text, Reach { edits, ..reach })?;
            let matcher = Arc::new(lengths.among(near));
            let words = Wanted::Every { field, matcher, typed: Vec::new() };
            // As Elasticsearch weights them: a share lost per edit.
            let share = (1.0 - f32::from(edits) / letters.max(1) as f32).max(0.0);
            each.push(boosted(self.counted_as_one(field, words), share));
        }
        Ok(BestOf::boxed(each, 0.0))
    }

    pub(super) fn near_matcher(&self, text: &str, reach: Reach) -> Result<Matcher> {
        let near = |effort: &mut _| automaton::near(text, reach.edits, reach.same, reach.swaps, effort);
        self.compile(states_of(text), near)
    }

    /// Documents with any of these words, as if they were the same one.
    pub(super) fn counted_as_one(&self, field: Field, words: Wanted) -> Box<dyn Query> {
        let places = vec![Place { offset: 0, words }];
        PositionalQuery::boxed(Phrase { field, places, slop: 0, times: 1 }, self.splits())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_words_are_cut_too() {
        let word = |position, text: &str| Piece::Word { position, text: text.into() };
        let lengths = |min, max| Lengths { min, max };
        let text = || vec![word(0, "a"), word(1, "red"), word(2, "boatsman")];
        let cut = |typed: Lengths, indexed| typed.cut_all(text(), indexed);
        let ways = |texts: &[&str]| texts.iter().map(|text| vec![(0, text.to_string())]).collect();
        let any = |position, texts| Piece::Any { position, length: 1, alternatives: ways(texts) };
        // Too short a word leaves its place empty.
        assert_eq!(cut(lengths(2, 4), Some(lengths(1, 10))), [any(1, &["re"]), any(2, &["bo"])]);
        assert_eq!(cut(lengths(3, 4), Some(lengths(1, 10))), [word(1, "red"), any(2, &["boa"])]);
        assert_eq!(
            cut(lengths(1, 4), Some(lengths(3, 10))),
            [word(0, "a"), any(1, &["red"]), any(2, &["boa"])]
        );
        assert_eq!(cut(lengths(2, 3), None), [any(1, &["re", "red"]), any(2, &["bo", "boa"])]);
    }
}
