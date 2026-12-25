//! Synonyms, applied to queries.
//!
//! Rules are in Solr's format: `a, b c, d` makes the three interchangeable;
//! `a, b => c` replaces `a` or `b` with `c`. Either side may be several
//! words. Rules that analyze to nothing are skipped.
//!
//! They stand in the settings of an index, or in sets that are kept apart
//! from it and are given to a [`Registry`](crate::Registry) by name.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use ruskdb_common::{AnalysisConfig, Error, Problem, Result, SynonymRules};
use serde_json::Value;

use crate::options::Options;
use crate::registry::{is_custom, kind_of, name_of, named_or_inline};
use crate::{Analyzer, Token, bad, bad_rule, filters};

/// Longest phrase, in words, there may be in a rule.
pub(crate) const MAX_PHRASE_WORDS: usize = 256;

/// Sets one filter may name.
const MAX_SETS: usize = 100;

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

/// The rules of the sets of synonyms an index names. One that is not in here
/// does not exist.
#[derive(Clone, Default)]
pub struct SynonymSets {
    sets: BTreeMap<String, SynonymSet>,
    shelf: Option<Arc<dyn Shelf>>,
}

#[derive(Clone)]
struct SynonymSet {
    /// Tells these rules from all others.
    key: String,
    rules: Arc<SynonymRules>,
}

/// Where what is made of sets is kept, as many indexes may use the same.
pub trait Shelf: Send + Sync {
    fn get_or_make(&self, key: String, make: &mut dyn FnMut() -> Arc<SynonymMap>) -> Arc<SynonymMap>;
}

impl SynonymSets {
    /// Adds a set. Sets with the same `key` have the same rules.
    pub fn insert(&mut self, name: String, key: String, rules: Arc<SynonymRules>) {
        self.sets.insert(name, SynonymSet { key, rules });
    }

    pub fn keep_on(&mut self, shelf: Arc<dyn Shelf>) {
        self.shelf = Some(shelf);
    }

    pub(crate) fn shelf(&self) -> Option<&Arc<dyn Shelf>> {
        self.shelf.as_ref()
    }

    /// What tells the rules of these sets from others.
    pub(crate) fn keys(&self, names: &[String]) -> Vec<Option<&str>> {
        names.iter().map(|name| self.sets.get(name).map(|set| set.key.as_str())).collect()
    }
}

/// Where a filter has its rules from.
pub(crate) enum Source {
    Inline(Vec<String>),
    Sets(Vec<String>),
}

impl Source {
    pub(crate) fn of(options: &Options<'_>) -> Result<Option<Self>> {
        if let Some(lines) = options.list("synonyms") {
            return Ok(Some(Self::Inline(lines)));
        }
        let Some(mut names) = options.list("synonyms_set") else { return Ok(None) };
        names.retain(|name| !name.is_empty());
        if names.len() > MAX_SETS {
            let reason = format!("At most {MAX_SETS} synonym sets may be specified in [synonyms_set]");
            return Err(bad(reason));
        }
        Ok(Some(Self::Sets(names)))
    }
}

/// Whether a filter of synonyms may change while an index is open, and so
/// has no say in how documents are indexed.
fn is_updateable(options: &Options<'_>) -> Result<bool> {
    options.flag("updateable", false)
}

/// Whether a filter leaves out what it cannot use.
pub(crate) fn is_lenient(options: &Options<'_>) -> Result<bool> {
    options.flag("lenient", is_updateable(options)?)
}

/// The sets of synonyms that the analyzers of an index name, each with these
/// analyzers.
pub fn sets_in(config: &AnalysisConfig) -> BTreeMap<String, BTreeSet<String>> {
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    each_filter(config, |analyzer, _, options| {
        if let Ok(Some(Source::Sets(names))) = Source::of(options) {
            for name in names {
                found.entry(name).or_default().insert(analyzer.to_string());
            }
        }
    });
    found
}

/// The analyzers of an index that are for searches only, with the filters
/// that make them so.
pub fn for_searches_only(config: &AnalysisConfig) -> BTreeMap<String, Vec<String>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    each_filter(config, |analyzer, filter, options| {
        if is_updateable(options).unwrap_or(false) {
            found.entry(analyzer.to_string()).or_default().push(filter.to_string());
        }
    });
    found
}

