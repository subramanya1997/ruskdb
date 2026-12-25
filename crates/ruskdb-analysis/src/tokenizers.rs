//! Tokenizers: cut text into tokens.

use std::collections::HashSet;

use icu_properties::props::GeneralCategory;
use ruskdb_common::Result;
use serde_json::Value;

use crate::grams::bytes_made;
use crate::options::Options;
use crate::patterns::{Lexer, Pattern};
use crate::registry::GramLimits;
use crate::{Kind, Token, Tokens, addresses, bad, classic, not_found, unicode, words};

/// Longest word, in UTF-16 units, unless a definition says otherwise.
const MAX_TOKEN_LENGTH: usize = 255;
const MAX_MAX_TOKEN_LENGTH: usize = 1 << 20;

/// Which characters belong to a token, or separate tokens.
#[derive(Default)]
pub(crate) struct CharSet {
    classes: Vec<fn(char) -> bool>,
    categories: Vec<GeneralCategory>,
    listed: HashSet<char>,
}

impl CharSet {
    fn is_empty(&self) -> bool {
        self.classes.is_empty() && self.categories.is_empty() && self.listed.is_empty()
    }

    fn contains(&self, c: char) -> bool {
        self.listed.contains(&c)
            || self.classes.iter().any(|class| class(c))
            || (!self.categories.is_empty() && self.categories.contains(&unicode::category(c)))
    }
}

fn class_named(name: &str) -> Option<fn(char) -> bool> {
    Some(match name {
        "letter" => unicode::is_letter,
        "digit" => unicode::is_digit,
        "whitespace" => unicode::is_whitespace,
        "punctuation" => unicode::is_punctuation,
        "symbol" => unicode::is_symbol,
        _ => return None,
    })
}

pub(crate) enum Tokenizer {
    /// Unicode's words.
    Standard {
        max_length: usize,
    },
    /// The same, with e-mail addresses and URLs in one piece.
    Addresses {
        max_length: usize,
    },
    /// The rules `standard` followed before Unicode had any.
    Classic {
        max_length: usize,
    },
    Whitespace {
        max_length: usize,
    },
    /// Runs of letters.
    Letter {
        lowercase: bool,
    },
    /// The whole text as one token.
    Keyword,
    /// Substrings of each run of the kept characters (the whole text when
    /// none are named). `edge` keeps only those at the start.
    Ngram {
        min: usize,
        max: usize,
        edge: bool,
        keep: CharSet,
    },
    /// `a>b>c` becomes `a`, `a>b`, `a>b>c`; in reverse `a>b>c`, `b>c`, `c`.
    PathHierarchy {
        delimiter: char,
        replacement: char,
        skip: usize,
        reverse: bool,
    },
    /// What is between the matches of a pattern, or a group of each match.
    Pattern {
        pattern: Pattern,
        group: Option<usize>,
    },
    /// The matches of a simpler kind of pattern, or what is between them.
    SimplePattern {
        lexer: Box<Lexer>,
        split: bool,
    },
    /// Runs of characters other than these.
    CharGroup {
        separators: CharSet,
        max_length: usize,
    },
}

