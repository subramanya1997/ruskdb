//! Text analysis: character filters, tokenizers, token filters and synonyms,
//! declared in index settings in Elasticsearch's shape.
//!
//! An analyzer turns text into tokens in three steps: character filters
//! rewrite the text, a tokenizer cuts it up, and token filters change, drop
//! or add tokens. Every token keeps the byte range of the original text it
//! came from, for highlighting.
//!
//! Synonyms are expanded when a query is analyzed, never when a document is
//! indexed, so editing a synonym list does not require rewriting splits.

mod addresses;
mod analyze;
mod builtin;
mod chars;
mod classic;
mod compounds;
mod delimiter;
mod english;
mod filters;
mod folding;
mod grams;
mod graph;
mod minhash;
mod normalize;
mod options;
mod patterns;
mod registry;
mod script;
mod stem;
mod stopwords;
mod synonyms;
mod tantivy_adapter;
mod tokenizers;
mod unicode;
mod words;

use std::sync::Arc;

use ruskdb_common::{Error, Problem};

pub use crate::analyze::{Analysis, Limits, Shown, Stage};
use crate::filters::Filter;
use crate::registry::Parts;
pub use crate::registry::{Custom, GramLimits, Registry};
pub use crate::synonyms::{Phrase, Piece, SynonymMap};
pub use crate::tantivy_adapter::TantivyAnalyzer;
use crate::tokenizers::Tokenizer;

/// Tokens longer than this are dropped: the index cannot hold them, and
/// nobody searches for them.
const MAX_TOKEN_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    /// Position in the token sequence; tokens that stand in the same place
    /// (a word and its prefixes) share one.
    pub position: usize,
    /// Byte range in the original text.
    pub start: usize,
    pub end: usize,
    /// How many positions the token takes up: a phrase stands for several.
    length: u32,
    kind: Kind,
    /// Stemmers leave such a token alone.
    keyword: bool,
    /// Bytes some filters attach. Only `_analyze` shows them.
    payload: Option<Box<[u8]>>,
}

impl Token {
    pub(crate) fn new(text: String, position: usize, start: usize, end: usize, kind: Kind) -> Self {
        Self { text, position, start, end, length: 1, kind, keyword: false, payload: None }
    }

    /// Whether it is made of several words that follow each other.
    pub fn joins_words(&self) -> bool {
        self.kind == Kind::Shingle
    }

    /// Another text at the same place.
    pub(crate) fn with_text(&self, text: impl Into<String>) -> Self {
        Self { text: text.into(), payload: self.payload.clone(), ..*self }
    }
}

/// What sort of token it is, as `_analyze` names it. Some filters go by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    AlphaNum,
    Num,
    SoutheastAsian,
    Ideographic,
    Hiragana,
    Katakana,
    Hangul,
    Emoji,
    Url,
    Email,
    Apostrophe,
    Acronym,
    Company,
    Host,
    Cj,
    Single,
    Double,
    Shingle,
    Gram,
    Synonym,
    Fingerprint,
    MinHash,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Word => "word",
            Kind::AlphaNum => "<ALPHANUM>",
            Kind::Num => "<NUM>",
            Kind::SoutheastAsian => "<SOUTHEAST_ASIAN>",
            Kind::Ideographic => "<IDEOGRAPHIC>",
            Kind::Hiragana => "<HIRAGANA>",
            Kind::Katakana => "<KATAKANA>",
            Kind::Hangul => "<HANGUL>",
            Kind::Emoji => "<EMOJI>",
            Kind::Url => "<URL>",
            Kind::Email => "<EMAIL>",
            Kind::Apostrophe => "<APOSTROPHE>",
            Kind::Acronym => "<ACRONYM>",
            Kind::Company => "<COMPANY>",
            Kind::Host => "<HOST>",
            Kind::Cj => "<CJ>",
            Kind::Single => "<SINGLE>",
            Kind::Double => "<DOUBLE>",
            Kind::Shingle => "shingle",
            Kind::Gram => "gram",
            Kind::Synonym => "SYNONYM",
            Kind::Fingerprint => "fingerprint",
            Kind::MinHash => "MIN_HASH",
        }
    }
}

