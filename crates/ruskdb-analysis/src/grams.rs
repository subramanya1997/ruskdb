//! Filters that build tokens from pieces of a word, or from neighbours.

use ruskdb_common::Result;

use crate::filters::WordSet;
use crate::options::Options;
use crate::tokenizers::gram_sizes;
use crate::{Expansion, Kind, Token, Tokens, bad};

/// The pieces of each word, of `min` to `max` characters.
pub(crate) struct Ngrams {
    min: usize,
    max: usize,
    from: From,
    preserve_original: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum From {
    Everywhere,
    Front,
    Back,
}

impl Ngrams {
    pub(crate) fn build(kind: &str, options: &Options, limit: Option<usize>, strict: bool) -> Result<Self> {
        let edge = kind.starts_with("edge");
        // Named without a definition, `edge_ngram` keeps one letter.
        let most = if edge && !options.defined() && strict { 1 } else { 2 };
        let (min, max) = gram_sizes(options, most, (!edge).then_some(limit).flatten())?;
        let from = match (edge, options.text("side").as_deref()) {
            (false, _) => From::Everywhere,
            (true, None | Some("front")) => From::Front,
            (true, Some("back")) => From::Back,
            // Existing indexes were made as if it was not there.
            (true, Some(_)) if !strict => From::Front,
            (true, Some(side)) => return Err(bad(format!("invalid side: {side}"))),
        };
        let preserve_original = options.flag("preserve_original", false)?;
        Ok(Self { min, max, from, preserve_original })
    }

    pub(crate) fn expansion(&self) -> Option<Expansion> {
        (self.from == From::Front && !self.preserve_original)
            .then_some(Expansion::Prefix { min: self.min, max: self.max })
    }

    /// About how many bytes it would make of these tokens.
    pub(crate) fn makes(&self, tokens: &Tokens) -> usize {
        let everywhere = self.from == From::Everywhere;
        tokens.list.iter().fold(0, |sum: usize, token| {
            sum.saturating_add(bytes_made(token.text.len(), self.min, self.max, everywhere))
        })
    }

    pub(crate) fn of(&self, token: Token, out: &mut Vec<Token>) {
        let text = &token.text;
        let mut bounds: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        bounds.push(text.len());
        let length = bounds.len() - 1;
        let sizes = self.min..=self.max.min(length);
        let mut add = |from: usize, to: usize| out.push(token.with_text(&text[bounds[from]..bounds[to]]));
        match self.from {
            From::Front => sizes.for_each(|size| add(0, size)),
            From::Back => sizes.for_each(|size| add(length - size, length)),
            From::Everywhere => {
                for from in 0..length {
                    sizes
                        .clone()
                        .take_while(|size| from + size <= length)
                        .for_each(|size| add(from, from + size));
                }
            }
        }
        if self.preserve_original && !(self.min..=self.max).contains(&length) {
            out.push(token);
        }
    }
}

/// The bytes of all pieces of `min` to `max` characters, from every place
/// of a text or from one end of it.
pub(crate) fn bytes_made(length: usize, min: usize, max: usize, everywhere: bool) -> usize {
    let max = max.min(length);
    if min > max {
        return 0;
    }
    let sizes = (max - min + 1).saturating_mul(min + max) / 2;
    if everywhere { sizes.saturating_mul(length - min + 1) } else { sizes }
}

/// Phrases of neighbouring words.
pub(crate) struct Shingles {
    min: usize,
    max: usize,
    unigrams: bool,
    unigrams_if_no_shingles: bool,
    separator: String,
    /// Stands for a word that was dropped.
    filler: String,
}

impl Shingles {
    pub(crate) fn build(options: &Options, limit: Option<usize>) -> Result<Self> {
        let (min, max) =
            (options.number("min_shingle_size", 2usize)?, options.number("max_shingle_size", 2usize)?);
        let unigrams = options.flag("output_unigrams", true)?;
        let between = max.saturating_sub(min) + usize::from(unigrams);
        if let Some(limit) = limit.filter(|limit| between > *limit) {
            return Err(bad(format!(
                "In Shingle TokenFilter the difference between max_shingle_size and min_shingle_size (and +1 if \
                 outputting unigrams) must be less than or equal to: [{limit}] but was [{between}]. This limit \
                 can be set by changing the [index.max_shingle_diff] index level setting."
            )));
        }
        let wrong = match (min, max) {
            (_, ..2) => "Max shingle size must be >= 2",
            (..2, _) => "Min shingle size must be >= 2",
            _ if min > max => "Min shingle size must be <= max shingle size",
            _ => "",
        };
        if !wrong.is_empty() {
            return Err(bad(wrong));
        }
        Ok(Self {
            min,
            max,
            unigrams,
            unigrams_if_no_shingles: options.flag("output_unigrams_if_no_shingles", false)?,
            separator: options.text("token_separator").unwrap_or_else(|| " ".into()),
            filler: options.text("filler_token").unwrap_or_else(|| "_".into()),
        })
    }

