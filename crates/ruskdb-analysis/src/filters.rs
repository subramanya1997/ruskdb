//! Token filters: change, drop or add tokens.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;

use crate::delimiter::Delimiter;
use crate::graph::Synonyms;
use crate::options::Options;
use crate::patterns::Pattern;
use crate::registry::Place;
use crate::script::Script;
use crate::stem::Stemmer;
use crate::{
    Expansion, Kind, Token, Tokens, bad, classic, compounds, folding, grams, graph, minhash, normalize,
    not_found, stopwords, unicode,
};

type Change = Box<dyn Fn(&mut String) + Send + Sync>;
type Test = Box<dyn Fn(&Token) -> bool + Send + Sync>;
type Rewrite = Box<dyn Fn(Tokens) -> Tokens + Send + Sync>;
type Count = Box<dyn Fn(&Tokens) -> usize + Send + Sync>;

enum Action {
    /// Changes the text of each token.
    Change(fn(&mut String)),
    ChangeWith(Change),
    /// The same, but not for tokens marked as keywords.
    ChangeUnmarked(Change),
    /// Takes the endings off words that are not marked as keywords.
    Stem(Stemmer),
    /// Drops the tokens that fail the test. They leave gaps.
    Keep(Test),
    /// Anything else.
    Rewrite(Rewrite),
    Delimiter(Delimiter),
    Synonyms(Arc<Synonyms>),
}

use Action::*;

pub(crate) struct Filter {
    kind: String,
    action: Action,
    /// Set when this filter only adds phrases or prefixes of the words it
    /// is given, which an index can answer without storing them.
    expansion: Option<Expansion>,
    /// Whether tokens can be marked from this filter on, in a way that
    /// `_analyze` then shows.
    pub(crate) shows_keyword: bool,
    pub(crate) shows_payload: bool,
    keeps_positions: bool,
    /// Whether it needs `Tokens::offsets`.
    pub(crate) reads_offsets: bool,
    /// See `makes`.
    makes: Option<Count>,
}

/// Every filter there is, and whether a normalizer may use it: only those
/// that look at one character at a time.
fn listed(kind: &str) -> Option<bool> {
    Some(match kind {
        "arabic_normalization"
        | "asciifolding"
        | "bengali_normalization"
        | "cjk_width"
        | "decimal_digit"
        | "elision"
        | "german_normalization"
        | "hindi_normalization"
        | "indic_normalization"
        | "lowercase"
        | "pattern_replace"
        | "persian_normalization"
        | "scandinavian_folding"
        | "scandinavian_normalization"
        | "serbian_normalization"
        | "sorani_normalization"
        | "trim"
        | "uppercase" => true,
        "apostrophe"
        | "arabic_stem"
        | "brazilian_stem"
        | "cjk_bigram"
        | "classic"
        | "common_grams"
        | "condition"
        | "czech_stem"
        | "delimited_payload"
        | "dictionary_decompounder"
        | "dutch_stem"
        | "edge_ngram"
        | "edgeNGram"
        | "fingerprint"
        | "flatten_graph"
        | "french_stem"
        | "german_stem"
        | "hunspell"
        | "hyphenation_decompounder"
        | "keep"
        | "keep_types"
        | "keyword_marker"
        | "keyword_repeat"
        | "kstem"
        | "length"
        | "limit"
        | "min_hash"
        | "multiplexer"
        | "ngram"
        | "nGram"
        | "pattern_capture"
        | "persian_stem"
        | "porter_stem"
        | "predicate_token_filter"
        | "remove_duplicates"
        | "reverse"
        | "russian_stem"
        | "shingle"
        | "snowball"
        | "stemmer"
        | "stemmer_override"
        | "stop"
        | "synonym"
        | "synonym_graph"
        | "truncate"
        | "type_as_payload"
        | "unique"
        | "word_delimiter"
        | "word_delimiter_graph" => false,
        _ => return None,
    })
}

pub(crate) fn known(kind: &str) -> bool {
    listed(kind).is_some()
}

pub(crate) fn normalizes(kind: &str) -> bool {
    listed(kind) == Some(true)
}

pub(crate) fn is_synonym(kind: &str) -> bool {
    matches!(kind, "synonym" | "synonym_graph")
}

