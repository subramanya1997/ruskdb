//! What an analyzer makes of a text, step by step, for `_analyze`.

use std::borrow::Cow;
use std::sync::Arc;

use ruskdb_common::{Part, Problem, Result};

use crate::chars::{self, CharFilter, Offsets};
use crate::tokenizers::Tokenizer;
use crate::{Analyzer, Named, Token, Tokens, bad, side_by_side, unicode};

/// The gap between the values of an array, unless an analyzer sets another.
pub(crate) const VALUE_GAP: usize = 100;
/// A step may not make more text or tokens than this. A few filters can
/// turn a short request into more than a node has memory for.
const MAX_MADE: usize = 256 << 20;
const MAX_STEP_TOKENS: usize = 1 << 21;

/// How much one request may ask for.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub tokens: usize,
    pub chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { tokens: 10_000, chars: 1_000_000 }
    }
}

impl Limits {
    fn check(what: &str, setting: &str, count: usize, most: usize) -> Result<()> {
        match count > most {
            false => Ok(()),
            true => {
                let reason = format!(
                    "The number of {what} produced by calling _analyze has exceeded the allowed maximum of \
                     [{most}]. This limit can be set by changing the [index.analyze.{setting}] index level \
                     setting."
                );
                Err(Problem::bad("status_exception", reason).into())
            }
        }
    }

    fn check_tokens(&self, count: usize) -> Result<()> {
        Self::check("tokens", "max_token_count", count, self.tokens)
    }

    fn check_chars(&self, count: usize) -> Result<()> {
        Self::check("characters", "max_char_count", count, self.chars)
    }
}

/// A token as `_analyze` reports it, with offsets in UTF-16 units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub kind: &'static str,
    pub position: usize,
    /// How many positions it takes up.
    pub length: u32,
    pub keyword: bool,
    pub payload: Option<Box<[u8]>>,
}

/// The tokens after one step.
#[derive(Debug, Default)]
pub struct Stage {
    pub name: String,
    pub tokens: Vec<Shown>,
    /// Whether tokens can be marked as keywords, or carry bytes, by then.
    pub shows_keyword: bool,
    pub shows_payload: bool,
    /// One tokenizer keeps no count of how often a token stands for a word.
    pub shows_frequency: bool,
}

/// Everything that happened to the texts.
#[derive(Debug, Default)]
pub struct Analysis {
    /// Each character filter and what it made of every text.
    pub char_filters: Vec<(String, Vec<String>)>,
    pub tokenizer: Stage,
    pub filters: Vec<Stage>,
}

/// Where the next text of an array begins.
#[derive(Default)]
struct Place {
    position: usize,
    offset: usize,
}

impl Analyzer {
    /// The tokens of the texts, which are treated as the values of one field.
    pub fn analyze(&self, texts: &[String], limits: &Limits) -> Result<Stage> {
        self.analyze_for(None, texts, limits)
    }

    /// The same for a sub-field of the field, if there is one to ask for.
    pub fn analyze_for(&self, part: Option<Part>, texts: &[String], limits: &Limits) -> Result<Stage> {
        let parts = &self.0.parts;
        let mut stage = Stage {
            shows_keyword: parts.filters.iter().any(|filter| filter.part.shows_keyword),
            shows_payload: parts.filters.iter().any(|filter| filter.part.shows_payload),
            shows_frequency: self.shows_frequency(),
            ..Stage::default()
        };
        let mut place = Place::default();
        for text in texts {
            let source = Source::new(self, text, limits, &mut |_, _| {})?;
            let mut tokens = self.tokenize(&source)?;
            for filter in &parts.filters {
                may_make(filter.part.makes(&tokens))?;
                tokens = filter.part.apply(tokens);
                check(&tokens)?;
            }
            if let Some(part) = part {
                tokens = side_by_side::of(part, tokens, limits.tokens);
                check(&tokens)?;
            }
            limits.check_tokens(stage.tokens.len() + tokens.list.len())?;
            place.position += source.show(tokens, &place, &mut stage.tokens) + self.0.value_gap;
            place.offset += source.length + 1;
        }
        Ok(stage)
    }

