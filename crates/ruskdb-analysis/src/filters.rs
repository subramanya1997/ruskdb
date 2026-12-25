//! Token filters: change, drop or add tokens.

use std::collections::HashSet;

use ruskdb_common::Result;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::{Token, bad, english, flag, number, strings};

/// Elasticsearch's `_english_` stop words.
const ENGLISH_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it", "no",
    "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these", "they", "this", "to",
    "was", "will", "with",
];

pub(crate) struct WordDelimiter {
    word_parts: bool,
    number_parts: bool,
    catenate_words: bool,
    catenate_numbers: bool,
    catenate_all: bool,
    preserve_original: bool,
    split_on_case_change: bool,
    split_on_numerics: bool,
}

pub(crate) enum Filter {
    Lowercase,
    Uppercase,
    Trim,
    Reverse,
    /// Accented letters to their plain ASCII form.
    AsciiFolding,
    Stop(HashSet<String>),
    Stemmer(Stemmer),
    /// Keep tokens whose length in characters is within the bounds.
    Length {
        min: usize,
        max: usize,
    },
    Truncate(usize),
    Unique {
        same_position_only: bool,
    },
    /// Adjacent tokens joined into phrases of `min` to `max` words.
    Shingle {
        min: usize,
        max: usize,
        unigrams: bool,
        separator: String,
    },
    /// Substrings of each token; `edge` keeps only those at its start.
    Ngram {
        min: usize,
        max: usize,
        edge: bool,
        preserve_original: bool,
    },
    WordDelimiter(WordDelimiter),
}

/// How words lose their endings.
pub(crate) enum Stemmer {
    Snowball(rust_stemmers::Algorithm),
    /// Gives nothing when the word stays as it is.
    English(fn(&str) -> Option<String>),
}

impl Stemmer {
    /// The stemmer Elasticsearch uses for a filter of this kind. One that
    /// is not here is refused: another in its place would quietly find
    /// other documents.
    fn build(name: &str, kind: &str, def: &Value) -> Result<Self> {
        use rust_stemmers::Algorithm;
        let language = def.get("language").or_else(|| def.get("name")).and_then(Value::as_str);
        let language = match (kind, language) {
            ("porter_stem", _) => "porter".to_string(),
            ("kstem", _) => "light_english".to_string(),
            ("snowball", None) => "porter2".to_string(),
            (_, None) => "porter".to_string(),
            // The snowball filter's English is what the other calls porter2.
            ("snowball", Some(language)) if language.eq_ignore_ascii_case("english") => "porter2".to_string(),
            // Its Porter differs from the other's in rare words.
            ("snowball", Some(language)) if language.eq_ignore_ascii_case("porter") => {
                return Err(bad(format!("filter [{name}]: use a [stemmer] filter for language [porter]")));
            }
            (_, Some(language)) => language.to_ascii_lowercase(),
        };
        let algorithm = match language.as_str() {
            "english" | "porter" => return Ok(Self::English(english::porter)),
            "light_english" | "lightenglish" | "kstem" => return Ok(Self::English(english::kstem)),
            "minimal_english" | "minimalenglish" => return Ok(Self::English(english::minimal)),
            "possessive_english" | "possessiveenglish" => return Ok(Self::English(english::possessive)),
            "porter2" => return Ok(Self::English(english::porter2)),
            "arabic" => Algorithm::Arabic,
            "danish" => Algorithm::Danish,
            "dutch" => Algorithm::Dutch,
            "finnish" => Algorithm::Finnish,
            "french" => Algorithm::French,
            "german" | "german2" => Algorithm::German,
            "hungarian" => Algorithm::Hungarian,
            "italian" => Algorithm::Italian,
            "norwegian" => Algorithm::Norwegian,
            "portuguese" => Algorithm::Portuguese,
            "romanian" => Algorithm::Romanian,
            "russian" => Algorithm::Russian,
            "spanish" => Algorithm::Spanish,
            "swedish" => Algorithm::Swedish,
            "tamil" => Algorithm::Tamil,
            "turkish" => Algorithm::Turkish,
            other => {
                return Err(bad(format!("filter [{name}]: stemmer language [{other}] is not supported")));
            }
        };
        Ok(Self::Snowball(algorithm))
    }
}