/// The tokens of one text.
#[derive(Default)]
pub(crate) struct Tokens {
    pub(crate) list: Vec<Token>,
    /// Number of positions, with those of words dropped from the end.
    pub(crate) end: usize,
    /// Length of the text they are from, in bytes.
    pub(crate) size: usize,
    /// Something a filter could not make sense of. An index goes on without
    /// it, as it only concerns what an index does not store.
    pub(crate) problem: Option<String>,
    /// For each byte of the text, its place in the text before the character
    /// filters, in UTF-16 units. Only there if a filter asks for it.
    pub(crate) offsets: Option<Arc<Vec<usize>>>,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidRequest(msg.into())
}

/// An error of a rule, given as the number of its line.
fn bad_rule(filter: &str, line: usize, cause: impl std::fmt::Display) -> Error {
    let cause = Problem::bad("illegal_argument_exception", cause.to_string());
    let rule = Problem::bad("parse_exception", format!("Invalid synonym rule at line {line}")).because(cause);
    let reason = format!("failed to build synonyms from ['{filter}' analyzer settings]");
    Problem::bad("illegal_argument_exception", reason).because(rule).into()
}

/// No such part. The caller knows where the name stands, and says so.
fn not_found(what: &str) -> Error {
    Error::NotFound(what.to_string())
}

/// What an analyzer's last filter adds to each word. An index does not
/// store these extra tokens: they can be answered from the words and their
/// positions, which costs a fraction of the space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expansion {
    /// Phrases of `min` to `max` adjacent words, with or without the words
    /// themselves.
    Shingle { min: usize, max: usize, unigrams: bool },
    /// The first `min` to `max` characters of each word.
    Prefix { min: usize, max: usize },
}

/// A part of an analyzer and the name it goes by.
pub(crate) struct Named<T> {
    pub(crate) name: String,
    pub(crate) part: T,
}

struct Inner {
    parts: Parts,
    /// The filters an index runs: neither the synonyms nor a final shingle
    /// or edge n-gram filter.
    indexed: Vec<Arc<Filter>>,
    expansion: Option<(Expansion, Arc<Filter>)>,
    synonyms: Option<SynonymMap>,
    /// Two analyzers with the same identity give the same words.
    identity: String,
    /// Positions left between the values of an array.
    value_gap: usize,
    /// See `Tokens::offsets`.
    reads_offsets: bool,
    /// Whether an index or a request put it together itself.
    custom: bool,
    /// See [`Registry::of_older`].
    drops_empty: bool,
    /// Whether an index finds a word in every short ASCII text that begins
    /// with a letter or digit.
    keeps_words: bool,
}

/// A built analyzer. Cheap to clone.
#[derive(Clone)]
pub struct Analyzer(Arc<Inner>);

impl std::fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Analyzer")
    }
}

impl Analyzer {
    /// The words of `text`: its tokens before a final shingle or edge
    /// n-gram filter. This is what an index stores.
    pub fn words(&self, text: &str) -> Vec<Token> {
        self.run(text, true)
    }

    /// The same words, for indexing: their byte ranges are not mapped back
    /// through character filters, which nothing reads at that point.
    pub fn words_for_index(&self, text: &str) -> Vec<Token> {
        self.run(text, false)
    }

    /// How many words an index stores of `text`.
    pub fn count_words(&self, text: &str) -> usize {
        let inner = &self.0;
        let is_plain = inner.parts.char_filters.is_empty()
            && !inner.drops_empty
            && inner.indexed.iter().all(|filter| filter.only_respells());
        // Whatever its letters become, such a word is not too long.
        let counted = || inner.parts.tokenizer.part.count(text, MAX_TOKEN_BYTES / 4);
        is_plain.then(counted).flatten().unwrap_or_else(|| self.words_for_index(text).len())
    }

    fn run(&self, text: &str, original_ranges: bool) -> Vec<Token> {
        let (tokens, origin) = self.all_words(text, original_ranges);
        let mut tokens = tokens.list;
        // An empty text may be a word: where a value is kept whole, or where
        // a filter has taken every letter.
        let least = usize::from(self.0.drops_empty);
        tokens.retain(|t| (least..=MAX_TOKEN_BYTES).contains(&t.text.len()));
        if let Some(origin) = origin {
            for token in &mut tokens {
                token.start = origin.get(token.start).copied().unwrap_or(text.len());
                token.end = match token.end.checked_sub(1).and_then(|last| origin.get(last)) {
                    // One past the original byte the token's last byte came from.
                    Some(&last) => {
                        (last + 1..=text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len())
                    }
                    None => token.start,
                };
            }
        }
        tokens
    }