    /// How many words a text has once every filter is done with it. With
    /// `gaps`, those that were taken out count as well.
    pub fn count(&self, text: &str, gaps: bool) -> Result<usize> {
        let tokens = self.finished(text)?;
        if gaps {
            return Ok(tokens.end);
        }
        let mut places: Vec<usize> = tokens.list.iter().map(|token| token.position).collect();
        places.sort_unstable();
        places.dedup();
        Ok(places.len())
    }

    /// The tokens of a text once every filter is done with it.
    pub(crate) fn finished(&self, text: &str) -> Result<Tokens> {
        let limits = Limits { tokens: usize::MAX, chars: usize::MAX };
        let source = Source::new(self, text, &limits, &mut |_, _| {})?;
        let mut tokens = self.tokenize(&source)?;
        for filter in &self.0.parts.filters {
            may_make(filter.part.makes(&tokens))?;
            tokens = filter.part.apply(tokens);
            check(&tokens)?;
        }
        Ok(tokens)
    }

    /// The tokens after every step. The texts follow each other without a
    /// gap here, as they do in Elasticsearch.
    pub fn explain(&self, texts: &[String], limits: &Limits) -> Result<Analysis> {
        let parts = &self.0.parts;
        let shows_frequency = self.shows_frequency();
        let mut analysis = Analysis {
            char_filters: parts.char_filters.iter().map(|f| (f.name.clone(), Vec::new())).collect(),
            tokenizer: Stage { name: parts.tokenizer.name.clone(), shows_frequency, ..Stage::default() },
            filters: Vec::new(),
        };
        let (mut shows_keyword, mut shows_payload) = (false, false);
        for filter in &parts.filters {
            shows_keyword |= filter.part.shows_keyword;
            shows_payload |= filter.part.shows_payload;
            let name = filter.name.clone();
            let tokens = Vec::new();
            analysis.filters.push(Stage { name, tokens, shows_keyword, shows_payload, shows_frequency });
        }
        let mut places: Vec<Place> = (0..=parts.filters.len()).map(|_| Place::default()).collect();
        for text in texts {
            let source = Source::new(self, text, limits, &mut |step, text| {
                analysis.char_filters[step].1.push(text.to_string());
            })?;
            let mut tokens = self.tokenize(&source)?;
            let stages = std::iter::once(&mut analysis.tokenizer).chain(&mut analysis.filters);
            for (step, (stage, place)) in stages.zip(&mut places).enumerate() {
                if let Some(filter) = step.checked_sub(1).map(|step| &parts.filters[step].part) {
                    may_make(filter.makes(&tokens))?;
                    tokens = filter.apply(tokens);
                    check(&tokens)?;
                }
                limits.check_tokens(stage.tokens.len() + tokens.list.len())?;
                let copy = Tokens { list: tokens.list.clone(), end: tokens.end, ..Tokens::default() };
                place.position += source.show(copy, place, &mut stage.tokens);
                place.offset += source.length + 1;
            }
        }
        Ok(analysis)
    }

    fn tokenize(&self, source: &Source<'_>) -> Result<Tokens> {
        let tokenizer = &self.0.parts.tokenizer.part;
        may_make(tokenizer.makes(&source.text))?;
        let mut tokens = tokenizer.tokenize(&source.text);
        check(&tokens)?;
        if self.0.reads_offsets {
            tokens.offsets = Some(source.originals());
        }
        Ok(tokens)
    }

    fn shows_frequency(&self) -> bool {
        !matches!(self.0.parts.tokenizer.part, Tokenizer::CharGroup { .. })
    }
}

fn check(tokens: &Tokens) -> Result<()> {
    if let Some(problem) = &tokens.problem {
        return Err(bad(problem.clone()));
    }
    may_make(match tokens.list.len() > MAX_STEP_TOKENS {
        true => usize::MAX,
        false => tokens.list.iter().map(|token| token.text.len()).sum(),
    })
}

fn may_make(bytes: usize) -> Result<()> {
    match bytes > MAX_MADE {
        false => Ok(()),
        true => Err(bad("The tokens of this text would take up too much memory")),
    }
}

/// A text after the character filters, and the way back to the one before.
pub(crate) struct Source<'a> {
    text: Cow<'a, str>,
    offsets: Vec<Offsets>,
    /// Length of the original, in UTF-16 units.
    length: usize,
}