/// Whether the filter means nothing without a definition.
pub(crate) fn needs_definition(kind: &str) -> bool {
    matches!(
        kind,
        "condition"
            | "dictionary_decompounder"
            | "hunspell"
            | "hyphenation_decompounder"
            | "keep"
            | "keep_types"
            | "keyword_marker"
            | "pattern_capture"
            | "pattern_replace"
            | "predicate_token_filter"
            | "stemmer_override"
            | "synonym"
            | "synonym_graph"
    )
}

impl Filter {
    fn new(action: Action) -> Self {
        let shows_keyword = matches!(action, ChangeUnmarked(_) | Delimiter(_));
        Self {
            kind: String::new(),
            action,
            expansion: None,
            shows_keyword,
            shows_payload: false,
            keeps_positions: true,
            reads_offsets: false,
            makes: None,
        }
    }

    fn expanding(action: Action, expansion: Option<Expansion>) -> Self {
        Self { expansion, ..Self::new(action) }
    }

    fn marking(action: Action) -> Self {
        Self { shows_keyword: true, ..Self::new(action) }
    }

    fn moving(action: Action) -> Self {
        Self { keeps_positions: false, ..Self::new(action) }
    }

    pub(crate) fn build(name: &str, def: Option<&Value>, place: &Place<'_>) -> Result<Self> {
        let kind = def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name);
        Ok(Self { kind: kind.to_string(), ..Self::of_kind(kind, name, def, place)? })
    }

    pub(crate) fn normalizes(&self) -> bool {
        normalizes(&self.kind)
    }

    fn of_kind(kind: &str, name: &str, def: Option<&Value>, place: &Place<'_>) -> Result<Self> {
        let options = Options::new(def);
        let strict = place.registry.is_strict();
        let limits = place.registry.limits();
        if def.is_none() && needs_definition(kind) {
            return Err(bad("Analysis settings required - can't instantiate analysis factory"));
        }
        // Lists in files were ignored by indexes that already exist.
        let no_file = |key: &str| if strict { options.no_file(key) } else { Ok(()) };
        if let Some(stemmer) = Stemmer::build(kind, &options)? {
            let shows_keyword = stemmer.heeds_keywords();
            return Ok(Self { shows_keyword, ..Self::new(Stem(stemmer)) });
        }
        Ok(match kind {
            "lowercase" => Self::new(Change(match options.text("language").as_deref() {
                None => unicode::lowercase,
                Some("greek") => normalize::greek_lowercase,
                Some("irish") => normalize::irish_lowercase,
                Some("turkish") => normalize::turkish_lowercase,
                Some(other) => return Err(bad(format!("language [{other}] not support for lower case"))),
            })),
            "uppercase" => Self::new(Change(unicode::uppercase)),
            "trim" => Self::new(Change(normalize::trim)),
            "reverse" => Self::new(Change(|text| *text = text.chars().rev().collect())),
            "asciifolding" => match options.flag("preserve_original", false)? {
                false => Self::new(Change(folding::ascii)),
                true => Self::new(Rewrite(Box::new(|tokens| with_original(tokens, folding::ascii)))),
            },
            "apostrophe" => Self::new(Change(normalize::apostrophe)),
            "arabic_normalization" => Self::new(Change(normalize::arabic)),
            "bengali_normalization" => Self::new(ChangeUnmarked(Box::new(normalize::bengali))),
            "cjk_width" => Self::new(Change(normalize::width)),
            "decimal_digit" => Self::new(Change(normalize::digits)),
            "german_normalization" => Self::new(Change(normalize::german)),
            "hindi_normalization" => Self::new(ChangeUnmarked(Box::new(normalize::hindi))),
            "indic_normalization" => Self::new(Change(normalize::indic)),
            "persian_normalization" => Self::new(Change(normalize::persian)),
            "scandinavian_folding" => Self::new(Change(normalize::scandinavian_folding)),
            "scandinavian_normalization" => Self::new(Change(normalize::scandinavian)),
            "serbian_normalization" => Self::new(Change(normalize::serbian)),
            "sorani_normalization" => Self::new(Change(normalize::sorani)),
            "elision" => {
                no_file("articles_path")?;
                let articles = match (options.list("articles"), options.defined()) {
                    (Some(articles), _) => articles,
                    (None, false) => normalize::FRENCH_ARTICLES.iter().map(|a| a.to_string()).collect(),
                    (None, true) => {
                        return Err(bad("elision filter requires [articles] or [articles_path] setting"));
                    }
                };
                let articles = WordSet::new(articles, options.flag("articles_case", !options.defined())?);
                Self::new(ChangeWith(Box::new(move |text| normalize::elide(text, &articles))))
            }
            "classic" => Self::new(Rewrite(Box::new(|mut tokens| {
                tokens.list.iter_mut().for_each(|token| classic::tidy(&mut token.text, token.kind));
                tokens
            }))),
            "pattern_replace" => {
                let pattern = options.text("pattern").ok_or_else(|| {
                    bad(format!("pattern is missing for [{name}] token filter of type 'pattern_replace'"))
                })?;
                let pattern = Pattern::new(&pattern, options.text("flags").as_deref())?;
                let replacement = options.text("replacement").unwrap_or_default();
                let replacement = pattern.replacement(&replacement, strict)?;
                let all = options.flag("all", true)?;
                Self::new(ChangeWith(Box::new(move |text| {
                    if let Some(new) = pattern.replace(text, &replacement, all) {
                        *text = new;
                    }
                })))
            }
            "truncate" => {
                let length = match (options.number("length", -1i64)?, options.defined()) {
                    (1.., _) => options.number("length", 10)?,
                    (_, true) if strict => return Err(bad("length parameter must be provided")),
                    _ => 10,
                };
                Self::new(ChangeUnmarked(Box::new(move |text| {
                    let kept = unicode::utf16_prefix(text, length).len();
                    let cut_in_two = kept < text.len() && unicode::utf16_len(&text[..kept]) < length;
                    text.truncate(kept);
                    if cut_in_two {
                        // What half a character is written as.
                        text.push(char::REPLACEMENT_CHARACTER);
                    }
                })))
            }
            "stop" => {
                no_file("stopwords_path")?;
                let listed = options.list("stopwords").unwrap_or_else(|| vec!["_english_".into()]);
                let words = WordSet::new(stop_words(listed), options.flag("ignore_case", false)?);
                match options.flag("remove_trailing", true)? {
                    true => Self::new(Keep(Box::new(move |token| !words.contains(&token.text)))),
                    false => Self::marking(Rewrite(Box::new(move |mut tokens| {
                        // A last word with nothing after it may be the start of
                        // one still being typed.
                        let size = tokens.size;
                        let last = tokens.list.pop_if(|last| last.end == size);
                        tokens.list.retain(|token| !words.contains(&token.text));
                        tokens.list.extend(last.map(|last| {
                            let keyword = last.keyword || words.contains(&last.text);
                            Token { keyword, ..last }
                        }));
                        tokens
                    }))),
                }
            }
            "keep" => {
                no_file("keep_words_path")?;
                let words = options.list("keep_words").ok_or_else(|| {
                    bad("keep requires either `keep_words` or `keep_words_path` to be configured")
                })?;
                let words = WordSet::new(words, options.flag("keep_words_case", false)?);
                Self::new(Keep(Box::new(move |token| words.contains(&token.text))))
            }
            "keep_types" => {
                let types = options
                    .list("types")
                    .filter(|types| !types.is_empty())
                    .ok_or_else(|| bad("keep_types requires `types` to be configured"))?;
                let include = match options.text("mode").as_deref().unwrap_or("include") {
                    "include" => true,
                    "exclude" => false,
                    other => {
                        return Err(bad(format!(
                            "`keep_types` tokenfilter mode can only be [include] or [exclude] but was [{other}]."
                        )));
                    }
                };
                Self::new(Keep(Box::new(move |token| {
                    types.iter().any(|kind| kind == token.kind.name()) == include
                })))
            }
            "length" => {
                let (min, max) = (options.number("min", 0i64)?, options.number("max", i64::from(i32::MAX))?);
                match min {
                    i64::MIN..0 => return Err(bad("minimum length must be greater than or equal to zero")),
                    _ if min > max => {
                        return Err(bad("maximum length must not be greater than minimum length"));
                    }
                    _ => {}
                }
                let sizes = min as usize..=max as usize;
                Self::new(Keep(Box::new(move |token| sizes.contains(&unicode::utf16_len(&token.text)))))
            }
            "limit" => {
                let most = options.number("max_token_count", 1i64)?;
                if most < 1 {
                    return Err(bad("maxTokenCount must be greater than zero"));
                }
                Self::new(Rewrite(Box::new(move |mut tokens| {
                    if tokens.list.len() > most as usize {
                        tokens.list.truncate(most as usize);
                        tokens.end = tokens.list.last().map_or(0, |token| token.position + 1);
                    }
                    tokens
                })))
            }
            "unique" => {
                let same_position = options.flag("only_on_same_position", false)?;
                Self::new(Rewrite(Box::new(move |tokens| unique(tokens, same_position))))
            }
            "remove_duplicates" => Self::new(Rewrite(Box::new(|tokens| unique(tokens, true)))),
            "keyword_marker" => {
                no_file("keywords_path")?;
                let words = options.list("keywords");
                let test: Test = match (words, options.text("keywords_pattern")) {
                    (Some(_), Some(_)) => {
                        return Err(bad(
                            "cannot specify both `keywords_pattern` and `keywords` or `keywords_path`",
                        ));
                    }
                    (Some(words), None) => {
                        let words = WordSet::new(words, options.flag("ignore_case", false)?);
                        Box::new(move |token| words.contains(&token.text))
                    }
                    (None, Some(pattern)) => {
                        let pattern = Pattern::whole(&pattern)?;
                        Box::new(move |token| pattern.is_match(&token.text))
                    }
                    (None, None) => {
                        return Err(bad(
                            "keyword filter requires either `keywords`, `keywords_path`, or `keywords_pattern` \
                             to be configured",
                        ));
                    }
                };
                Self::marking(Rewrite(Box::new(move |mut tokens| {
                    tokens.list.iter_mut().for_each(|token| token.keyword |= test(token));
                    tokens
                })))
            }
            "keyword_repeat" => Self::marking(Rewrite(Box::new(|tokens| {
                each(tokens, |token, out| {
                    out.push(Token { keyword: true, ..token.clone() });
                    out.push(Token { keyword: false, ..token });
                })
            }))),
            "stemmer_override" => {
                no_file("rules_path")?;
                let rules = options.list("rules").ok_or_else(|| {
                    bad("stemmer override filter requires either `rules` or `rules_path` to be configured")
                })?;
                let rules = override_rules(&rules)?;
                Self::marking(Rewrite(Box::new(move |mut tokens| {
                    for token in tokens.list.iter_mut().filter(|token| !token.keyword) {
                        if let Some(stem) = rules.get(&token.text) {
                            token.text.clone_from(stem);
                            token.keyword = true;
                        }
                    }
                    tokens
                })))
            }
            "pattern_capture" => {
                let patterns = options.list("patterns").ok_or_else(|| {
                    bad(format!("required setting 'patterns' is missing for token filter [{name}]"))
                })?;
                let patterns: Vec<Pattern> =
                    patterns.iter().map(|p| Pattern::new(p, None)).collect::<Result<_>>()?;
                let original = options.flag("preserve_original", true)?;
                Self::new(Rewrite(Box::new(move |tokens| {
                    each(tokens, |token, out| capture(&patterns, original, token, out))
                })))
            }
            "delimited_payload" => {
                let encoding = match options.text("encoding").as_deref() {
                    None | Some("float") => Encoding::Float,
                    Some("int") => Encoding::Int,
                    Some("identity") => Encoding::Identity,
                    Some(_) => Encoding::Float,
                };
                let delimiter = options.text("delimiter").and_then(|d| d.chars().next()).unwrap_or('|');
                let action = Rewrite(Box::new(move |mut tokens| {
                    for token in &mut tokens.list {
                        if let Some(at) = token.text.find(delimiter) {
                            let value = &token.text[at + delimiter.len_utf8()..];
                            match encoding.encode(value) {
                                Ok(payload) => token.payload = Some(payload),
                                Err(problem) => _ = tokens.problem.get_or_insert(problem),
                            }
                            token.text.truncate(at);
                        }
                    }
                    tokens
                }));
                Self { shows_payload: true, ..Self::new(action) }
            }
            "type_as_payload" => {
                let action = Rewrite(Box::new(|mut tokens| {
                    for token in &mut tokens.list {
                        token.payload = Some(token.kind.name().as_bytes().into());
                    }
                    tokens
                }));
                Self { shows_payload: true, ..Self::new(action) }
            }
            "fingerprint" => {
                let separator = match options.text("separator").as_deref().map(single_char) {
                    None => ' ',
                    Some(Some(c)) => c,
                    Some(None) => {
                        let given = options.text("separator").unwrap_or_default();
                        return Err(bad(format!(
                            "Setting [separator] must be a single, non-null character. [{given}] was provided."
                        )));
                    }
                };
                let most = options.number("max_output_size", 255usize)?;
                Self::new(Rewrite(Box::new(move |tokens| fingerprint(tokens, separator, most))))
            }
            "min_hash" => {
                let hashes = minhash::MinHash::build(&options)?;
                Self::new(Rewrite(Box::new(move |tokens| hashes.apply(tokens))))
            }
            "shingle" => {
                let shingles =
                    Arc::new(grams::Shingles::build(&options, limits.map(|limits| limits.shingle))?);
                let expansion = shingles.expansion();
                let sizes = shingles.clone();
                Self {
                    keeps_positions: false,
                    makes: Some(Box::new(move |tokens| sizes.makes(tokens))),
                    ..Self::expanding(Rewrite(Box::new(move |tokens| shingles.apply(tokens))), expansion)
                }
            }
            "ngram" | "edge_ngram" | "nGram" | "edgeNGram" => {
                let grams = Arc::new(grams::Ngrams::build(
                    kind,
                    &options,
                    limits.map(|limits| limits.ngram),
                    strict,
                )?);
                let expansion = grams.expansion();
                let sizes = grams.clone();
                let action = Rewrite(Box::new(move |tokens| each(tokens, |t, out| grams.of(t, out))));
                Self {
                    makes: Some(Box::new(move |tokens| sizes.makes(tokens))),
                    ..Self::expanding(action, expansion)
                }
            }
            "cjk_bigram" => {
                let bigrams = grams::Bigrams::build(&options)?;
                Self::moving(Rewrite(Box::new(move |tokens| bigrams.apply(tokens))))
            }
            "common_grams" => {
                no_file("common_words_path")?;
                let words = options.list("common_words").map(stop_words).unwrap_or_default();
                if words.is_empty() && options.defined() {
                    return Err(bad(
                        "missing or empty [common_words] or [common_words_path] configuration for common_grams \
                         token filter",
                    ));
                }
                let words = WordSet::new(words, options.flag("ignore_case", false)?);
                let query = options.flag("query_mode", false)?;
                Self::new(Rewrite(Box::new(move |tokens| {
                    let tokens = grams::common_grams(tokens, &words);
                    if query { grams::for_query(tokens) } else { tokens }
                })))
            }
            "dictionary_decompounder" => {
                no_file("word_list_path")?;
                let compounds = compounds::Compounds::build(name, &options)?;
                Self::new(Rewrite(Box::new(move |tokens| {
                    each(tokens, |token, out| compounds.split(token, out))
                })))
            }
            "word_delimiter" | "word_delimiter_graph" => {
                no_file("protected_words_path")?;
                no_file("type_table_path")?;
                Self::moving(Delimiter(Delimiter::build(&options, kind == "word_delimiter_graph")?))
            }
            "flatten_graph" => Self::new(Rewrite(Box::new(graph::flatten))),
            "synonym" | "synonym_graph" => {
                let synonyms = Arc::new(Synonyms::build(kind, name, &options, place, strict)?);
                let makes: Option<Count> = Some(Box::new({
                    let synonyms = synonyms.clone();
                    move |tokens| synonyms.makes(tokens)
                }));
                Self { makes, ..Self::moving(Synonyms(synonyms)) }
            }
            "multiplexer" => {
                let mut chains: Vec<Vec<Arc<Filter>>> = Vec::new();
                if options.flag("preserve_original", true)? {
                    chains.push(Vec::new());
                }
                for names in options.list("filters").unwrap_or_default() {
                    let names: Vec<String> = names.split(',').map(|name| name.trim().to_string()).collect();
                    let owner = format!("Multiplexing filter [{name}]");
                    chains.push(place.chain(&owner, &names)?);
                }
                let shows_keyword = chains.iter().flatten().any(|filter| filter.shows_keyword);
                let reads_offsets = chains.iter().flatten().any(|filter| filter.reads_offsets);
                let makes = most_made(chains.iter().flatten().cloned().collect());
                let action = Rewrite(Box::new(move |tokens| unique(multiplex(&chains, tokens), true)));
                Self { shows_keyword, makes, reads_offsets, ..Self::moving(action) }
            }
            "condition" => {
                let script = Script::build(name, &options)?;
                let names = options
                    .list("filter")
                    .filter(|names| !names.is_empty())
                    .ok_or_else(|| bad(format!("Empty list of filters provided to tokenfilter [{name}]")))?;
                let chain = place.chain(&format!("ScriptedConditionTokenFilter [{name}]"), &names)?;
                let shows_keyword = chain.iter().any(|filter| filter.shows_keyword);
                let makes = most_made(chain.clone());
                let reads_offsets = script.reads_offsets || chain.iter().any(|filter| filter.reads_offsets);
                let action = Rewrite(Box::new(move |tokens| on_condition(&script, &chain, tokens)));
                Self { shows_keyword, makes, reads_offsets, ..Self::moving(action) }
            }
            "predicate_token_filter" => {
                let script = Script::build(name, &options)?;
                let reads_offsets = script.reads_offsets;
                let action = Rewrite(Box::new(move |mut tokens: Tokens| {
                    let offsets = tokens.offsets.clone().unwrap_or_default();
                    let mut previous = None;
                    tokens.list.retain(|token| {
                        let before = previous.replace(token.position);
                        script.test(token, &offsets, before)
                    });
                    tokens
                }));
                Self { reads_offsets, ..Self::new(action) }
            }
            "hunspell" => {
                return Err(bad(format!(
                    "filter [{name}]: type [hunspell] is not supported: it takes dictionary files"
                )));
            }
            "hyphenation_decompounder" => {
                return Err(bad(format!(
                    "filter [{name}]: type [hyphenation_decompounder] is not supported: it takes a file of \
                     hyphenation patterns"
                )));
            }
            "standard" => return Err(bad("The [standard] token filter has been removed.")),
            _ => return Err(not_found("filter")),
        })
    }

    pub(crate) fn expansion(&self) -> Option<Expansion> {
        self.expansion
    }

    /// About how many bytes of text it would make of these tokens, for the
    /// filters that can make very many.
    pub(crate) fn makes(&self, tokens: &Tokens) -> usize {
        self.makes.as_ref().map_or(0, |makes| makes(tokens))
    }

    /// The type it was defined with.
    pub(crate) fn kind(&self) -> &str {
        &self.kind
    }

    /// Whether it makes no more than one token of each.
    pub(crate) fn adds_none(&self) -> bool {
        matches!(self.action, Change(_) | ChangeWith(_) | ChangeUnmarked(_) | Stem(_) | Keep(_))
    }

    /// Whether it does no more than write the letters of each token in another
    /// way, which cannot make it much longer.
    pub(crate) fn only_respells(&self) -> bool {
        matches!(self.action, Change(_))
    }

    /// Whether each token stays one.
    pub(crate) fn keeps_each(&self) -> bool {
        self.adds_none() && !matches!(self.action, Keep(_))
    }

    /// Whether it is certain, without a closer look, that it leaves something
    /// of a word that begins with an ASCII letter or digit, and that this
    /// begins with one, too.
    pub(crate) fn keeps_words(&self) -> bool {
        match &self.action {
            Delimiter(delimiter) => delimiter.keeps_words(),
            _ => matches!(self.kind.as_str(), "lowercase" | "uppercase" | "asciifolding"),
        }
    }

    /// Whether the tokens this filter makes of one stay in its place.
    pub(crate) fn keeps_positions(&self) -> bool {
        self.keeps_positions
    }

    pub(crate) fn is_synonyms(&self) -> bool {
        matches!(self.action, Synonyms(_))
    }

    /// The filter an index uses instead, if not this one.
    pub(crate) fn for_index(&self) -> Option<Self> {
        match &self.action {
            Delimiter(delimiter) => Some(Self::new(Delimiter(delimiter.in_one_place()))),
            _ => None,
        }
    }

    pub(crate) fn apply(&self, mut tokens: Tokens) -> Tokens {
        match &self.action {
            Change(change) => tokens.list.iter_mut().for_each(|token| change(&mut token.text)),
            ChangeWith(change) => tokens.list.iter_mut().for_each(|token| change(&mut token.text)),
            ChangeUnmarked(change) => {
                let unmarked = tokens.list.iter_mut().filter(|token| !token.keyword);
                unmarked.for_each(|token| change(&mut token.text));
            }
            Stem(stemmer) => stemmer.apply(&mut tokens.list),
            Keep(test) => tokens.list.retain(|token| test(token)),
            Rewrite(rewrite) => return rewrite(tokens),
            Delimiter(delimiter) => return delimiter.apply(tokens),
            Synonyms(synonyms) => return synonyms.apply(tokens),
        }
        tokens
    }
}