impl Filter {
    pub(crate) fn build(name: &str, def: Option<&Value>) -> Result<Self> {
        let kind = def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name);
        let empty = Value::Null;
        let def = def.unwrap_or(&empty);
        Ok(match kind {
            "lowercase" => Filter::Lowercase,
            "uppercase" => Filter::Uppercase,
            "trim" => Filter::Trim,
            "reverse" => Filter::Reverse,
            "asciifolding" => Filter::AsciiFolding,
            "stop" => {
                let mut words = HashSet::new();
                let listed = strings(def, "stopwords")?;
                for word in if listed.is_empty() { vec!["_english_".to_string()] } else { listed } {
                    match word.as_str() {
                        "_english_" => words.extend(ENGLISH_STOP_WORDS.iter().map(|w| w.to_string())),
                        "_none_" => {}
                        set if set.starts_with('_') && set.ends_with('_') => {
                            return Err(bad(format!(
                                "filter [{name}]: stop word set [{set}] is not supported"
                            )));
                        }
                        word => {
                            words.insert(word.to_lowercase());
                        }
                    }
                }
                Filter::Stop(words)
            }
            "stemmer" | "porter_stem" | "kstem" | "snowball" => {
                Filter::Stemmer(Stemmer::build(name, kind, def)?)
            }
            "length" => Filter::Length { min: number(def, "min", 0)?, max: number(def, "max", usize::MAX)? },
            "truncate" => Filter::Truncate(number(def, "length", 10)?),
            "unique" => Filter::Unique { same_position_only: flag(def, "only_on_same_position", false)? },
            "shingle" => {
                let (min, max) = (number(def, "min_shingle_size", 2)?, number(def, "max_shingle_size", 2)?);
                if min < 2 || max < min {
                    return Err(bad(format!(
                        "filter [{name}]: shingle sizes must be 2 or more, min at most max"
                    )));
                }
                let separator = def.get("token_separator").and_then(Value::as_str).unwrap_or(" ").to_string();
                Filter::Shingle { min, max, unigrams: flag(def, "output_unigrams", true)?, separator }
            }
            "ngram" | "edge_ngram" | "nGram" | "edgeNGram" => {
                let edge = kind.to_ascii_lowercase().starts_with("edge");
                let (min, max) = (number(def, "min_gram", 1)?, number(def, "max_gram", 2)?);
                if min == 0 || max < min {
                    return Err(bad(format!(
                        "filter [{name}]: min_gram must be 1 or more and at most max_gram"
                    )));
                }
                Filter::Ngram { min, max, edge, preserve_original: flag(def, "preserve_original", false)? }
            }
            "word_delimiter" | "word_delimiter_graph" => Filter::WordDelimiter(WordDelimiter {
                word_parts: flag(def, "generate_word_parts", true)?,
                number_parts: flag(def, "generate_number_parts", true)?,
                catenate_words: flag(def, "catenate_words", false)?,
                catenate_numbers: flag(def, "catenate_numbers", false)?,
                catenate_all: flag(def, "catenate_all", false)?,
                preserve_original: flag(def, "preserve_original", false)?,
                split_on_case_change: flag(def, "split_on_case_change", true)?,
                split_on_numerics: flag(def, "split_on_numerics", true)?,
            }),
            other => return Err(bad(format!("filter [{other}] is not supported"))),
        })
    }

    /// Set when this filter only adds phrases or prefixes of the words it
    /// is given, which an index can answer without storing them.
    pub(crate) fn expansion(&self) -> Option<crate::Expansion> {
        match self {
            Filter::Shingle { min, max, unigrams, separator } if separator == " " => {
                Some(crate::Expansion::Shingle { min: *min, max: *max, unigrams: *unigrams })
            }
            Filter::Ngram { min, max, edge: true, preserve_original: false } => {
                Some(crate::Expansion::Prefix { min: *min, max: *max })
            }
            _ => None,
        }
    }

    pub(crate) fn apply(&self, mut tokens: Vec<Token>) -> Vec<Token> {
        let each = |tokens: &mut Vec<Token>, change: &dyn Fn(&str) -> String| {
            for token in tokens.iter_mut() {
                token.text = change(&token.text);
            }
        };
        match self {
            Filter::Lowercase => {
                // Most tokens are lowercase ASCII already.
                for token in tokens
                    .iter_mut()
                    .filter(|t| t.text.bytes().any(|b| !b.is_ascii() || b.is_ascii_uppercase()))
                {
                    token.text = token.text.to_lowercase();
                }
            }
            Filter::Uppercase => each(&mut tokens, &|t| t.to_uppercase()),
            Filter::Trim => each(&mut tokens, &|t| t.trim().to_string()),
            Filter::Reverse => each(&mut tokens, &|t| t.chars().rev().collect()),
            Filter::AsciiFolding => each(&mut tokens, &fold),
            Filter::Stop(words) => tokens.retain(|t| !words.contains(&t.text)),
            Filter::Stemmer(Stemmer::Snowball(algorithm)) => {
                let stemmer = rust_stemmers::Stemmer::create(*algorithm);
                each(&mut tokens, &|t| stemmer.stem(t).into_owned());
            }
            Filter::Stemmer(Stemmer::English(stem)) => {
                for token in &mut tokens {
                    if let Some(stem) = stem(&token.text) {
                        token.text = stem;
                    }
                }
            }
            Filter::Length { min, max } => tokens.retain(|t| (*min..=*max).contains(&t.text.chars().count())),
            Filter::Truncate(length) => each(&mut tokens, &|t| t.chars().take(*length).collect()),
            Filter::Unique { same_position_only } => {
                let mut seen: HashSet<(usize, String)> = HashSet::new();
                tokens.retain(|t| {
                    seen.insert((if *same_position_only { t.position } else { 0 }, t.text.clone()))
                });
            }
            Filter::Shingle { min, max, unigrams, separator } => {
                let mut out = Vec::with_capacity(tokens.len() * (max - min + 2));
                for (i, first) in tokens.iter().enumerate() {
                    if *unigrams {
                        out.push(first.clone());
                    }
                    for size in *min..=*max {
                        let Some(words) = tokens.get(i..i + size) else { break };
                        let text = words.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join(separator);
                        out.push(Token {
                            text,
                            position: first.position,
                            start: first.start,
                            end: words[size - 1].end,
                        });
                    }
                }
                tokens = out;
            }
            Filter::Ngram { min, max, edge, preserve_original } => {
                let mut out = Vec::new();
                for token in &tokens {
                    let bounds: Vec<usize> = token
                        .text
                        .char_indices()
                        .map(|(i, _)| i)
                        .chain(std::iter::once(token.text.len()))
                        .collect();
                    let chars = bounds.len() - 1;
                    let before = out.len();
                    for start in 0..if *edge { 1.min(chars) } else { chars } {
                        for length in *min..=(*max).min(chars - start) {
                            let text = token.text[bounds[start]..bounds[start + length]].to_string();
                            out.push(Token { text, ..token.clone() });
                        }
                    }
                    // A token too short or too long for any gram is kept
                    // whole when asked to.
                    if *preserve_original && !out[before..].iter().any(|t| t.text == token.text) {
                        out.push(token.clone());
                    }
                }
                tokens = out;
            }
            Filter::WordDelimiter(options) => {
                let mut out = Vec::new();
                for token in &tokens {
                    let mut texts: Vec<String> = Vec::new();
                    let mut add = |text: String| {
                        if !text.is_empty() && !texts.contains(&text) {
                            texts.push(text);
                        }
                    };
                    let parts = options.parts(&token.text);
                    if options.preserve_original || parts.is_empty() {
                        add(token.text.clone());
                    }
                    for (part, numeric) in &parts {
                        if (*numeric && options.number_parts) || (!*numeric && options.word_parts) {
                            add(part.clone());
                        }
                    }
                    // Runs of neighbouring words, and of neighbouring numbers.
                    for (wanted, numeric) in
                        [(options.catenate_words, false), (options.catenate_numbers, true)]
                    {
                        let mut run = String::new();
                        let mut count = 0;
                        for (part, part_numeric) in
                            parts.iter().chain(std::iter::once(&(String::new(), !numeric)))
                        {
                            if wanted && *part_numeric == numeric {
                                run.push_str(part);
                                count += 1;
                            } else {
                                if count > 1 {
                                    add(std::mem::take(&mut run));
                                }
                                run.clear();
                                count = 0;
                            }
                        }
                    }
                    if options.catenate_all && parts.len() > 1 {
                        add(parts.iter().map(|(part, _)| part.as_str()).collect());
                    }
                    out.extend(texts.into_iter().map(|text| Token { text, ..token.clone() }));
                }
                tokens = out;
            }
        }
        tokens
    }
}

