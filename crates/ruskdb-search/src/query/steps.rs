//! One step of a typed text: a word and everything that may stand for it.

use std::sync::Arc;

use ruskdb_analysis::{Expansion, Piece};
use ruskdb_common::Result;
use tantivy::Term;
use tantivy::query::{BooleanQuery, EmptyQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption};

use super::Building;
use super::beginnings::Lengths;
use super::full_text::Matching;
use super::same_word::SameWordQuery;
use super::shingles::Made;
use super::telling::{BegunQuery, BestOf};
use crate::fuzzy::{MAX_EXPANSIONS, Reach, ScoredFuzzyQuery};
use crate::phrase::PrunedPhraseQuery;
use crate::term::CachedTermQuery;
use crate::together::Together;

/// Words that stand for one, and how far into it each is.
type Several<'a> = &'a [(usize, String)];

/// Finds single words in a field of text.
pub(super) struct Finder<'a, 'm> {
    pub name: &'a str,
    pub field: Field,
    pub matching: &'a Matching<'m>,
    pub splits: &'a Arc<Together>,
    /// What the analyzers of the documents and of the query add to each
    /// word, which is not in the index.
    pub indexed: Option<Expansion>,
    pub searched: Option<Expansion>,
    /// The shingles that the field has beside its words.
    pub shingled: Option<Made>,
    /// Whether all words of a value are in the same place.
    pub placeless: bool,
    /// The word is the whole query, on an index of an older format.
    pub alone: bool,
}

impl Finder<'_, '_> {
    fn term(&self, text: &str) -> Term {
        Term::from_field_text(self.field, text)
    }

    /// One word on its own is best as tantivy's term query, which skips
    /// postings by their best score. Among several, the lookup of where
    /// each word's postings are is what costs, and that is remembered.
    fn exactly(&self, text: &str) -> Box<dyn Query> {
        let option = IndexRecordOption::WithFreqs;
        match self.alone {
            true => Box::new(TermQuery::new(self.term(text), option)),
            false => CachedTermQuery::boxed(self.term(text), option),
        }
    }

    /// Several words that stand for one, side by side or each found as
    /// `word` does.
    fn phrase(&self, words: Several<'_>, word: impl Fn(&str) -> Box<dyn Query>) -> Box<dyn Query> {
        if self.matching.synonyms_as_phrases {
            if self.placeless {
                return Box::new(EmptyQuery);
            }
            let terms = words.iter().map(|(at, word)| (*at, self.term(word)));
            return Box::new(PrunedPhraseQuery::new(terms.collect()));
        }
        let all = words.iter().map(|(_, text)| (Occur::Must, word(text)));
        Box::new(BooleanQuery::new(all.collect()))
    }

    /// A word, or one up to so many `edits` away, or one that begins with
    /// it.
    fn word(&self, text: &str, edits: u8, begun: bool) -> Box<dyn Query> {
        // The field's documents were analyzed into prefixes of each word.
        // They are not stored: a word matches when the typed text is a
        // prefix of it, of a length the analyzer makes.
        if let Some(Expansion::Prefix { min, max }) = self.indexed {
            let length = text.chars().count();
            let typed: Option<String> = match self.searched {
                // The query is cut into prefixes too, so sharing the
                // shortest one is enough.
                Some(Expansion::Prefix { min: typed_min, .. }) => {
                    let shortest = min.max(typed_min);
                    (length >= shortest).then(|| text.chars().take(shortest).collect())
                }
                _ => (min..=max).contains(&length).then(|| text.to_string()),
            };
            return match typed {
                Some(prefix) => Box::new(ScoredFuzzyQuery::prefix(self.term(&prefix), self.splits)),
                None => Box::new(EmptyQuery),
            };
        }
        match edits {
            _ if begun => BegunQuery::boxed(self.term(text), edits),
            0 => self.exactly(text),
            // Near misses score like the words they turn out to be, a
            // little lower per edit, so exact matches rank first.
            _ => self.matching.near(self.term(text), edits, self.splits),
        }
    }