/// The analyzers with synonyms from sets that take nothing but what they can
/// use.
pub(crate) fn exacting(config: &AnalysisConfig) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    each_filter(config, |analyzer, _, options| {
        let from_sets = matches!(Source::of(options), Ok(Some(Source::Sets(_))));
        if from_sets && !is_lenient(options).unwrap_or(true) {
            found.insert(analyzer.to_string());
        }
    });
    found
}

/// Whether an index cannot be used unless all its sets of synonyms are there,
/// and every rule in them means something.
pub fn needs_all_of_sets(config: &AnalysisConfig) -> bool {
    !exacting(config).is_empty()
}

/// The sets of synonyms that filters name, which are given by the names they
/// have in an index or by their definitions.
pub fn sets_of_filters(config: &AnalysisConfig, items: &[Value]) -> BTreeSet<String> {
    let sets = items.iter().filter_map(|item| {
        let (name, inline) = name_of(item);
        let def = inline.or_else(|| config.filter.get(&name));
        match Source::of(&Options::new(def)) {
            Ok(Some(Source::Sets(names))) if filters::is_synonym(kind_of(&name, def)) => Some(names),
            _ => None,
        }
    });
    sets.flatten().collect()
}

/// Where the filters of synonyms of an index have their rules from, whether
/// or not an analyzer uses them.
#[derive(Debug, Default, PartialEq)]
pub struct SynonymSources {
    /// Filters that say themselves what their rules are.
    pub inline: usize,
    pub paths: BTreeSet<String>,
    pub sets: BTreeSet<String>,
    /// Analyzers with more than one filter of type `synonym_graph`.
    pub with_several_graphs: usize,
}

impl SynonymSources {
    pub fn of(config: &AnalysisConfig) -> Self {
        let mut found = Self::default();
        for (_, def) in
            config.filter.iter().filter(|(name, def)| filters::is_synonym(kind_of(name, Some(def))))
        {
            let options = Options::new(Some(def));
            match Source::of(&options) {
                Ok(Some(Source::Inline(_))) => found.inline += 1,
                Ok(Some(Source::Sets(names))) => found.sets.extend(names),
                _ => found.paths.extend(options.text("synonyms_path")),
            }
        }
        let is_graph = |item: &Value| {
            let (name, inline) = name_of(item);
            kind_of(&name, inline.or_else(|| config.filter.get(&name))) == "synonym_graph"
        };
        let graphs =
            |def: &&Value| named_or_inline(def, "filter").iter().filter(|item| is_graph(item)).count();
        found.with_several_graphs = config.analyzer.values().filter(|def| graphs(def) > 1).count();
        found
    }
}

