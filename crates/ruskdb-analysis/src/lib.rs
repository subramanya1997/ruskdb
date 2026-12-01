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

struct Inner {
    char_filters: Vec<CharFilter>,
    tokenizer: Tokenizer,
    filters: Vec<Filter>,
    synonyms: Option<SynonymMap>,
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
    /// The tokens of `text`, without synonym expansion.
    pub fn analyze(&self, text: &str) -> Vec<Token> {
        let inner = &self.0;
        // `origin[i]` is the byte of `text` that byte `i` of `filtered` came from.
        let (filtered, origin) = chars::apply(&inner.char_filters, text);
        let mut tokens = inner.tokenizer.tokenize(&filtered);
        for filter in &inner.filters {
            tokens = filter.apply(tokens);
        }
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

    /// The words of a query, with the alternatives its synonyms allow.
    pub fn analyze_query(&self, text: &str) -> Vec<Piece> {
        let tokens = self.analyze(text);
        match &self.0.synonyms {
            Some(synonyms) => synonyms.expand(tokens),
            None => tokens.into_iter().map(|t| Piece::Word { position: t.position, text: t.text }).collect(),
        }
    }

    /// For a keyword field: the whole value as one normalized string.
    pub fn normalize(&self, text: &str) -> String {
        self.analyze(text).into_iter().next().map(|t| t.text).unwrap_or_default()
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
                serde_json::json!({ "tokenizer": "standard", "filter": ["lowercase", "stop", "stemmer"] })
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
        for filter in strings(def, "char_filter").map_err(context)? {
            char_filters
                .push(CharFilter::build(&filter, self.config.char_filter.get(&filter)).map_err(context)?);
        }
        let mut filters = Vec::new();
        let mut synonym_rules: Vec<String> = Vec::new();
        for filter in strings(def, "filter").map_err(context)? {
            let filter_def = self.config.filter.get(&filter);
            let kind = filter_def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(&filter);
            if matches!(kind, "synonym" | "synonym_graph") {
                let def = filter_def
                    .ok_or_else(|| bad(format!("{what} [{name}]: filter [{filter}] is not defined")))?;
                synonym_rules.extend(strings(def, "synonyms").map_err(context)?);
            } else {
                filters.push(Filter::build(&filter, filter_def).map_err(context)?);
            }
        }
        // Synonym rules are analyzed by the same steps as the text they
        // will be compared with.
        let plain = Analyzer(Arc::new(Inner { char_filters, tokenizer, filters, synonyms: None }));
        if synonym_rules.is_empty() {
            return Ok(plain);
        }
        let synonyms = SynonymMap::parse(&synonym_rules, &plain);
        let Inner { char_filters, tokenizer, filters, .. } =
            Arc::try_unwrap(plain.0).unwrap_or_else(|_| unreachable!("the analyzer was not shared"));
        Ok(Analyzer(Arc::new(Inner { char_filters, tokenizer, filters, synonyms: Some(synonyms) })))
    }
}

#[cfg(test)]
mod tests;
