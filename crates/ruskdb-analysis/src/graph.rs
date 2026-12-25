//! Tokens as a graph: synonyms put next to what was typed, and the filter
//! that makes a plain list of it again.
//!
//! This is what `_analyze` shows. Queries expand synonyms in their own way
//! (see `synonyms`), and an index holds none.

use std::collections::HashMap;

use ruskdb_common::Result;

use crate::options::Options;
use crate::registry::{Parts, Place};
use crate::synonyms::{self, Rule};
use crate::{Kind, Token, Tokens, bad, bad_rule};

pub(crate) struct Synonyms {
    /// Whether longer synonyms get positions of their own.
    graph: bool,
    rules: HashMap<Vec<String>, Alternatives>,
    /// Longest key, in words.
    longest: usize,
}

#[derive(Default)]
struct Alternatives {
    phrases: Vec<Vec<String>>,
    /// Whether what was typed stays.
    keep_typed: bool,
}

/// Filters that make several tokens of one, which a rule cannot follow.
fn unfit_for_rules(kind: &str) -> bool {
    matches!(
        kind,
        "common_grams"
            | "edge_ngram"
            | "fingerprint"
            | "keyword_repeat"
            | "multiplexer"
            | "ngram"
            | "shingle"
            | "word_delimiter"
            | "word_delimiter_graph"
    )
}