/// Goes through the filters of synonyms that analyzers use.
fn each_filter(config: &AnalysisConfig, mut see: impl FnMut(&str, &str, &Options<'_>)) {
    for (analyzer, def) in config.analyzer.iter().filter(|(_, def)| is_custom(def)) {
        for item in named_or_inline(def, "filter") {
            let (name, inline) = name_of(&item);
            let def = inline.or_else(|| config.filter.get(&name));
            if filters::is_synonym(kind_of(&name, def)) {
                see(analyzer, &name, &Options::new(def));
            }
        }
    }
}

/// One line of a list of synonyms, as it was written.
pub(crate) enum Rule {
    /// Any of these for any other.
    Same(Vec<String>),
    /// The second list in place of any of the first.
    Replace(Vec<String>, Vec<String>),
}

/// The rules of a filter.
#[derive(Default)]
pub(crate) struct Rules {
    /// Each with the number of its line.
    pub(crate) list: Vec<(usize, Rule)>,
    /// Where they stand, for messages.
    pub(crate) place: String,
}

/// The rules of a filter. An index that exists is opened whatever they are
/// like; for a new one a mistake is an error. Without `sets` it is left open
/// what is in them.
pub(crate) fn rules(
    name: &str,
    options: &Options<'_>,
    strict: bool,
    sets: Option<&SynonymSets>,
) -> Result<Rules> {
    let source = Source::of(options)?;
    let expand = options.flag("expand", true)?;
    let lenient = is_lenient(options).or_else(|error| if strict { Err(error) } else { Ok(true) })?;
    let mut place = format!("'{name}' analyzer settings");
    let lines: Vec<&str> = match &source {
        Some(Source::Inline(lines)) => lines.iter().map(String::as_str).collect(),
        Some(Source::Sets(names)) => {
            if strict && !is_updateable(options)? {
                return Err(bad(
                    "Can't apply [synonyms_set]! Loading synonyms from index is supported only for \
                                search time synonyms!",
                ));
            }
            place = format!("[{}] synonyms_sets", names.join(", "));
            let Some(sets) = sets else { return Ok(Rules::default()) };
            let missing: Vec<&str> =
                names.iter().map(String::as_str).filter(|name| !sets.sets.contains_key(*name)).collect();
            if !missing.is_empty() && !lenient {
                let reason = format!("synonyms sets [{}] not found", missing.join(", "));
                return Err(Problem::new(404, "resource_not_found_exception", reason).into());
            }
            let found = names.iter().filter_map(|name| sets.sets.get(name));
            let mut rules: Vec<_> = found.flat_map(|set| set.rules.iter()).collect();
            // By their ids, whichever set they are from.
            rules.sort_by_key(|(id, _)| *id);
            rules.into_iter().map(|(_, rule)| rule.as_str()).collect()
        }
        None if !strict => return Ok(Rules::default()),
        None => {
            options.no_file("synonyms_path")?;
            return Err(no_source());
        }
    };
    let same = |list: Vec<String>| match (expand, list.first()) {
        (false, Some(first)) => Rule::Replace(list.clone(), vec![first.clone()]),
        _ => Rule::Same(list),
    };
    if options.text("format").as_deref() == Some("wordnet") {
        let list = wordnet(&place, &lines)?.into_iter().enumerate();
        return Ok(Rules { list: list.map(|(n, words)| (n + 1, same(words))).collect(), place });
    }
    let mut list = Vec::new();
    for (number, line) in lines.iter().map(|line| line.trim()).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let sides = split(line, "=>");
        let terms =
            |side: &str| -> Vec<String> { split(side, ",").iter().map(|term| unescape(term)).collect() };
        let rule = match sides.as_slice() {
            [from, to] => Rule::Replace(terms(from), terms(to)),
            [from, to, ..] if !strict => Rule::Replace(terms(from), terms(to)),
            [_, _, ..] => {
                let cause = "more than one explicit mapping specified on the same line";
                return Err(bad_rule(&place, number + 1, cause));
            }
            _ => same(terms(line)),
        };
        list.push((number + 1, rule));
    }
    Ok(Rules { list, place })
}

fn no_source() -> Error {
    bad("synonym requires either `synonyms`, `synonyms_set` or `synonyms_path` to be configured")
}

/// Refuses a filter that no analyzer uses only if it says nothing about where
/// its rules are.
pub(crate) fn check_unused(options: &Options<'_>) -> Result<()> {
    let is_text = |key: &str| matches!(options.value(key), Some(value) if !value.is_object());
    match ["synonyms", "synonyms_set", "synonyms_path"].into_iter().any(is_text) {
        true => Ok(()),
        false => Err(no_source()),
    }
}