/// What filters used by another one may make together.
fn most_made(filters: Vec<Arc<Filter>>) -> Option<Count> {
    Some(Box::new(move |tokens| {
        filters.iter().fold(0, |sum: usize, filter| sum.saturating_add(filter.makes(tokens)))
    }))
}

/// A set of words, with or without regard to case.
pub(crate) struct WordSet {
    words: HashSet<String>,
    ignore_case: bool,
}

impl WordSet {
    pub(crate) fn new(words: Vec<String>, ignore_case: bool) -> Self {
        let mut words: HashSet<String> = words.into_iter().collect();
        if ignore_case {
            words = words
                .into_iter()
                .map(|mut word| {
                    unicode::lowercase(&mut word);
                    word
                })
                .collect();
        }
        Self { words, ignore_case }
    }

    pub(crate) fn contains(&self, word: &str) -> bool {
        match self.ignore_case && word.bytes().any(|b| !b.is_ascii() || b.is_ascii_uppercase()) {
            true => self.words.contains(&word.chars().map(unicode::lower).collect::<String>()),
            false => self.words.contains(word),
        }
    }
}

/// `_french_` stands for the words of a language, `_none_` for none.
pub(crate) fn stop_words(listed: Vec<String>) -> Vec<String> {
    let mut words = Vec::new();
    for word in listed {
        let set = word.strip_prefix('_').and_then(|word| word.strip_suffix('_'));
        match set.and_then(|set| match set {
            "none" => Some(Vec::new()),
            // Only the analyzer of that name has these.
            "cjk" => None,
            _ => stopwords::of(set),
        }) {
            Some(set) => words.extend(set),
            None => words.push(word),
        }
    }
    words
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    chars.next().filter(|_| chars.next().is_none())
}