impl Synonyms {
    pub(crate) fn build(
        kind: &str,
        name: &str,
        options: &Options<'_>,
        place: &Place<'_>,
        strict: bool,
    ) -> Result<Self> {
        let rules = synonyms::rules(name, options, strict)?;
        if let Some(filter) = place.before.filters.iter().find(|filter| unfit_for_rules(filter.part.kind()))
            && strict
        {
            return Err(bad(format!("Token filter [{}] cannot be used to parse synonyms", filter.name)));
        }
        let lenient = !strict || options.flag("lenient", false)?;
        let mut map: HashMap<Vec<String>, Alternatives> = HashMap::new();
        for (line, rule) in rules.iter().enumerate() {
            // A phrase that cannot be used takes only itself out of a lenient list.
            let phrases = |list: &[String]| -> Result<Vec<Vec<String>>> {
                let words = list.iter().map(|phrase| words_of(phrase, place.before));
                match lenient {
                    true => Ok(words.filter_map(Result::ok).collect()),
                    false => words.collect(),
                }
            };
            let context = |e| bad_rule(name, line + 1, e);
            let (from, to, keep_typed) = match rule {
                Rule::Same(all) => (phrases(all).map_err(context)?, None, true),
                Rule::Replace(from, to) => {
                    (phrases(from).map_err(context)?, Some(phrases(to).map_err(context)?), false)
                }
            };
            for (i, key) in from.iter().enumerate() {
                let others = match &to {
                    Some(to) => to.clone(),
                    None => {
                        from.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| p.clone()).collect()
                    }
                };
                if others.is_empty() {
                    continue;
                }
                let entry = map.entry(key.clone()).or_default();
                entry.keep_typed |= keep_typed;
                for phrase in others {
                    if !entry.phrases.contains(&phrase) {
                        entry.phrases.push(phrase);
                    }
                }
            }
        }
        let longest = map.keys().map(Vec::len).max().unwrap_or(0);
        Ok(Self { graph: kind == "synonym_graph", rules: map, longest })
    }

    pub(crate) fn apply(&self, tokens: Tokens) -> Tokens {
        match self.graph {
            true => self.as_graph(tokens),
            false => self.as_list(tokens),
        }
    }

    /// The longest rule that begins with the first of these tokens.
    fn find(&self, tokens: &[Token]) -> Option<(usize, &Alternatives)> {
        let words: Vec<String> = tokens.iter().take(self.longest).map(|token| token.text.clone()).collect();
        (1..=words.len()).rev().find_map(|n| self.rules.get(&words[..n]).map(|found| (n, found)))
    }

    /// Every alternative is a way through the graph, from where what was
    /// typed begins to where it ends.
    fn as_graph(&self, tokens: Tokens) -> Tokens {
        let list = &tokens.list;
        let dropped = tokens.end.saturating_sub(list.last().map_or(0, |last| last.position + 1));
        let mut out: Vec<Token> = Vec::with_capacity(list.len());
        // One past the position of the last token, and where the next begins.
        let (mut last, mut next) = (0, 0);
        let mut at = 0;
        while at < list.len() {
            let Some((count, found)) = self.find(&list[at..]) else {
                last += list[at].position + 1 - before(list, at);
                next = last - 1 + list[at].length as usize;
                out.push(Token { position: last - 1, ..list[at].clone() });
                at += 1;
                continue;
            };
            let typed = &list[at..at + count];
            let (start, end) = (typed[0].start, typed[count - 1].end);
            let mut ways: Vec<Vec<Token>> = Vec::with_capacity(found.phrases.len() + 1);
            for phrase in &found.phrases {
                let token = |word: &String| Token::new(word.clone(), 0, start, end, Kind::Synonym);
                ways.push(phrase.iter().map(token).collect());
            }
            if found.keep_typed {
                ways.push(typed.to_vec());
            }
            let first = next;
            next = first + 1 + ways.iter().map(|way| way.len() - 1).sum::<usize>();
            let mut inner = first + 1;
            let mut rest = Vec::new();
            for way in ways {
                let length = way.len();
                for (i, mut token) in way.into_iter().enumerate() {
                    token.position = if i == 0 { first } else { inner + i - 1 };
                    let to = if i + 1 == length { next } else { inner + i };
                    token.length = (to - token.position) as u32;
                    if i == 0 { out.push(token) } else { rest.push(token) }
                }
                inner += length - 1;
            }
            out.append(&mut rest);
            last = out.last().map_or(0, |token| token.position + 1);
            at += count;
        }
        Tokens { list: out, end: last + dropped, ..tokens }
    }

    /// The words of each alternative stand next to those typed, one by one,
    /// and next to what follows when there are more of them.
    fn as_list(&self, tokens: Tokens) -> Tokens {
        /// What to put in the place of one token.
        #[derive(Default)]
        struct Slot<'a> {
            replaced: bool,
            /// Words with the end of the text they are for, if not that of
            /// the token, and how many positions they stand for.
            words: Vec<(&'a str, Option<usize>, usize)>,
        }
        let list = &tokens.list;
        let dropped = tokens.end.saturating_sub(list.last().map_or(0, |last| last.position + 1));
        let mut slots: Vec<Slot<'_>> = Vec::with_capacity(list.len());
        slots.resize_with(list.len(), Slot::default);
        let mut at = 0;
        while at < list.len() {
            let Some((count, found)) = self.find(&list[at..]) else {
                at += 1;
                continue;
            };
            for phrase in &found.phrases {
                if slots.len() < at + phrase.len() {
                    slots.resize_with(at + phrase.len(), Slot::default);
                }
                let whole = (phrase.len() == 1).then(|| list[at + count - 1].end);
                let length = if phrase.len() == 1 && found.keep_typed { count } else { 1 };
                for (slot, word) in slots[at..].iter_mut().zip(phrase) {
                    slot.words.push((word, whole, length));
                }
            }
            slots[at..at + count].iter_mut().for_each(|slot| slot.replaced = !found.keep_typed);
            at += count;
        }
        let mut out: Vec<Token> = Vec::with_capacity(slots.len());
        // One past the position of the last token.
        let mut next = 0;
        for (i, slot) in slots.iter().enumerate() {
            let typed = list.get(i).filter(|_| !slot.replaced);
            if let Some(token) = typed {
                next += token.position + 1 - before(list, i);
                out.push(Token { position: next - 1, ..token.clone() });
            } else if !slot.words.is_empty() {
                next += 1;
            }
            let Some(place) = list.get(i).or(list.last()) else { break };
            for (word, end, length) in &slot.words {
                let mut token = Token::new(
                    word.to_string(),
                    next - 1,
                    place.start,
                    end.unwrap_or(place.end),
                    Kind::Synonym,
                );
                token.length = *length as u32;
                out.push(token);
            }
        }
        Tokens { list: out, end: next + dropped, ..tokens }
    }
}

/// One past the position of the token before the one at `at`.
fn before(list: &[Token], at: usize) -> usize {
    at.checked_sub(1).map_or(0, |i| list[i].position + 1)
}

/// The words of one side of a rule, as the filters before leave them.
fn words_of(phrase: &str, before: &Parts) -> Result<Vec<String>> {
    let tokens = before.tokens_for_rules(phrase);
    let mut next = 0;
    let mut words = Vec::with_capacity(tokens.list.len());
    for token in tokens.list {
        let step = token.position + 1 - next;
        next = token.position + 1;
        if token.text.is_empty() {
            return Err(bad(format!("term: {phrase} analyzed to a zero-length token")));
        }
        if step != 1 {
            return Err(bad(format!(
                "term: {phrase} analyzed to a token ({}) with position increment != 1 (got: {step})",
                token.text
            )));
        }
        words.push(token.text);
    }
    match words.is_empty() {
        true => Err(bad(format!("term: {phrase} was completely eliminated by analyzer"))),
        false => Ok(words),
    }
}