    pub(crate) fn expansion(&self) -> Option<Expansion> {
        let plain = self.separator == " " && self.filler == "_" && !self.unigrams_if_no_shingles;
        plain.then_some(Expansion::Shingle { min: self.min, max: self.max, unigrams: self.unigrams })
    }

    /// About how many bytes it would make of these tokens.
    pub(crate) fn makes(&self, tokens: &Tokens) -> usize {
        let bytes: usize = tokens.list.iter().map(|token| token.text.len()).sum();
        let word = bytes / tokens.list.len().max(1) + self.separator.len();
        bytes_made(tokens.end, self.min, self.max, true).saturating_mul(word)
    }

    pub(crate) fn apply(&self, tokens: Tokens) -> Tokens {
        let words = self.with_fillers(&tokens);
        let unigrams = self.unigrams || self.unigrams_if_no_shingles && words.len() < self.min;
        let sizes: Vec<usize> = unigrams.then_some(1).into_iter().chain(self.min..=self.max).collect();
        let mut list = Vec::with_capacity(words.len() * sizes.len());
        let mut position = 0;
        for at in 0..words.len() {
            let before = list.len();
            for &size in &sizes {
                let Some(words) = words.get(at..at + size) else { break };
                // Fillers alone say nothing.
                if words.iter().any(|(_, filler)| !filler) {
                    list.push(self.shingle(words, position));
                }
            }
            // Lucene's filter ends where a place has no shingle.
            if list.len() == before {
                break;
            }
            position += 1;
        }
        let dropped = tokens.end - tokens.list.last().map_or(0, |token| token.position + 1);
        Tokens { list, end: position + dropped, ..tokens }
    }

    fn shingle(&self, words: &[(Token, bool)], position: usize) -> Token {
        let (first, last) = (&words[0].0, &words[words.len() - 1].0);
        let text: Vec<&str> = words.iter().map(|(token, _)| token.text.as_str()).collect();
        let mut token = first.with_text(text.join(&self.separator));
        token.position = position;
        token.end = last.end;
        if words.len() > 1 {
            token.kind = Kind::Shingle;
        }
        let shortest = if self.unigrams { 1 } else { self.min };
        token.length = (words.len() + 1).saturating_sub(shortest).max(1) as u32;
        token
    }

    /// The tokens with a filler for each that was dropped, but fewer in a
    /// row than the longest shingle has words.
    fn with_fillers(&self, tokens: &Tokens) -> Vec<(Token, bool)> {
        let filler = |at: usize| (Token::new(self.filler.clone(), 0, at, at, Kind::Word), true);
        let mut words = Vec::with_capacity(tokens.list.len());
        let mut next = 0;
        for token in &tokens.list {
            let dropped = token.position.saturating_sub(next).min(self.max - 1);
            words.extend((0..dropped).map(|_| filler(token.start)));
            words.push((token.clone(), false));
            next = token.position + 1;
        }
        let dropped = tokens.end.saturating_sub(next).min(self.max - 1);
        words.extend((0..dropped).map(|_| filler(tokens.size)));
        words
    }
}

/// Pairs of neighbouring Chinese, Japanese and Korean characters.
pub(crate) struct Bigrams {
    /// The kinds of characters to pair.
    kinds: Vec<Kind>,
    unigrams: bool,
}

impl Bigrams {
    pub(crate) fn build(options: &Options) -> Result<Self> {
        const SCRIPTS: [(&str, Kind); 4] = [
            ("han", Kind::Ideographic),
            ("hiragana", Kind::Hiragana),
            ("katakana", Kind::Katakana),
            ("hangul", Kind::Hangul),
        ];
        let ignored = options.list("ignored_scripts").unwrap_or_default();
        let kinds = SCRIPTS.iter().filter(|(script, _)| !ignored.iter().any(|i| i.trim() == *script));
        Ok(Self {
            kinds: kinds.map(|(_, kind)| *kind).collect(),
            unigrams: options.flag("output_unigrams", false)?,
        })
    }