/// Replaces each token by any number of others.
pub(crate) fn each(tokens: Tokens, mut replace: impl FnMut(Token, &mut Vec<Token>)) -> Tokens {
    let mut list = Vec::with_capacity(tokens.list.len() * 2);
    for token in tokens.list {
        replace(token, &mut list);
    }
    Tokens { list, ..tokens }
}

/// Changes tokens, and puts those that did change next to the result.
fn with_original(tokens: Tokens, change: fn(&mut String)) -> Tokens {
    each(tokens, |token, out| {
        let mut changed = token.text.clone();
        change(&mut changed);
        let differs = changed != token.text;
        out.push(token.with_text(changed));
        if differs {
            out.push(token);
        }
    })
}

/// Drops tokens that were there before, in the same place or anywhere.
fn unique(mut tokens: Tokens, same_position: bool) -> Tokens {
    let mut seen: HashSet<(usize, String)> = HashSet::with_capacity(tokens.list.len());
    tokens
        .list
        .retain(|token| seen.insert((if same_position { token.position } else { 0 }, token.text.clone())));
    tokens
}

/// All tokens as one, sorted and without repetitions.
fn fingerprint(tokens: Tokens, separator: char, most: usize) -> Tokens {
    let mut words: Vec<String> = tokens.list.into_iter().map(|token| token.text).collect();
    words.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    words.dedup();
    // A word without letters comes first, and is written only if there is no
    // other. Of the length it takes up what separates it from the next.
    let unwritten = usize::from(words.len() > 1 && words[0].is_empty());
    let text = words[unwritten..].join(separator.encode_utf8(&mut [0; 4]));
    let list = match words.is_empty() || unicode::utf16_len(&text) + unwritten > most {
        true => Vec::new(),
        false => vec![Token::new(text, 0, 0, tokens.size, Kind::Fingerprint)],
    };
    Tokens { end: list.len(), list, ..tokens }
}

