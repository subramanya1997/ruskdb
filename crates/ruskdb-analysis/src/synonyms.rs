//! Synonyms, applied to queries.
//!
//! Rules are in Solr's format: `a, b c, d` makes the three interchangeable;
//! `a, b => c` replaces `a` or `b` with `c`. Either side may be several
//! words. Rules that analyze to nothing are skipped.

use std::collections::HashMap;

use ruskdb_common::Result;

use crate::options::Options;
use crate::{Analyzer, Token, bad, bad_rule};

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
    /// Any one of these, for something typed that takes up `length` places.
    /// The first is what was typed, unless a rule replaced it.
    Any { position: usize, length: usize, alternatives: Vec<Phrase> },
}

pub struct SynonymMap {
    /// Analyzed words to the ways they may also be written.
    rules: HashMap<Vec<String>, Vec<Phrase>>,
    /// Longest key, in words.
    longest: usize,
}

/// One line of a list of synonyms, as it was written.
pub(crate) enum Rule {
    /// Any of these for any other.
    Same(Vec<String>),
    /// The second list in place of any of the first.
    Replace(Vec<String>, Vec<String>),
}

/// The rules of a filter. An index that exists is opened whatever they are
/// like; for a new one a mistake is an error.
pub(crate) fn rules(name: &str, options: &Options<'_>, strict: bool) -> Result<Vec<Rule>> {
    let Some(lines) = options.list("synonyms") else {
        if !strict {
            return Ok(Vec::new());
        }
        options.no_file("synonyms_path")?;
        return Err(bad(match options.has("synonyms_set") {
            true => {
                format!("filter [{name}]: [synonyms_set] is not supported; put the rules into [synonyms]")
            }
            false => "synonym requires either `synonyms`, `synonyms_set` or `synonyms_path` to be configured"
                .into(),
        }));
    };
    let expand = options.flag("expand", true)?;
    let same = |list: Vec<String>| match (expand, list.first()) {
        (false, Some(first)) => Rule::Replace(list.clone(), vec![first.clone()]),
        _ => Rule::Same(list),
    };
    if options.text("format").as_deref() == Some("wordnet") {
        return Ok(wordnet(name, &lines)?.into_iter().map(same).collect());
    }
    let mut rules = Vec::new();
    for (number, line) in lines.iter().map(|line| line.trim()).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let sides = split(line, "=>");
        let list =
            |side: &str| -> Vec<String> { split(side, ",").iter().map(|term| unescape(term)).collect() };
        rules.push(match sides.as_slice() {
            [from, to] => Rule::Replace(list(from), list(to)),
            [from, to, ..] if !strict => Rule::Replace(list(from), list(to)),
            [_, _, ..] => {
                let cause = "more than one explicit mapping specified on the same line";
                return Err(bad_rule(name, number + 1, cause));
            }
            _ => same(list(line)),
        });
    }
    Ok(rules)
}

/// Cuts at every separator that has no backslash before it, and leaves out
/// empty parts.
fn split<'a>(text: &'a str, separator: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < text.len() {
        if text[at..].starts_with(separator) {
            parts.push(&text[start..at]);
            at += separator.len();
            start = at;
            continue;
        }
        let mut chars = text[at..].chars();
        let c = chars.next().map_or(0, char::len_utf8);
        let escaped = if text[at..].starts_with('\\') { chars.next().map_or(0, char::len_utf8) } else { 0 };
        at += c + escaped;
    }
    parts.push(&text[start..]);
    parts.retain(|part| !part.is_empty());
    parts
}

fn unescape(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    let mut chars = term.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' { chars.next().unwrap_or(c) } else { c });
    }
    out.trim().to_string()
}

/// Lines such as `s(100000001,1,'to wed',v,1,0).`: those with the same first
/// number are synonyms.
fn wordnet(name: &str, lines: &[String]) -> Result<Vec<Vec<String>>> {
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (number, line) in lines.iter().enumerate() {
        let parsed = || {
            let word = line.get(line.find('\'')? + 1..line.rfind('\'')?)?;
            Some((line.get(2..11)?, word.replace("''", "'")))
        };
        let (id, word) =
            parsed().ok_or_else(|| bad_rule(name, number + 1, format!("not a line of WordNet: {line}")))?;
        match groups.last_mut() {
            Some((last, words)) if *last == id => words.push(word),
            _ => groups.push((id, vec![word])),
        }
    }
    Ok(groups.into_iter().map(|(_, words)| words).filter(|words| words.len() > 1).collect())
}

impl SynonymMap {
    pub(crate) fn new(rules: &[Rule], analyzer: &Analyzer) -> Self {
        let analyze = |phrase: &String| -> Phrase {
            let tokens = analyzer.words(phrase);
            let first = tokens.first().map_or(0, |t| t.position);
            tokens.into_iter().map(|t| (t.position - first, t.text)).collect()
        };
        let phrases = |list: &[String]| -> Vec<Phrase> {
            list.iter().map(analyze).filter(|p| !p.is_empty() && p.len() <= MAX_PHRASE_WORDS).collect()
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
            match rule {
                Rule::Replace(from, to) => {
                    let to = phrases(to);
                    phrases(from).iter().for_each(|from| add(from, &to, false));
                }
                Rule::Same(all) => {
                    let all = phrases(all);
                    all.iter().for_each(|from| add(from, &all, true));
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
                    at += length;
                    let length = tokens[at - 1].position + 1 - position;
                    pieces.push(Piece::Any { position, length, alternatives });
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