impl Tokenizer {
    pub(crate) fn build(name: &str, def: Option<&Value>, limits: Option<GramLimits>) -> Result<Self> {
        let kind = def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name);
        let options = Options::new(def);
        let max_length = || -> Result<usize> {
            match options.number("max_token_length", MAX_TOKEN_LENGTH as i64)? {
                0 | i64::MIN..0 => Err(bad("maxTokenLength must be greater than zero")),
                n if n as usize > MAX_MAX_TOKEN_LENGTH => {
                    Err(bad(format!("maxTokenLength may not exceed {MAX_MAX_TOKEN_LENGTH}")))
                }
                n => Ok(n as usize),
            }
        };
        let max_chars = || match options.number("max_token_length", MAX_TOKEN_LENGTH as i64)? {
            n if n > 0 && n as usize <= MAX_MAX_TOKEN_LENGTH => Ok(n as usize),
            n => Err(bad(format!(
                "maxTokenLen must be greater than 0 and less than {MAX_MAX_TOKEN_LENGTH} passed: {n}"
            ))),
        };
        Ok(match kind {
            "standard" => Tokenizer::Standard { max_length: max_length()? },
            "uax_url_email" => Tokenizer::Addresses { max_length: max_length()? },
            "classic" => Tokenizer::Classic { max_length: max_length()? },
            "whitespace" => Tokenizer::Whitespace { max_length: max_chars()? },
            "letter" => Tokenizer::Letter { lowercase: false },
            "lowercase" => Tokenizer::Letter { lowercase: true },
            "keyword" => Tokenizer::Keyword,
            "ngram" | "edge_ngram" | "nGram" | "edgeNGram" => {
                let edge = kind.starts_with("edge");
                let (min, max) =
                    gram_sizes(&options, 2, limits.filter(|_| !edge).map(|limits| limits.ngram))?;
                Tokenizer::Ngram { min, max, edge, keep: kept_chars(&options)? }
            }
            "path_hierarchy" | "PathHierarchy" => {
                let delimiter = options.character("delimiter")?.unwrap_or('/');
                Tokenizer::PathHierarchy {
                    delimiter,
                    replacement: options.character("replacement")?.unwrap_or(delimiter),
                    skip: match options.number("skip", 0i64)? {
                        i64::MIN..0 => return Err(bad("skip cannot be negative")),
                        skip => skip as usize,
                    },
                    reverse: options.flag("reverse", false)?,
                }
            }
            "pattern" => {
                let pattern = options.text("pattern").unwrap_or(r"\W+".into());
                let pattern = Pattern::new(&pattern, options.text("flags").as_deref())?;
                let group = usize::try_from(options.number("group", -1i64)?).ok();
                if group.is_some_and(|group| group > pattern.groups()) {
                    return Err(bad(format!(
                        "invalid group specified: pattern only has: {} capturing groups",
                        pattern.groups()
                    )));
                }
                Tokenizer::Pattern { pattern, group }
            }
            "simple_pattern" | "simple_pattern_split" => {
                let lexer = Lexer::lucene(&options.text("pattern").unwrap_or_default())?;
                Tokenizer::SimplePattern { lexer: Box::new(lexer), split: kind == "simple_pattern_split" }
            }
            "char_group" => {
                let mut separators = CharSet::default();
                for item in options.list("tokenize_on_chars").unwrap_or_default() {
                    match class_named(&item) {
                        Some(class) => separators.classes.push(class),
                        None => {
                            separators.listed.insert(one_char(&item)?);
                        }
                    }
                }
                Tokenizer::CharGroup { separators, max_length: max_chars()? }
            }
            "thai" => {
                return Err(bad(format!(
                    "tokenizer [{name}]: type [thai] is not supported: it takes a dictionary of Thai words"
                )));
            }
            _ => return Err(not_found("tokenizer")),
        })
    }

    /// About how many bytes of text it would make of this one, for the
    /// tokenizers that can make very many.
    pub(crate) fn makes(&self, text: &str) -> usize {
        match self {
            Tokenizer::Ngram { min, max, edge, .. } => bytes_made(text.len(), *min, *max, !edge),
            Tokenizer::PathHierarchy { delimiter, .. } => {
                text.matches(*delimiter).count().saturating_mul(text.len()) / 2
            }
            _ => 0,
        }
    }

    /// The bytes no token has more than, unless that depends on the text.
    pub(crate) fn longest(&self) -> Option<usize> {
        let most = match self {
            Self::Standard { max_length }
            | Self::Addresses { max_length }
            | Self::Classic { max_length }
            | Self::Whitespace { max_length } => *max_length,
            Self::Letter { .. } => MAX_TOKEN_LENGTH,
            Self::Ngram { max, .. } => *max,
            _ => return None,
        };
        // No character has more than four.
        Some(most.saturating_mul(4))
    }

    /// How many tokens a text has, if none is longer than `most` bytes and
    /// that is quicker to say than what they are.
    pub(crate) fn count(&self, text: &str, most: usize) -> Option<usize> {
        let (mut count, mut longest) = (0, 0);
        let mut see = |start: usize, end: usize| {
            count += usize::from(start < end);
            longest = longest.max(end - start);
        };
        match self {
            Tokenizer::Standard { max_length } => {
                words::tokenize(text, *max_length, None, &mut |start, end, _| see(start, end));
            }
            Tokenizer::Whitespace { max_length } => {
                runs(text, |c| !unicode::is_whitespace(c), *max_length, &mut see);
            }
            _ => return None,
        }
        (longest <= most).then_some(count)
    }

    pub(crate) fn tokenize(&self, text: &str) -> Tokens {
        // Words are mostly longer than this, so the list seldom has to grow.
        let mut out = match self {
            Tokenizer::Keyword => Vec::with_capacity(1),
            _ => Vec::with_capacity(text.len() / 6 + 1),
        };
        // Words left out because of their length, which leave a gap.
        let mut skipped = 0;
        let mut push = |start: usize, end: usize, kind: Kind| {
            if start < end {
                out.push(Token::new(text[start..end].to_string(), out.len(), start, end, kind));
            }
        };
        let mut word = |start: usize, end: usize| push(start, end, Kind::Word);
        match self {
            // The one that makes a token of an empty text too.
            Tokenizer::Keyword => out.push(Token::new(text.to_string(), 0, 0, text.len(), Kind::Word)),
            Tokenizer::Standard { max_length } => {
                words::tokenize(text, *max_length, None, &mut push);
            }
            Tokenizer::Addresses { max_length } => {
                // Looking for an address goes over the same text again and
                // again, so it is only told as much of it as one may have.
                let window = max_length.saturating_mul(4);
                let address = |text: &str, at: usize| {
                    let end = at.saturating_add(window).min(text.len());
                    addresses::longest(&text[..text.floor_char_boundary(end)], at)
                };
                words::tokenize(text, *max_length, Some(&address), &mut push);
            }
            Tokenizer::Classic { max_length } => {
                classic::tokenize(text, &mut |start, end, kind| match unicode::utf16_len(&text[start..end])
                    > *max_length
                {
                    true => skipped += 1,
                    false => out.push(Token::new(
                        text[start..end].to_string(),
                        out.len() + skipped,
                        start,
                        end,
                        kind,
                    )),
                })
            }
            Tokenizer::Whitespace { max_length } => {
                runs(text, |c| !unicode::is_whitespace(c), *max_length, &mut word)
            }
            Tokenizer::Letter { lowercase } => {
                runs(text, unicode::is_letter, MAX_TOKEN_LENGTH, &mut word);
                if *lowercase {
                    out.iter_mut().for_each(|token| unicode::lowercase(&mut token.text));
                }
            }
            Tokenizer::CharGroup { separators, max_length } => {
                runs(text, |c| !separators.contains(c), *max_length, &mut word)
            }
            Tokenizer::Ngram { min, max, edge, keep } => {
                let mut grams = |from: usize, to: usize| {
                    // Byte offsets of each character, and the end.
                    let bounds: Vec<usize> = text[from..to]
                        .char_indices()
                        .map(|(i, _)| from + i)
                        .chain(std::iter::once(to))
                        .collect();
                    let chars = bounds.len() - 1;
                    let starts = if *edge { 1.min(chars) } else { chars };
                    for start in 0..starts {
                        for length in *min..=(*max).min(chars - start) {
                            word(bounds[start], bounds[start + length]);
                        }
                    }
                };
                match keep.is_empty() {
                    true => grams(0, text.len()),
                    false => runs(text, |c| keep.contains(c), usize::MAX, &mut grams),
                }
            }
            Tokenizer::PathHierarchy { delimiter, replacement, skip, reverse } => {
                let delimiters = text.match_indices(*delimiter).map(|(at, _)| at);
                if *reverse {
                    let after = delimiters.map(|at| at + delimiter.len_utf8());
                    let starts: Vec<usize> =
                        std::iter::once(0).chain(after.filter(|at| *at < text.len())).collect();
                    // Each start is also where the part before it ends.
                    let kept = starts.len().saturating_sub(*skip);
                    let end = starts.get(kept).copied().unwrap_or(text.len());
                    starts[..kept].iter().for_each(|start| word(*start, end));
                } else {
                    let mut ends = delimiters.filter(|at| *at > 0).chain(std::iter::once(text.len()));
                    let start = match skip {
                        0 => Some(0),
                        n => ends.nth(n - 1),
                    };
                    if let Some(start) = start {
                        ends.for_each(|end| word(start, end));
                    }
                }
                if replacement != delimiter {
                    let replacement = replacement.to_string();
                    out.iter_mut()
                        .for_each(|token| token.text = token.text.replace(*delimiter, &replacement));
                }
            }
            Tokenizer::Pattern { pattern, group: Some(group) } => pattern.each_match(text, &mut |groups| {
                if let Some(range) = &groups[*group] {
                    word(range.start, range.end);
                }
            }),
            Tokenizer::Pattern { pattern, group: None } => {
                let mut last = 0;
                pattern.each_match(text, &mut |groups| {
                    if let Some(range) = &groups[0] {
                        word(last, range.start);
                        last = range.end;
                    }
                });
                word(last, text.len());
            }
            Tokenizer::SimplePattern { lexer, split } => {
                let (mut at, mut last) = (0, 0);
                while let Some(c) = text[at..].chars().next() {
                    match lexer.longest(text, at) {
                        Some((end, _)) if end > at => {
                            match split {
                                true => word(last, at),
                                false => word(at, end),
                            }
                            (at, last) = (end, end);
                        }
                        _ => at += c.len_utf8(),
                    }
                }
                if *split {
                    word(last, text.len());
                }
            }
        }
        Tokens { end: out.len() + skipped, list: out, size: text.len(), ..Tokens::default() }
    }
}

