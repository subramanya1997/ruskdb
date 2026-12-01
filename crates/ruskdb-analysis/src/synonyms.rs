//! Synonyms, applied to queries.
//!
//! Rules are in Solr's format: `a, b c, d` makes the three interchangeable;
//! `a, b => c` replaces `a` or `b` with `c`. Either side may be several
//! words. Rules that analyze to nothing are skipped.

use std::collections::HashMap;

use crate::{Analyzer, Token};

/// Longest phrase, in words, a rule may start with.
const MAX_PHRASE_WORDS: usize = 8;

/// A word or a phrase: each word with its place relative to the first, so
/// a dropped stop word leaves the gap it left in the documents.
pub type Phrase = Vec<(usize, String)>;

/// One step of an analyzed query.
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    /// One word.
    Word { position: usize, text: String },
    /// Any one of these. The first is what was typed, unless a rule
    /// replaced it.
    Any { position: usize, alternatives: Vec<Phrase> },
}

pub struct SynonymMap {
    /// Analyzed words to the ways they may also be written.
    rules: HashMap<Vec<String>, Vec<Phrase>>,
    /// Longest key, in words.
    longest: usize,
}

impl SynonymMap {
    pub(crate) fn parse(rules: &[String], analyzer: &Analyzer) -> Self {
        let analyze = |phrase: &str| -> Phrase {
            let tokens = analyzer.analyze(phrase);
            let first = tokens.first().map_or(0, |t| t.position);
            tokens.into_iter().map(|t| (t.position - first, t.text)).collect()
        };
        let phrases = |list: &str| -> Vec<Phrase> {
            list.split(',').map(analyze).filter(|p| !p.is_empty() && p.len() <= MAX_PHRASE_WORDS).collect()
        };
        let mut map: HashMap<Vec<String>, Vec<Phrase>> = HashMap::new();
        let mut add = |from: &Phrase, to: &[Phrase], keep_typed: bool| {
            let key: Vec<String> = from.iter().map(|(_, word)| word.clone()).collect();
            let entry = map.entry(key).or_default();
            if keep_typed && !entry.contains(from) {
                entry.insert(0, from.clone());
            }
            for phrase in to {
                if !entry.contains(phrase) {
                    entry.push(phrase.clone());
                }
            }
        };
        for rule in rules {
            let rule = rule.trim();
            if rule.is_empty() || rule.starts_with('#') {
                continue;
            }
            match rule.split_once("=>") {
                Some((from, to)) => {
                    let to = phrases(to);
                    for from in phrases(from) {
                        add(&from, &to, false);
                    }
                }
                None => {
                    let all = phrases(rule);
                    for from in &all {
                        add(from, &all, true);
                    }
                }
            }
        }
        let longest = map.keys().map(Vec::len).max().unwrap_or(0);
        Self { rules: map, longest }
    }

    /// Groups tokens into pieces, taking the longest rule that matches at
    /// each place.
    pub(crate) fn expand(&self, tokens: Vec<Token>) -> Vec<Piece> {
        let mut pieces = Vec::with_capacity(tokens.len());
        let mut at = 0;
        while at < tokens.len() {
            let found = (1..=self.longest.min(tokens.len() - at)).rev().find_map(|length| {
                let phrase: Vec<String> = tokens[at..at + length].iter().map(|t| t.text.clone()).collect();
                self.rules.get(&phrase).map(|alternatives| (length, alternatives.clone()))
            });
            let position = tokens[at].position;
            match found {
                Some((length, alternatives)) => {
                    pieces.push(Piece::Any { position, alternatives });
                    at += length;
                }
                None => {
                    pieces.push(Piece::Word { position, text: tokens[at].text.clone() });
                    at += 1;
                }
            }
        }
        pieces
    }
}