    /// What was typed at one place in an index of an older format: a
    /// document counts by the best of the ways to say it.
    pub fn best_of(&self, step: &[Piece], is_last: bool) -> Box<dyn Query> {
        // The extra tokens of a step are never typed text and so are
        // matched as they are.
        let single = |piece: &Piece, first: bool| match piece {
            Piece::Word { text, .. } => {
                let edits = if first { self.matching.fuzziness.edits(text) } else { 0 };
                self.word(text, edits, first && self.matching.prefix_last && is_last)
            }
            Piece::Any { alternatives, .. } => {
                let each = alternatives.iter().map(|words| match &words[..] {
                    [(_, only)] => self.exactly(only),
                    words => self.phrase(words, |word| self.exactly(word)),
                });
                BestOf::boxed(each.collect(), 0.0)
            }
        };
        let plain: Vec<&str> = step
            .iter()
            .filter_map(|piece| match piece {
                Piece::Word { text, .. } => Some(text.as_str()),
                Piece::Any { .. } => None,
            })
            .collect();
        match step {
            [only] => single(only, true),
            // All plain tokens: scored together as one word, so a rare
            // phrase is not mistaken for a rare word.
            _ if plain.len() == step.len() => {
                let together = SameWordQuery::boxed(plain.iter().map(|text| self.term(text)).collect());
                match (self.matching.fuzziness.edits(plain[0]), self.matching.prefix_last && is_last) {
                    (0, false) => together,
                    _ => BestOf::boxed(vec![together, single(&step[0], true)], 0.0),
                }
            }
            step => {
                let each = step.iter().enumerate().map(|(n, piece)| single(piece, n == 0));
                BestOf::boxed(each.collect(), 0.0)
            }
        }
    }
}

impl Building<'_> {
    /// What was typed at one place: a word, or any of those that stand for
    /// it as if they were the same one. If some of the ways to say it take
    /// several words, a document counts by the best it has. Elasticsearch
    /// adds them up, which puts documents that say one thing in many ways
    /// before those that say more of what was asked for.
    pub(super) fn step(
        &self,
        finder: &Finder<'_, '_>,
        step: Vec<Piece>,
        is_last: bool,
    ) -> Result<Box<dyn Query>> {
        let matching = finder.matching;
        let begun = matching.prefix_last && is_last;
        let (mut words, mut phrases) = (Vec::new(), Vec::new());
        for piece in &step {
            match piece {
                Piece::Word { text, .. } => words.push(text.as_str()),
                Piece::Any { alternatives, .. } => {
                    for way in alternatives {
                        match &way[..] {
                            [(_, only)] => words.push(only),
                            several => phrases.push(several),
                        }
                    }
                }
            }
        }
        words.sort_unstable();
        words.dedup();
        // An analyzer may leave several words as one.
        if let (Some(_), [only]) = (finder.shingled, &words[..])
            && only.contains(' ')
            && phrases.is_empty()
        {
            return self.exact_shingle(finder.name, only);
        }
        self.count(words.len() + phrases.iter().map(|phrase| phrase.len()).sum::<usize>())?;
        if let Some(lengths) = self.index.beginnings(finder.name) {
            // A typed word that is cut into several has none near it.
            let has_near = Lengths::of(finder.searched).is_none() || matches!(step[..], [Piece::Word { .. }]);
            return self.step_of_beginnings(finder, lengths, (&words, &phrases), begun, has_near);
        }
        if phrases.is_empty() && words.len() > 1 {
            return Ok(SameWordQuery::boxed(words.iter().map(|word| finder.term(word)).collect()));
        }
        if begun && !phrases.is_empty() && matching.synonyms_as_phrases {
            let typed = self.typed_step(finder.name, finder.field, step, Some(MAX_EXPANSIONS), true)?;
            let ways = typed.ways.into_iter().map(|way| self.placed(finder.field, way, 0));
            return Ok(BestOf::boxed(ways.collect(), 0.0));
        }
        // The beginning of a word is taken as it is typed.
        let edits = |word: &str| if begun { 0 } else { matching.fuzziness.edits(word) };
        let word = |word: &str| finder.word(word, edits(word), begun);
        let phrases = phrases.into_iter().map(|words| finder.phrase(words, word));
        let mut each: Vec<_> = words.iter().copied().map(word).chain(phrases).collect();
        Ok(match each.len() {
            1 => each.remove(0),
            _ => BestOf::boxed(each, 0.0),
        })
    }
}