/// The sizes of n-grams, which may differ by `limit`: many sizes make an
/// index large, so a wide range has to be asked for.
pub(crate) fn gram_sizes(options: &Options<'_>, most: i64, limit: Option<usize>) -> Result<(usize, usize)> {
    let (min, max) = (options.number("min_gram", 1i64)?, options.number("max_gram", most)?);
    let difference = max.saturating_sub(min);
    match limit {
        Some(limit) if difference > limit as i64 => Err(bad(format!(
            "The difference between max_gram and min_gram in NGram Tokenizer must be less than or equal to: \
             [{limit}] but was [{difference}]. This limit can be set by changing the [index.max_ngram_diff] \
             index level setting."
        ))),
        _ if min < 1 => Err(bad("minGram must be greater than zero")),
        _ if min > max => Err(bad("minGram must not be greater than maxGram")),
        _ => Ok((min as usize, max as usize)),
    }
}

fn kept_chars(options: &Options<'_>) -> Result<CharSet> {
    let mut keep = CharSet::default();
    for class in options.list("token_chars").unwrap_or_default() {
        let class = class.trim().to_lowercase();
        match class_named(&class) {
            Some(class) => keep.classes.push(class),
            None if class == "custom" => {
                let chars = options.text("custom_token_chars").ok_or_else(|| {
                    bad("Token type: 'custom' requires setting `custom_token_chars`".to_string())
                })?;
                keep.listed.extend(chars.chars());
            }
            None => match unicode::CATEGORIES.iter().find(|(name, _)| *name == class) {
                Some((_, category)) => keep.categories.push(*category),
                None => {
                    let names: Vec<&str> = unicode::CATEGORIES.iter().map(|(name, _)| *name).collect();
                    return Err(bad(format!(
                        "Unknown token type: '{class}', must be one of [letter, digit, whitespace, \
                         punctuation, symbol, custom, {}]",
                        names.join(", ")
                    )));
                }
            },
        }
    }
    Ok(keep)
}