fn override_rules(rules: &[String]) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for rule in rules {
        let invalid = || bad(format!("Invalid Keyword override Rule:{rule}"));
        let (words, stem) = rule.split_once("=>").ok_or_else(invalid)?;
        let stem = stem.trim();
        if stem.is_empty() || stem.contains(',') || stem.contains("=>") {
            return Err(invalid());
        }
        for word in words.split(',').map(str::trim) {
            if word.is_empty() {
                return Err(invalid());
            }
            // The first rule for a word is the one that counts.
            map.entry(word.to_string()).or_insert_with(|| stem.to_string());
        }
    }
    Ok(map)
}

/// What the groups of the patterns find in a token, from left to right.
fn capture(patterns: &[Pattern], original: bool, token: Token, out: &mut Vec<Token>) {
    let text = &token.text;
    let mut found: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (which, pattern) in patterns.iter().enumerate() {
        pattern.each_match(text, &mut |groups| {
            let first = if groups.len() > 1 { 1 } else { 0 };
            for (index, group) in groups.iter().enumerate().skip(first) {
                if let Some(range) = group
                    && !range.is_empty()
                    && !(original && range.len() == text.len())
                {
                    found.push((range.start, which, index, range.end));
                }
            }
        });
    }
    found.sort_unstable();
    let parts: Vec<Token> =
        found.iter().map(|(start, _, _, end)| token.with_text(&token.text[*start..*end])).collect();
    if original || parts.is_empty() {
        out.push(token);
    }
    out.extend(parts);
}