impl Building<'_> {
    /// The same in a field that has the beginnings of its words.
    fn step_of_beginnings(
        &self,
        finder: &Finder<'_, '_>,
        lengths: Lengths,
        (words, phrases): (&[&str], &[Several<'_>]),
        begun: bool,
        has_near: bool,
    ) -> Result<Box<dyn Query>> {
        let Finder { field, matching, .. } = *finder;
        // What is cut into several is taken as it is, like all words that
        // stand in one place.
        let begun = begun && (words.len() < 2 || !phrases.is_empty());
        let mut each = Vec::with_capacity(words.len() + phrases.len());
        for word in words {
            let edits = if has_near { matching.fuzziness.edits(word) } else { 0 };
            each.push(match edits {
                _ if begun => self.begun_beginning(field, lengths, word)?,
                0 => self.beginning(field, lengths, word),
                edits => self.near_beginning(field, lengths, word, Reach { edits, ..matching.reach })?,
            });
        }
        for phrase in phrases {
            let last = phrase.len().saturating_sub(1);
            let placed = phrase.iter().enumerate().map(|(n, (at, word))| {
                Ok((*at, self.with_beginnings(field, lengths, &[word.as_str()], begun && n == last)?))
            });
            let placed = placed.collect::<Result<Vec<_>>>()?;
            each.push(match matching.synonyms_as_phrases {
                true => self.placed(field, placed, 0),
                false => {
                    let all =
                        placed.into_iter().map(|(_, word)| (Occur::Must, self.counted_as_one(field, word)));
                    Box::new(BooleanQuery::new(all.collect()))
                }
            });
        }
        Ok(match each.len() {
            1 => each.remove(0),
            _ => BestOf::boxed(each, 0.0),
        })
    }
}

/// Tokens an analyzer puts in the same place (a word and the phrases or
/// prefixes that start with it) are one step of the query.
pub(super) fn steps(pieces: Vec<Piece>) -> Vec<Vec<Piece>> {
    let mut steps: Vec<Vec<Piece>> = Vec::new();
    let mut previous = None;
    for piece in pieces {
        let position = match &piece {
            Piece::Word { position, .. } | Piece::Any { position, .. } => *position,
        };
        match steps.last_mut() {
            Some(step) if previous == Some(position) => step.push(piece),
            _ => steps.push(vec![piece]),
        }
        previous = Some(position);
    }
    steps
}

/// The same steps with what a rule replaced in only one way written out,
/// as if it had been typed like this. Words that are only `beginnings` of
/// typed ones do not become typed ones.
pub(super) fn written_out(steps: Vec<Vec<Piece>>, beginnings: bool) -> Vec<Vec<Piece>> {
    let mut out = Vec::with_capacity(steps.len());
    let (mut more, mut less) = (0, 0);
    for mut step in steps {
        for piece in &mut step {
            let (Piece::Word { position, .. } | Piece::Any { position, .. }) = piece;
            *position = *position + more - less;
        }
        match &step[..] {
            [Piece::Any { position, length, alternatives }] if alternatives.len() == 1 => {
                let word = |(at, text): &(usize, String)| {
                    let (position, text) = (position + at, text.clone());
                    vec![match beginnings {
                        true => Piece::Any { position, length: 1, alternatives: vec![vec![(0, text)]] },
                        false => Piece::Word { position, text },
                    }]
                };
                out.extend(alternatives[0].iter().map(word));
                more += alternatives[0].last().map_or(0, |(at, _)| at + 1);
                less += length;
            }
            _ => out.push(step),
        }
    }
    out
}

/// Phrases of `min` to `max` adjacent typed words, for analyzers that make
/// them. The index holds words and positions, so a phrase token is found as
/// those words side by side, which `query` looks for.
pub(super) fn side_by_side(
    steps: &[Vec<Piece>],
    field: Field,
    (min, max): (usize, usize),
    query: impl Fn(Vec<(usize, Term)>) -> Box<dyn Query>,
) -> Vec<Box<dyn Query>> {
    let mut out: Vec<Box<dyn Query>> = Vec::new();
    let mut run: Vec<(usize, &str)> = Vec::new();
    let mut flush = |run: &mut Vec<(usize, &str)>| {
        for start in 0..run.len() {
            for size in min.max(2)..=max.min(run.len() - start) {
                let terms = run[start..start + size].iter().enumerate();
                let terms = terms.map(|(at, (_, text))| (at, Term::from_field_text(field, text)));
                out.push(query(terms.collect()));
            }
        }
        run.clear();
    };
    for step in steps {
        match &step[..] {
            [Piece::Word { position, text }] if run.last().is_none_or(|(p, _)| p + 1 == *position) => {
                run.push((*position, text));
            }
            [Piece::Word { position, text }] => {
                flush(&mut run);
                run.push((*position, text));
            }
            _ => flush(&mut run),
        }
    }
    flush(&mut run);
    out
}