/// A character written as itself or as an escape such as `\n`.
fn one_char(text: &str) -> Result<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(c), None, None) => Ok(c),
        (Some('\\'), Some(c), None) => match c {
            '\\' => Ok('\\'),
            'n' => Ok('\n'),
            't' => Ok('\t'),
            'r' => Ok('\r'),
            'b' => Ok('\x08'),
            'f' => Ok('\x0c'),
            _ => Err(bad(format!("Invalid escaped char {c} in [{text}]"))),
        },
        (Some('\\'), Some('u'), Some(_)) => u32::from_str_radix(&text[2..], 16)
            .ok()
            .and_then(char::from_u32)
            .ok_or_else(|| bad(format!("Invalid escaped char in [{text}]"))),
        _ => Err(bad(format!("Invalid escaped char in [{text}]"))),
    }
}

/// Calls `emit(start, end)` for each longest run of characters `keep`
/// accepts, cut after `max_length` UTF-16 units.
fn runs(text: &str, keep: impl Fn(char) -> bool, max_length: usize, emit: &mut dyn FnMut(usize, usize)) {
    let mut start: Option<usize> = None;
    let mut length = 0;
    for (at, c) in text.char_indices() {
        match (keep(c), start) {
            (true, from) => {
                let from = *start.get_or_insert(from.unwrap_or(at));
                length += c.len_utf16();
                if length >= max_length {
                    emit(from, at + c.len_utf8());
                    start = None;
                    length = 0;
                }
            }
            (false, Some(from)) => {
                emit(from, at);
                start = None;
                length = 0;
            }
            (false, None) => {}
        }
    }
    if let Some(from) = start {
        emit(from, text.len());
    }
}