#[derive(Clone, Copy)]
enum Encoding {
    Float,
    Int,
    Identity,
}

impl Encoding {
    fn encode(self, value: &str) -> std::result::Result<Box<[u8]>, String> {
        match (self, value) {
            (Encoding::Identity, _) => Ok(value.as_bytes().into()),
            (Encoding::Float, "") => Err("empty String".into()),
            (Encoding::Int, "") => Err("chars length is 0".into()),
            (Encoding::Float, _) => {
                let number = value.trim().trim_end_matches(['f', 'F', 'd', 'D']).parse::<f32>();
                let number = number.map_err(|_| format!("For input string: \"{value}\""))?;
                Ok(number.to_be_bytes().into())
            }
            (Encoding::Int, _) => {
                let number = Some(value).filter(|value| !value.starts_with('+')).and_then(|v| v.parse().ok());
                let number: i32 = number.ok_or("Unable to parse")?;
                Ok(number.to_be_bytes().into())
            }
        }
    }
}

/// Runs every chain on each token by itself.
fn multiplex(chains: &[Vec<Arc<Filter>>], tokens: Tokens) -> Tokens {
    let mut problem = None;
    let list = Vec::with_capacity(tokens.list.len() * chains.len());
    let mut out = Tokens { list, end: tokens.end, size: tokens.size, ..Tokens::default() };
    let mut before = 0;
    for token in tokens.list {
        let from = out.list.len();
        for chain in chains {
            let (end, size) = (token.position + 1, token.end);
            let list = vec![token.clone()];
            let one = Tokens {
                list,
                end,
                size,
                offsets: tokens.offsets.clone(),
                problem: None,
                repeats: tokens.repeats,
            };
            let made = run_chain(chain, before, one);
            problem = problem.or(made.problem);
            out.list.extend(made.list);
        }
        out.list[from..].sort_by_key(|token| token.position);
        before = token.position + 1;
    }
    Tokens { problem: tokens.problem.or(problem), offsets: tokens.offsets, ..out }
}