/// Why something cannot be a rule of a set, if it cannot.
pub fn mistake_in_rule(rule: &str) -> Option<String> {
    if rule.is_empty() {
        return Some("[synonyms] field can't be empty".into());
    }
    let sides = split(rule, "=>");
    let sides = match sides.len() {
        3.. => {
            return Some(format!(
                "More than one explicit mapping specified in the same synonyms rule: [{rule}]"
            ));
        }
        2 => sides,
        _ => vec![rule],
    };
    // Whatever is not above a space counts as one.
    let is_blank = |term: &str| term.chars().all(|c| c <= ' ');
    let mut terms = sides.iter().flat_map(|side| split(side, ","));
    terms.any(is_blank).then(|| format!("Incorrect syntax for [synonyms]: [{rule}]"))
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
fn wordnet(place: &str, lines: &[&str]) -> Result<Vec<Vec<String>>> {
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (number, line) in lines.iter().enumerate() {
        let parsed = || {
            let word = line.get(line.find('\'')? + 1..line.rfind('\'')?)?;
            Some((line.get(2..11)?, word.replace("''", "'")))
        };
        let (id, word) =
            parsed().ok_or_else(|| bad_rule(place, number + 1, format!("not a line of WordNet: {line}")))?;
        match groups.last_mut() {
            Some((last, words)) if *last == id => words.push(word),
            _ => groups.push((id, vec![word])),
        }
    }
    Ok(groups.into_iter().map(|(_, words)| words).filter(|words| words.len() > 1).collect())
}

/// A word of a phrase in a [`RuleMap`]: its number, and its place in the
/// phrase.
type Placed = (u32, u32);

/// What a rule says about the phrase that led to it.
#[derive(Clone, Copy)]
struct Use {
    group: u32,
    /// The number of the phrase itself, if it is one of the group: it stays,
    /// and the others are added.
    own: Option<u32>,
}

/// Where words that begin a rule have led to.
#[derive(Default)]
struct Step {
    /// The rules for exactly these words.
    uses: Vec<Use>,
    /// Words in the groups of these rules together.
    words: usize,
}

/// Rules by the words they are for. The phrases of a rule are kept once,
/// however many of them stand for each other.
#[derive(Default)]
pub(crate) struct RuleMap {
    numbers: HashMap<Arc<str>, u32>,
    texts: Vec<Arc<str>>,
    /// From a step and a word to the next step. The first is number 0.
    next: HashMap<(u32, u32), u32>,
    steps: Vec<Step>,
    placed: Vec<Placed>,
    /// Where each phrase ends in `placed`.
    phrases: Vec<u32>,
    /// Where each group ends in `phrases`.
    groups: Vec<u32>,
}

impl RuleMap {
    fn number(&mut self, word: &str) -> u32 {
        if let Some(number) = self.numbers.get(word) {
            return *number;
        }
        let (text, number) = (Arc::<str>::from(word), self.texts.len() as u32);
        self.texts.push(text.clone());
        self.numbers.insert(text, number);
        number
    }

    fn phrase(&self, number: u32) -> &[Placed] {
        let begin = number.checked_sub(1).map_or(0, |before| self.phrases[before as usize]);
        &self.placed[begin as usize..self.phrases[number as usize] as usize]
    }

    fn phrases_of(&self, group: u32) -> std::ops::Range<u32> {
        let begin = group.checked_sub(1).map_or(0, |before| self.groups[before as usize]);
        begin..self.groups[group as usize]
    }

    /// Makes a phrase lead to a group of so many words.
    fn lead(&mut self, words: Vec<u32>, to: Use, size: usize) {
        if self.steps.is_empty() {
            self.steps.push(Step::default());
        }
        let mut at = 0;
        for word in words {
            let new = self.steps.len() as u32;
            at = *self.next.entry((at, word)).or_insert(new);
            if at == new {
                self.steps.push(Step::default());
            }
        }
        let step = &mut self.steps[at as usize];
        step.uses.push(to);
        step.words += size;
    }

    /// Adds a rule: each phrase of `from` may also be written like any other
    /// of them, or is written like one of `to` instead.
    pub(crate) fn add(&mut self, from: &[Phrase], to: Option<&[Phrase]>) {
        let group = to.unwrap_or(from);
        if group.is_empty() || (to.is_none() && group.len() < 2) {
            return;
        }
        let (first, before) = (self.phrases.len() as u32, self.placed.len());
        for phrase in group {
            let placed = phrase.iter().map(|(place, word)| (self.number(word), *place as u32));
            let placed: Vec<Placed> = placed.collect();
            self.placed.extend(placed);
            self.phrases.push(self.placed.len() as u32);
        }
        let size = self.placed.len() - before;
        let group = self.groups.len() as u32;
        self.groups.push(self.phrases.len() as u32);
        for (n, phrase) in from.iter().enumerate() {
            let words = phrase.iter().map(|(_, word)| self.number(word)).collect();
            let own = to.is_none().then_some(first + n as u32);
            self.lead(words, Use { group, own }, size);
        }
    }

    /// The longest rule for the words that `tokens` begin with, and how many
    /// these are.
    pub(crate) fn find(&self, tokens: &[Token]) -> Option<(usize, Found<'_>)> {
        let (mut at, mut found) = (0, None);
        for (n, token) in tokens.iter().enumerate() {
            let Some(word) = self.numbers.get(token.text.as_str()) else { break };
            let Some(next) = self.next.get(&(at, *word)) else { break };
            at = *next;
            let step = &self.steps[at as usize];
            if !step.uses.is_empty() {
                found = Some((n + 1, Found { rules: self, step }));
            }
        }
        found
    }

    /// Roughly how much memory it takes.
    fn bytes(&self) -> usize {
        let texts: usize = self.texts.iter().map(|text| text.len() + 80).sum();
        let uses: usize = self.steps.iter().map(|step| size_of::<Step>() + step.uses.len() * 12).sum();
        texts
            + uses
            + self.next.len() * 24
            + self.placed.len() * 8
            + (self.phrases.len() + self.groups.len()) * 4
    }
}

/// What the rules say about some words.
#[derive(Clone, Copy)]
pub(crate) struct Found<'a> {
    rules: &'a RuleMap,
    step: &'a Step,
}

