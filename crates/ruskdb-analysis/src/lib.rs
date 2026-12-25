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

mod chars;
mod english;
mod filters;
mod synonyms;
mod tantivy_adapter;
mod tokenizers;

use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{AnalysisConfig, Error, Result};
use serde_json::Value;

use crate::chars::CharFilter;
use crate::filters::Filter;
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
}

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidRequest(msg.into())
}

/// A setting that may be written as a number or as a numeric string, the
/// way Elasticsearch returns it.
fn number(def: &Value, key: &str, default: usize) -> Result<usize> {
    match def.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .map(|n| n as usize)
            .ok_or_else(|| bad(format!("analysis setting [{key}] must be a number, got {v}"))),
    }
}

fn flag(def: &Value, key: &str, default: bool) -> Result<bool> {
    match def.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or_else(|| bad(format!("analysis setting [{key}] must be true or false, got {v}"))),
    }
}

fn strings(def: &Value, key: &str) -> Result<Vec<String>> {
    match def.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(one)) => Ok(vec![one.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str().map(str::to_owned).ok_or_else(|| bad(format!("[{key}] entries must be strings")))
            })
            .collect(),
        Some(other) => Err(bad(format!("analysis setting [{key}] must be a list of strings, got {other}"))),
    }
}

/// The entries of a list of filters: names, or definitions given in place.
fn named_or_inline(def: &Value, key: &str) -> Result<Vec<(String, Option<Value>)>> {
    match def.get(key) {
        Some(Value::Array(items)) if items.iter().any(Value::is_object) => items
            .iter()
            .map(|item| match (item, item.get("type")) {
                (Value::String(name), _) => Ok((name.clone(), None)),
                (_, Some(Value::String(kind))) => Ok((kind.clone(), Some(item.clone()))),
                _ => Err(bad(format!("[{key}] entries must be names or definitions with a [type]"))),
            })
            .collect(),
        _ => Ok(strings(def, key)?.into_iter().map(|name| (name, None)).collect()),
    }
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

struct Inner {
    char_filters: Vec<CharFilter>,
    tokenizer: Tokenizer,
    /// Every filter but a final shingle or edge n-gram one.
    filters: Vec<Filter>,
    expansion: Option<(Expansion, Filter)>,
    synonyms: Option<SynonymMap>,
    /// Two analyzers with the same identity give the same words.
    identity: String,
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
    /// Every token the analyzer defines for `text`, as Elasticsearch would
    /// give them, without synonym expansion.
    pub fn analyze(&self, text: &str) -> Vec<Token> {
        let tokens = self.words(text);
        match &self.0.expansion {
            Some((_, filter)) => filter.apply(tokens),
            None => tokens,
        }
    }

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

    fn run(&self, text: &str, original_ranges: bool) -> Vec<Token> {
        let (mut tokens, origin) = self.all_words(text, original_ranges);
        tokens.retain(|t| !t.text.is_empty() && t.text.len() <= MAX_TOKEN_BYTES);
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
    fn all_words(&self, text: &str, original_ranges: bool) -> (Vec<Token>, Option<Vec<usize>>) {
        let inner = &self.0;
        let (filtered, origin) = chars::apply(&inner.char_filters, text, original_ranges);
        let mut tokens = inner.tokenizer.tokenize(&filtered);
        for filter in &inner.filters {
            tokens = filter.apply(tokens);
        }
        (tokens, origin)
    }

    /// True when every value becomes tokens at one position: the whole
    /// value, or pieces of it. Such a field has no phrases to find and no
    /// length worth recording.
    pub fn single_position(&self) -> bool {
        matches!(self.0.tokenizer, Tokenizer::Keyword)
    }

    /// What the final filter adds to the words, if it is one an index
    /// leaves out.
    pub fn expansion(&self) -> Option<Expansion> {
        self.0.expansion.as_ref().map(|(expansion, _)| *expansion)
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

    /// For a keyword field: the whole value as one normalized string. The
    /// limit on the length of a word is not for these, as nothing would be
    /// left of a longer value.
    pub fn normalize(&self, text: &str) -> String {
        let (words, _) = self.all_words(text, false);
        words.into_iter().next().map(|t| t.text).unwrap_or_default()
    }

    /// A part of a word the way it is written in the index: in the same
    /// case and with the same letters, but neither split nor stemmed.
    pub fn fold(&self, part: &str) -> String {
        let (text, _) = chars::apply(&self.0.char_filters, part, false);
        let whole = Token { start: 0, end: text.len(), position: 0, text: text.into() };
        let folds = |f: &&Filter| matches!(f, Filter::Lowercase | Filter::Uppercase | Filter::AsciiFolding);
        let folded = self.0.filters.iter().filter(folds).fold(vec![whole], |words, f| f.apply(words));
        folded.into_iter().next().map(|token| token.text).unwrap_or_default()
    }
}

/// The analyzers and normalizers of one index.
pub struct Registry {
    config: AnalysisConfig,
    built: BTreeMap<String, Analyzer>,
    normalizers: BTreeMap<String, Analyzer>,
}

impl Registry {
    /// Builds every analyzer and normalizer the settings define, so a
    /// mistake is reported when the index is created.
    pub fn new(config: &AnalysisConfig) -> Result<Self> {
        let mut registry =
            Self { config: config.clone(), built: BTreeMap::new(), normalizers: BTreeMap::new() };
        for (name, def) in &config.analyzer {
            let analyzer = registry.build(name, def, false)?;
            registry.built.insert(name.clone(), analyzer);
        }
        for (name, def) in &config.normalizer {
            let normalizer = registry.build(name, def, true)?;
            registry.normalizers.insert(name.clone(), normalizer);
        }
        Ok(registry)
    }

    /// A defined analyzer, or one of the built-in ones.
    pub fn analyzer(&self, name: &str) -> Result<Analyzer> {
        if let Some(analyzer) = self.built.get(name) {
            return Ok(analyzer.clone());
        }
        let def = match name {
            "standard" => serde_json::json!({ "tokenizer": "standard", "filter": ["lowercase"] }),
            "simple" => serde_json::json!({ "tokenizer": "letter", "filter": ["lowercase"] }),
            "whitespace" => serde_json::json!({ "tokenizer": "whitespace" }),
            "keyword" => serde_json::json!({ "tokenizer": "keyword" }),
            "stop" => serde_json::json!({ "tokenizer": "letter", "filter": ["lowercase", "stop"] }),
            "english" => {
                serde_json::json!({
                    "tokenizer": "standard",
                    "filter": [{ "type": "stemmer", "language": "possessive_english" }, "lowercase", "stop", "stemmer"]
                })
            }
            _ => return Err(bad(format!("analyzer [{name}] is not defined"))),
        };
        self.build(name, &def, false)
    }

    pub fn normalizer(&self, name: &str) -> Result<Analyzer> {
        match (self.normalizers.get(name), name) {
            (Some(normalizer), _) => Ok(normalizer.clone()),
            (None, "lowercase") => self.build(name, &serde_json::json!({ "filter": ["lowercase"] }), true),
            _ => Err(bad(format!("normalizer [{name}] is not defined"))),
        }
    }

    fn build(&self, name: &str, def: &Value, normalizer: bool) -> Result<Analyzer> {
        let what = if normalizer { "normalizer" } else { "analyzer" };
        let context = |e: Error| bad(format!("{what} [{name}]: {e}"));
        match def.get("type").and_then(Value::as_str) {
            None | Some("custom") => {}
            // A built-in analyzer under another name; its options are not supported.
            Some(builtin) if !normalizer && !self.config.analyzer.contains_key(builtin) => {
                return self.analyzer(builtin).map_err(context);
            }
            Some(other) => return Err(bad(format!("{what} [{name}]: type [{other}] is not supported"))),
        }
        let tokenizer = match (normalizer, def.get("tokenizer").and_then(Value::as_str)) {
            (true, _) => Tokenizer::Keyword,
            (false, Some(tokenizer)) => {
                Tokenizer::build(tokenizer, self.config.tokenizer.get(tokenizer)).map_err(context)?
            }
            (false, None) => return Err(bad(format!("analyzer [{name}] requires a [tokenizer]"))),
        };
        let mut char_filters = Vec::new();
        // What the words depend on, for `identity`.
        let mut steps: Vec<Value> = vec![def.get("tokenizer").cloned().unwrap_or(Value::Null)];
        steps.extend(
            def.get("tokenizer").and_then(Value::as_str).and_then(|t| self.config.tokenizer.get(t)).cloned(),
        );
        for filter in strings(def, "char_filter").map_err(context)? {
            let filter_def = self.config.char_filter.get(&filter);
            steps.push(serde_json::json!(["char_filter", filter, filter_def]));
            char_filters.push(CharFilter::build(&filter, filter_def).map_err(context)?);
        }
        let mut filters = Vec::new();
        let mut synonym_rules: Vec<String> = Vec::new();
        for (filter, inline) in named_or_inline(def, "filter").map_err(context)? {
            let filter_def = inline.as_ref().or_else(|| self.config.filter.get(&filter));
            let kind = filter_def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(&filter);
            if matches!(kind, "synonym" | "synonym_graph") {
                let def = filter_def
                    .ok_or_else(|| bad(format!("{what} [{name}]: filter [{filter}] is not defined")))?;
                synonym_rules.extend(strings(def, "synonyms").map_err(context)?);
            } else {
                steps.push(serde_json::json!(["filter", filter, filter_def]));
                filters.push(Filter::build(&filter, filter_def).map_err(context)?);
            }
        }
        let expansion = match filters.last().and_then(Filter::expansion) {
            Some(expansion) => {
                steps.pop();
                filters.pop().map(|filter| (expansion, filter))
            }
            None => None,
        };
        let identity = Value::Array(steps).to_string();
        // Synonym rules are analyzed by the same steps as the text they
        // will be compared with.
        let plain = Analyzer(Arc::new(Inner {
            char_filters,
            tokenizer,
            filters,
            expansion,
            synonyms: None,
            identity,
        }));
        if synonym_rules.is_empty() {
            return Ok(plain);
        }
        let synonyms = Some(SynonymMap::parse(&synonym_rules, &plain));
        let inner = Arc::try_unwrap(plain.0).unwrap_or_else(|_| unreachable!("the analyzer was not shared"));
        Ok(Analyzer(Arc::new(Inner { synonyms, ..inner })))
    }
}

#[cfg(test)]
mod tests;