    pub(crate) fn apply(&self, tokens: Tokens) -> Tokens {
        let mut list: Vec<Token> = Vec::with_capacity(tokens.list.len());
        let mut run: Vec<Token> = Vec::new();
        // Each pair goes one further than the token before it, so gaps
        // before these characters are lost, and those before others kept.
        let (mut next, mut next_before) = (0, 0);
        for token in tokens.list {
            let step = (token.position + 1).saturating_sub(next_before);
            next_before = token.position + 1;
            if self.kinds.contains(&token.kind) {
                if run.last().is_some_and(|last| last.end != token.start) {
                    self.flush(&mut run, &mut list, &mut next);
                }
                characters(&token, &mut run);
            } else {
                self.flush(&mut run, &mut list, &mut next);
                next += step;
                list.push(Token { position: next.saturating_sub(1), ..token });
            }
        }
        self.flush(&mut run, &mut list, &mut next);
        Tokens { end: next + tokens.end.saturating_sub(next_before), list, ..tokens }
    }

    /// Writes the pairs of a run. A character with no neighbour stays alone.
    fn flush(&self, run: &mut Vec<Token>, list: &mut Vec<Token>, next: &mut usize) {
        let singles = self.unigrams || run.len() == 1;
        for (at, character) in run.iter().enumerate() {
            let after = run.get(at + 1);
            if singles {
                list.push(Token { position: *next, ..character.clone() });
            }
            if let Some(after) = after {
                let mut pair = character.with_text(format!("{}{}", character.text, after.text));
                (pair.position, pair.end, pair.kind) = (*next, after.end, Kind::Double);
                pair.length = if self.unigrams { 2 } else { 1 };
                list.push(pair);
            }
            *next += usize::from(singles || after.is_some());
        }
        run.clear();
    }
}

/// Splits a token into its characters.
fn characters(token: &Token, out: &mut Vec<Token>) {
    // Something changed the text: its characters have no place of their own.
    let moved = token.end - token.start != token.text.len();
    for (at, c) in token.text.char_indices() {
        let start = token.start + at;
        let (start, end) = if moved { (token.start, token.end) } else { (start, start + c.len_utf8()) };
        out.push(Token::new(c.to_string(), 0, start, end, Kind::Single));
    }
}

/// Adds the pairs that common words form with their neighbours.
pub(crate) fn common_grams(tokens: Tokens, common: &WordSet) -> Tokens {
    let mut list: Vec<Token> = Vec::with_capacity(tokens.list.len() * 2);
    let mut previous: Option<(Token, bool)> = None;
    for token in tokens.list {
        let is_common = common.contains(&token.text);
        if let Some((before, was_common)) = previous
            && (was_common || is_common)
        {
            let mut pair = Token::new(
                format!("{}_{}", before.text, token.text),
                before.position,
                before.start,
                token.end,
                Kind::Gram,
            );
            pair.length = 2;
            list.push(pair);
        }
        previous = Some((token.clone(), is_common));
        list.push(token);
    }
    Tokens { list, ..tokens }
}

/// For a query the pairs stand instead of the words in them.
pub(crate) fn for_query(tokens: Tokens) -> Tokens {
    let mut list: Vec<Token> = Vec::with_capacity(tokens.list.len());
    let mut iter = tokens.list.into_iter().peekable();
    while let Some(mut token) = iter.next() {
        let pair = token.kind == Kind::Gram;
        let stays = match iter.peek() {
            Some(next) => next.kind != Kind::Gram,
            None => list.last().is_none_or(|last| last.kind != Kind::Gram),
        };
        if stays {
            token.length = if pair { 1 } else { token.length };
            list.push(token);
        }
    }
    Tokens { list, ..tokens }
}