impl<'a> Source<'a> {
    fn new(
        analyzer: &Analyzer,
        text: &'a str,
        limits: &Limits,
        after_step: &mut dyn FnMut(usize, &str),
    ) -> Result<Self> {
        let mut source = Self::of(text);
        limits.check_chars(source.length)?;
        for (step, filter) in analyzer.0.parts.char_filters.iter().enumerate() {
            source.filter(&filter.part);
            limits.check_chars(unicode::utf16_len(&source.text))?;
            after_step(step, &source.text);
        }
        Ok(source)
    }

    fn of(text: &'a str) -> Self {
        Self { text: text.into(), offsets: Vec::new(), length: unicode::utf16_len(text) }
    }

    pub(crate) fn filtered(filters: &[Named<CharFilter>], text: &'a str) -> Self {
        let mut source = Self::of(text);
        filters.iter().for_each(|filter| source.filter(&filter.part));
        source
    }

    fn filter(&mut self, filter: &CharFilter) {
        if let Some((filtered, offsets)) = chars::apply_traced(filter, &self.text) {
            self.text = filtered.into();
            self.offsets.push(offsets);
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// The place in the original of a place in the filtered text, both in
    /// UTF-16 units.
    fn original(&self, at: usize) -> usize {
        self.offsets.iter().rev().fold(at, |at, offsets| offsets.original(at))
    }

    /// Puts tokens where they are in `text`, the original.
    pub(crate) fn take_back(&self, text: &str, tokens: &mut [Token]) {
        if self.offsets.is_empty() {
            return;
        }
        let (units, original) = (Units::new(&self.text), Units::new(text));
        for token in tokens {
            token.start = original.byte(self.original(units.at(token.start)));
            token.end = original.byte(self.original(units.at(token.end)));
        }
    }

    /// See `Tokens::offsets`.
    pub(crate) fn originals(&self) -> Arc<Vec<usize>> {
        let mut at = 0;
        let mut all = Vec::with_capacity(self.text.len() + 1);
        for c in self.text.chars() {
            all.resize(all.len() + c.len_utf8(), self.original(at));
            at += c.len_utf16();
        }
        all.push(self.original(at));
        Arc::new(all)
    }

    /// Adds the tokens to those of the texts before. Returns the number of
    /// positions they take up.
    fn show(&self, tokens: Tokens, place: &Place, shown: &mut Vec<Shown>) -> usize {
        let units = Units::new(&self.text);
        let original = |byte: usize| place.offset + self.original(units.at(byte));
        shown.extend(tokens.list.into_iter().map(|token| Shown {
            start: original(token.start),
            end: original(token.end),
            kind: token.kind.name(),
            position: place.position + token.position,
            length: token.length,
            keyword: token.keyword,
            payload: token.payload,
            text: token.text,
        }));
        tokens.end
    }
}

/// Turns places in bytes into places in UTF-16 units, without counting from
/// the start of the text each time.
struct Units<'a> {
    text: &'a str,
    /// The count at every `STEP`th byte; empty when both are the same.
    marks: Vec<usize>,
}

impl<'a> Units<'a> {
    const STEP: usize = 256;

    fn new(text: &'a str) -> Self {
        let mut marks = Vec::new();
        if !text.is_ascii() {
            let mut count = 0;
            for (byte, c) in text.char_indices() {
                while marks.len() * Self::STEP <= byte {
                    marks.push(count);
                }
                count += c.len_utf16();
            }
            while marks.len() * Self::STEP <= text.len() {
                marks.push(count);
            }
        }
        Self { text, marks }
    }

    fn at(&self, byte: usize) -> usize {
        match self.marks.get(byte / Self::STEP) {
            None => byte,
            Some(count) => {
                // The mark counts up to the first character at or after its byte.
                let from = self.text.ceil_char_boundary(byte / Self::STEP * Self::STEP);
                count + unicode::utf16_len(self.text.get(from..byte).unwrap_or_default())
            }
        }
    }

    /// The byte that so many units are before, or the beginning of the
    /// character they end in.
    fn byte(&self, units: usize) -> usize {
        let Some(mark) = self.marks.partition_point(|count| *count <= units).checked_sub(1) else {
            return units.min(self.text.len());
        };
        let from = self.text.ceil_char_boundary(mark * Self::STEP);
        let mut left = units - self.marks[mark];
        for (at, c) in self.text[from..].char_indices() {
            if left < c.len_utf16() {
                return from + at;
            }
            left -= c.len_utf16();
        }
        self.text.len()
    }
}