/// A place between tokens of the graph.
struct Input {
    tokens: Vec<Token>,
    farthest: usize,
    nearest: usize,
    output: Option<usize>,
}

/// A place between tokens of the list. Several of the graph become one.
#[derive(Default)]
struct Output {
    inputs: Vec<usize>,
    start: Option<usize>,
    end: Option<usize>,
}

#[derive(Default)]
struct Flattener {
    inputs: Vec<Input>,
    outputs: Vec<Output>,
}

/// Gives up the exact places of longer alternatives, so that every token
/// is one step from the next: the only form an index can hold.
pub(crate) fn flatten(tokens: Tokens) -> Tokens {
    let dropped = tokens.end.saturating_sub(tokens.list.last().map_or(0, |last| last.position + 1));
    let mut graph = Flattener::default();
    graph.input(0).output = Some(0);
    graph.output(0).inputs.push(0);
    graph.output(0).start = Some(0);
    let mut before = 0;
    for token in tokens.list {
        let step = token.position + 1 - before;
        before = token.position + 1;
        graph.add(token, step);
    }
    let list = graph.finish();
    Tokens { end: list.last().map_or(0, |last| last.position + 1) + dropped, list, ..tokens }
}

impl Flattener {
    fn input(&mut self, at: usize) -> &mut Input {
        while self.inputs.len() <= at {
            self.inputs.push(Input { tokens: Vec::new(), farthest: 0, nearest: usize::MAX, output: None });
        }
        &mut self.inputs[at]
    }

    fn output(&mut self, at: usize) -> &mut Output {
        if self.outputs.len() <= at {
            self.outputs.resize_with(at + 1, Output::default);
        }
        &mut self.outputs[at]
    }

    fn add(&mut self, token: Token, step: usize) {
        let from = token.position;
        let to = from + token.length as usize;
        let place = match self.input(from).output {
            None => self.after_hole(from, token.start, step),
            Some(place) => {
                // A place reached over a hole belongs further on.
                let back = from.checked_sub(step).filter(|_| step > 1).map(|back| &self.inputs[back]);
                let moved = back.is_some_and(|back| {
                    back.output.is_some_and(|output| place <= output + 1) && back.nearest != from
                });
                match moved {
                    true => {
                        self.output(place).inputs.retain(|input| *input != from);
                        let end = self.output(place).end;
                        self.input(from).output = None;
                        let place = self.after_hole(from, token.start, step);
                        self.output(place).end = end;
                        place
                    }
                    false => {
                        let output = self.output(place);
                        output.start = output.start.max(Some(token.start));
                        place
                    }
                }
            }
        };
        let end = token.end;
        let input = self.input(from);
        input.tokens.push(token);
        input.farthest = input.farthest.max(to);
        input.nearest = input.nearest.min(to);
        let mut target = self.input(to).output;
        if target.is_none_or(|target| place + 1 > target) {
            if let Some(target) = target {
                self.output(target).inputs.retain(|input| *input != to);
            }
            self.output(place + 1).inputs.push(to);
            target = Some(place + 1);
            self.input(to).output = target;
        }
        let output = self.output(target.unwrap_or_default());
        output.end = Some(output.end.map_or(end, |known| known.min(end)));
    }

    fn after_hole(&mut self, from: usize, start: usize, step: usize) -> usize {
        let place = match from.checked_sub(step) {
            None => self.outputs.len(),
            Some(back) => match self.input(back).nearest {
                nearest if nearest < from => self.input(nearest).output.map_or(0, |output| output + 1),
                _ => self.outputs.len() - 1,
            },
        };
        self.input(from).output = Some(place);
        let output = self.output(place);
        output.start = output.start.max(Some(start));
        output.inputs.push(from);
        place
    }

    fn finish(mut self) -> Vec<Token> {
        let mut list = Vec::new();
        let mut last_start = 0;
        for place in 0..self.outputs.len() {
            let start = self.outputs[place].start;
            for input in std::mem::take(&mut self.outputs[place].inputs) {
                for mut token in std::mem::take(&mut self.inputs[input].tokens) {
                    let to = self.inputs[token.position + token.length as usize].output.unwrap_or(place + 1);
                    token.position = place;
                    token.length = to.saturating_sub(place).max(1) as u32;
                    token.start = start.unwrap_or(0).max(last_start);
                    token.end = self.outputs[to].end.unwrap_or(0).max(token.start);
                    last_start = token.start;
                    list.push(token);
                }
            }
        }
        list
    }
}