/// Runs filters on some of the tokens, to which the first `before`
/// positions do not exist.
fn run_chain(chain: &[Arc<Filter>], before: usize, mut tokens: Tokens) -> Tokens {
    let before = tokens.list.first().map_or(0, |first| before.min(first.position));
    tokens.list.iter_mut().for_each(|token| token.position -= before);
    tokens.end -= before;
    let mut tokens = chain.iter().fold(tokens, |tokens, filter| filter.apply(tokens));
    tokens.list.iter_mut().for_each(|token| token.position += before);
    tokens
}

/// Runs the chain on each run of tokens that pass the test.
fn on_condition(script: &Script, chain: &[Arc<Filter>], tokens: Tokens) -> Tokens {
    let offsets = tokens.offsets.clone().unwrap_or_default();
    let mut list = Vec::with_capacity(tokens.list.len());
    let mut run: Vec<Token> = Vec::new();
    let mut previous = None;
    let mut problem = tokens.problem;
    let mut flush = |run: &mut Vec<Token>, list: &mut Vec<Token>| {
        let Some(last) = run.last() else { return };
        let (end, size) = (last.position + 1, last.end);
        let run = std::mem::take(run);
        let some = Tokens {
            list: run,
            end,
            size,
            offsets: tokens.offsets.clone(),
            problem: problem.take(),
            repeats: tokens.repeats,
        };
        let made = run_chain(chain, list.last().map_or(0, |last| last.position + 1), some);
        problem = made.problem;
        list.extend(made.list);
    };
    for token in tokens.list {
        let before = previous.replace(token.position);
        if script.test(&token, &offsets, before) {
            run.push(token);
        } else {
            flush(&mut run, &mut list);
            list.push(token);
        }
    }
    flush(&mut run, &mut list);
    Tokens { list, problem, ..tokens }
}