impl WordDelimiter {
    /// The pieces of a token between punctuation, each with whether it is
    /// all digits.
    fn parts(&self, text: &str) -> Vec<(String, bool)> {
        let mut parts: Vec<(String, bool)> = Vec::new();
        let mut current = String::new();
        let mut previous: Option<char> = None;
        let mut flush = |current: &mut String| {
            if !current.is_empty() {
                let numeric = current.chars().all(char::is_numeric);
                parts.push((std::mem::take(current), numeric));
            }
        };
        for c in text.chars() {
            if !c.is_alphanumeric() {
                flush(&mut current);
                previous = None;
                continue;
            }
            if let Some(p) = previous {
                let case_change = self.split_on_case_change && p.is_lowercase() && c.is_uppercase();
                let kind_change = self.split_on_numerics && (p.is_numeric() != c.is_numeric());
                if case_change || kind_change {
                    flush(&mut current);
                }
            }
            current.push(c);
            previous = Some(c);
        }
        flush(&mut current);
        parts
    }
}

fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfd() {
        match c {
            _ if c.is_ascii() => out.push(c),
            _ if unicode_normalization::char::is_combining_mark(c) => {}
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'Æ' => out.push_str("AE"),
            'œ' => out.push_str("oe"),
            'Œ' => out.push_str("OE"),
            'ø' => out.push('o'),
            'Ø' => out.push('O'),
            'đ' | 'ð' => out.push('d'),
            'Đ' | 'Ð' => out.push('D'),
            'ł' => out.push('l'),
            'Ł' => out.push('L'),
            'þ' => out.push_str("th"),
            other => out.push(other),
        }
    }
    out
}