    /// The words of `text`, however long. `origin[i]` is the byte of `text`
    /// that byte `i` came from after the character filters.
    fn all_words(&self, text: &str, original_ranges: bool) -> (Tokens, Option<Vec<usize>>) {
        let inner = &self.0;
        let (filtered, origin) = chars::apply(&inner.parts.char_filters, text, original_ranges);
        let mut tokens = inner.parts.tokenizer.part.tokenize(&filtered);
        if inner.reads_offsets {
            tokens.offsets = Some(analyze::original_offsets(&inner.parts.char_filters, text));
        }
        for filter in &inner.indexed {
            tokens = filter.apply(tokens);
        }
        (tokens, origin)
    }

    /// True when every value becomes tokens at one position: the whole
    /// value, or pieces of it. Such a field has no phrases to find.
    pub fn single_position(&self) -> bool {
        matches!(self.0.parts.tokenizer.part, Tokenizer::Keyword)
            && self.0.indexed.iter().all(|filter| filter.keeps_positions())
    }

    /// Whether an index finds any word in `text`. For most texts that is
    /// seen without looking for the words.
    pub fn has_words(&self, text: &str) -> bool {
        let begins_a_word = text.starts_with(|first: char| first.is_ascii_alphanumeric());
        let short = text.is_ascii() && text.len() <= MAX_TOKEN_BYTES;
        (self.0.keeps_words && begins_a_word && short) || !self.words_for_index(text).is_empty()
    }

    /// True when every value becomes one token at most.
    pub fn single_word(&self) -> bool {
        self.single_position() && self.0.indexed.iter().all(|filter| filter.adds_none())
    }

    /// True when no word of a text is dropped or made into several.
    pub fn keeps_each_word(&self) -> bool {
        self.0.indexed.iter().all(|filter| filter.keeps_each())
    }

    /// What the final filter adds to the words, if it is one an index
    /// leaves out.
    pub fn expansion(&self) -> Option<Expansion> {
        self.0.expansion.as_ref().map(|(expansion, _)| *expansion)
    }

    /// Whether an index or a request put it together from parts, rather
    /// than using one that comes with us.
    pub fn is_custom(&self) -> bool {
        self.0.custom
    }

    fn built_in(mut self) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.custom = false;
        }
        self
    }

    /// Equal for analyzers that give the same words.
    pub fn identity(&self) -> &str {
        &self.0.identity
    }

    /// The words of a query, with the alternatives its synonyms allow.
    pub fn analyze_query(&self, text: &str) -> Vec<Piece> {
        let tokens = self.words(text);
        match &self.0.synonyms {
            Some(synonyms) => synonyms.expand(tokens),
            None => tokens.into_iter().map(|t| Piece::Word { position: t.position, text: t.text }).collect(),
        }
    }

    /// How many words were dropped after the last one that is left.
    pub fn dropped_at_end(&self, text: &str) -> usize {
        let tokens = self.all_words(text, false).0;
        tokens.end.saturating_sub(tokens.list.last().map_or(0, |token| token.position + 1))
    }

    /// For a keyword field: the whole value as one normalized string. The
    /// limit on the length of a word is not for these, as nothing would be
    /// left of a longer value.
    pub fn normalize(&self, text: &str) -> String {
        let (words, _) = self.all_words(text, false);
        words.list.into_iter().next().map(|t| t.text).unwrap_or_default()
    }

    /// A part of a word the way it is written in the index: in the same
    /// case and with the same letters, but neither split nor stemmed.
    pub fn fold(&self, part: &str) -> String {
        let parts = &self.0.parts;
        let (text, _) = chars::apply(parts.char_filters.iter().filter(|f| f.part.normalizes()), part, false);
        let whole = Tokenizer::Keyword.tokenize(&text);
        let folds = parts.filters.iter().filter(|filter| filter.part.normalizes());
        let folded = folds.fold(whole, |tokens, filter| filter.part.apply(tokens));
        folded.list.into_iter().next().map(|token| token.text).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
