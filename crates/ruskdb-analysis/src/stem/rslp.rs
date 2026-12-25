//! The RSLP stemmers of Portuguese and Galician, whose rules are data files:
//! steps of rules, of which the first that fits is applied.
//!
//! A step reads `{ "name", least, whole, {"ending", ...}, rules };`: words
//! shorter than `least` and, if endings are given, words without one of them
//! skip it. With `whole` the exceptions of its rules are whole words, else
//! endings. A rule reads `{"ending", least, "replacement", {"exception",
//! ...}}`, where `least` is for what is left of the word.

use std::sync::LazyLock;

use super::{ends, is_any, replace};

struct Step {
    least: usize,
    whole: bool,
    endings: Vec<&'static str>,
    rules: Vec<Rule>,
}

struct Rule {
    ending: &'static str,
    least: usize,
    replacement: &'static str,
    exceptions: Vec<&'static str>,
}

/// The steps in the order of the file.
static PORTUGUESE: LazyLock<Vec<Step>> = LazyLock::new(|| read(include_str!("../../data/portuguese.rslp")));
static GALICIAN: LazyLock<Vec<Step>> = LazyLock::new(|| read(include_str!("../../data/galician.rslp")));

pub(super) fn portuguese(word: &mut Vec<char>) {
    let [plural, adverb, feminine, augmentative, noun, verb, vowel] = &PORTUGUESE[..] else { return };
    for step in [plural, adverb, feminine, augmentative] {
        step.apply(word);
    }
    if !noun.apply(word) && !verb.apply(word) {
        vowel.apply(word);
    }
    replace(
        word,
        &[
            ('a', "àáâãäå"),
            ('c', "ç"),
            ('e', "èéêë"),
            ('i', "ìíîï"),
            ('n', "ñ"),
            ('o', "òóôõö"),
            ('u', "ùúûü"),
            ('y', "ýÿ"),
        ],
    );
}

pub(super) fn portuguese_plural(word: &mut Vec<char>) {
    PORTUGUESE[0].apply(word);
}

pub(super) fn galician(word: &mut Vec<char>) {
    let [plural, unification, adverb, augmentative, noun, verb, vowel] = &GALICIAN[..] else { return };
    for step in [plural, unification, adverb] {
        step.apply(word);
    }
    while augmentative.apply(word) {}
    if !noun.apply(word) {
        verb.apply(word);
    }
    vowel.apply(word);
    replace(word, &[('a', "á"), ('e', "éê"), ('i', "í"), ('o', "ó"), ('u', "ú")]);
}

pub(super) fn galician_plural(word: &mut Vec<char>) {
    GALICIAN[0].apply(word);
}

impl Step {
    /// True if the word has another length now.
    fn apply(&self, word: &mut Vec<char>) -> bool {
        let length = word.len();
        if length < self.least || !self.endings.is_empty() && !super::ends_in_any(word, &self.endings) {
            return false;
        }
        let Some(rule) = self.rules.iter().find(|rule| rule.fits(word, self.whole)) else { return false };
        word.truncate(length - rule.ending.chars().count());
        word.extend(rule.replacement.chars());
        word.len() != length
    }
}

impl Rule {
    fn fits(&self, word: &[char], whole: bool) -> bool {
        ends(word, self.ending)
            && word.len() >= self.ending.chars().count() + self.least
            && !if whole {
                is_any(word, &self.exceptions)
            } else {
                super::ends_in_any(word, &self.exceptions)
            }
    }
}

fn read(text: &'static str) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut parts =
        text.lines().filter(|line| !line.trim_start().starts_with('#')).flat_map(parts).peekable();
    while parts.next() == Some("{") {
        let _name = parts.next();
        let least: usize = number(parts.next());
        let whole = number(parts.next()) == 1;
        parts.next();
        let endings = parts.by_ref().take_while(|part| *part != "}").collect();
        let mut rules = Vec::new();
        while parts.next() == Some("{") {
            let ending = parts.next().unwrap_or_default();
            let least = number(parts.next());
            let replacement = parts.next_if(|part| !matches!(*part, "{" | "}")).unwrap_or_default();
            let mut exceptions = Vec::new();
            if parts.next() == Some("{") {
                exceptions.extend(parts.by_ref().take_while(|part| *part != "}"));
                parts.next();
            }
            rules.push(Rule { ending, least, replacement, exceptions });
        }
        let shortest = rules.iter().map(|rule| rule.least + rule.ending.chars().count()).min();
        steps.push(Step {
            least: if least == 0 { shortest.unwrap_or(0) } else { least },
            whole,
            endings,
            rules,
        });
    }
    steps
}

fn number(part: Option<&str>) -> usize {
    part.and_then(|part| part.parse().ok()).unwrap_or(0)
}

/// The braces, strings and numbers of a line.
fn parts(line: &'static str) -> impl Iterator<Item = &'static str> {
    let mut rest = line;
    std::iter::from_fn(move || {
        rest = rest.trim_start_matches([' ', '\t', ',', ';']);
        let length = match rest.chars().next()? {
            '{' | '}' => 1,
            '"' => {
                let (string, after) = rest[1..].split_once('"')?;
                rest = after;
                return Some(string);
            }
            _ => rest.find([' ', '\t', ',', '}']).unwrap_or(rest.len()),
        };
        let (part, after) = rest.split_at(length);
        rest = after;
        Some(part)
    })
}