impl<'a> Found<'a> {
    /// How many words there are at most in all phrases together.
    pub(crate) fn words(&self) -> usize {
        self.step.words
    }

    /// Whether what was typed stays.
    pub(crate) fn keeps_typed(&self) -> bool {
        self.step.uses.iter().any(|rule| rule.own.is_some())
    }

    /// The phrases that were typed, as far as they are among those of a rule.
    fn typed(&self) -> impl Iterator<Item = &'a [Placed]> + use<'a> {
        let rules = self.rules;
        self.step.uses.iter().filter_map(|rule| rule.own).map(|own| rules.phrase(own))
    }

    fn others(&self) -> impl Iterator<Item = &'a [Placed]> + use<'a> {
        let rules = self.rules;
        self.step.uses.iter().flat_map(move |rule| {
            let phrases = rules.phrases_of(rule.group).filter(|phrase| Some(*phrase) != rule.own);
            phrases.map(|phrase| rules.phrase(phrase))
        })
    }

    /// The words of what stands for what was typed, or instead of it.
    pub(crate) fn phrases(&self) -> Vec<Vec<&'a str>> {
        let mut seen = HashSet::new();
        let texts = &self.rules.texts;
        let words = |phrase: &'a [Placed]| phrase.iter().map(|(word, _)| &*texts[*word as usize]).collect();
        self.others().filter(|phrase| seen.insert(*phrase)).map(words).collect()
    }

    /// All ways to write what was typed, beginning with that if it stays.
    fn alternatives(&self) -> Vec<Phrase> {
        let mut seen = HashSet::new();
        let texts = &self.rules.texts;
        let word = |(word, place): &Placed| (*place as usize, texts[*word as usize].to_string());
        let all = self.typed().chain(self.others()).filter(|phrase| seen.insert(*phrase));
        all.map(|phrase| phrase.iter().map(word).collect()).collect()
    }
}

/// The rules of an analyzer, for queries.
pub struct SynonymMap(RuleMap);

impl SynonymMap {
    pub(crate) fn new<'a>(rules: impl Iterator<Item = &'a Rule>, analyzer: &Analyzer) -> Self {
        let analyze = |phrase: &String| -> Phrase {
            let tokens = analyzer.words(phrase);
            let first = tokens.first().map_or(0, |t| t.position);
            tokens.into_iter().map(|t| (t.position - first, t.text)).collect()
        };
        let phrases = |list: &[String]| -> Vec<Phrase> {
            list.iter().map(analyze).filter(|p| !p.is_empty() && p.len() <= MAX_PHRASE_WORDS).collect()
        };
        let mut map = RuleMap::default();
        for rule in rules {
            match rule {
                Rule::Replace(from, to) => map.add(&phrases(from), Some(&phrases(to))),
                Rule::Same(all) => map.add(&phrases(all), None),
            }
        }
        Self(map)
    }

    /// Roughly how much memory it takes.
    pub fn bytes(&self) -> usize {
        self.0.bytes()
    }

    /// Groups tokens into pieces, taking the longest rule that matches at
    /// each place. Nothing if the rules add more than `most` words.
    pub(crate) fn expand(&self, tokens: Vec<Token>, most: usize) -> Option<Vec<Piece>> {
        let mut pieces = Vec::with_capacity(tokens.len());
        let (mut at, mut added) = (0, 0);
        while at < tokens.len() {
            let position = tokens[at].position;
            match self.0.find(&tokens[at..]) {
                Some((length, found)) => {
                    added += found.words();
                    if added > most {
                        return None;
                    }
                    at += length;
                    let length = tokens[at - 1].position + 1 - position;
                    pieces.push(Piece::Any { position, length, alternatives: found.alternatives() });
                }
                None => {
                    pieces.push(Piece::Word { position, text: tokens[at].text.clone() });
                    at += 1;
                }
            }
        }
        Some(pieces)
    }
}
