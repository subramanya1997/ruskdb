//! `word_delimiter` and `word_delimiter_graph`: split words at punctuation
//! and where letters change case or meet digits, and put parts together
//! again.
//!
//! The two differ in the positions they give. `word_delimiter` counts the
//! parts, while the graph also says how many of them a longer token covers.

use std::collections::HashMap;

use icu_properties::props::GeneralCategory;
use ruskdb_common::Result;

use crate::filters::WordSet;
use crate::options::Options;
use crate::{Token, Tokens, bad};

/// What a character counts as; more than one at once for some.
const LOWER: u8 = 1;
const UPPER: u8 = 2;
const LETTER: u8 = LOWER | UPPER;
const DIGIT: u8 = 4;
const DELIMITER: u8 = 8;

#[derive(Clone)]
pub(crate) struct Delimiter {
    graph: bool,
    /// Every part at the place of its word.
    one_place: bool,
    word_parts: bool,
    number_parts: bool,
    catenate_words: bool,
    catenate_numbers: bool,
    catenate_all: bool,
    preserve_original: bool,
    split_on_case_change: bool,
    split_on_numerics: bool,
    possessive: bool,
    adjust_offsets: bool,
    ignore_keywords: bool,
    protected: std::sync::Arc<WordSet>,
    /// Characters that count as something else than usual.
    table: Option<HashMap<char, u8>>,
}

/// A run of characters of a word.
#[derive(Clone, Copy)]
struct Run {
    start: usize,
    end: usize,
    kind: u8,
}

/// A token to be, with byte offsets in the word and, in a graph, the parts
/// it stands for.
struct Part {
    text: String,
    from: usize,
    to: usize,
    start: usize,
    end: usize,
    joined: bool,
    /// How far it goes on from the token before; not for the graph.
    step: usize,
}

impl Delimiter {
    pub(crate) fn build(options: &Options, graph: bool) -> Result<Self> {
        let protected = options.list("protected_words").unwrap_or_default();
        Ok(Self {
            graph,
            one_place: false,
            word_parts: options.flag("generate_word_parts", true)?,
            number_parts: options.flag("generate_number_parts", true)?,
            catenate_words: options.flag("catenate_words", false)?,
            catenate_numbers: options.flag("catenate_numbers", false)?,
            catenate_all: options.flag("catenate_all", false)?,
            preserve_original: options.flag("preserve_original", false)?,
            split_on_case_change: options.flag("split_on_case_change", true)?,
            split_on_numerics: options.flag("split_on_numerics", true)?,
            possessive: options.flag("stem_english_possessive", true)?,
            adjust_offsets: options.flag("adjust_offsets", true)?,
            ignore_keywords: graph && options.flag("ignore_keywords", false)?,
            protected: WordSet::new(protected, options.flag("protected_words_case", false)?).into(),
            table: options
                .list("type_table")
                .filter(|rules| !rules.is_empty())
                .map(|r| table(&r))
                .transpose()?,
        })
    }

    /// Whether something is left of every word that begins with an ASCII
    /// letter or digit.
    pub(crate) fn keeps_words(&self) -> bool {
        self.word_parts && self.number_parts && self.table.is_none()
    }

    /// The same for an index: a query that finds the whole word in one
    /// place finds its parts there too.
    pub(crate) fn in_one_place(&self) -> Self {
        let adjust_offsets = self.adjust_offsets || !self.graph;
        Self { graph: true, one_place: true, adjust_offsets, ..self.clone() }
    }

    pub(crate) fn apply(&self, tokens: Tokens) -> Tokens {
        let mut out =
            Writer { list: Vec::with_capacity(tokens.list.len() * 2), next: 0, pending: 0, first: true };
        let mut before = 0;
        for token in tokens.list {
            let step = (token.position + 1).saturating_sub(before);
            before = token.position + 1;
            if self.ignore_keywords && token.keyword {
                out.push(token, step);
                continue;
            }
            out.pending += step;
            let runs = self.runs(&token.text);
            let whole = matches!(runs[..], [Run { start: 0, end, .. }] if end == token.text.len());
            if whole || self.protected.contains(&token.text) {
                let step = std::mem::take(&mut out.pending);
                out.push(token, step);
            } else if runs.is_empty() {
                self.only_delimiters(token, step, &mut out);
            } else if self.one_place {
                self.in_place(token, &runs, tokens.repeats, &mut out);
            } else if self.graph {
                self.as_graph(token, &runs, &mut out);
            } else {
                self.as_list(token, &runs, &mut out);
            }
        }
        let dropped = tokens.end.saturating_sub(before);
        Tokens { end: out.next + dropped, list: out.list, ..tokens }
    }

    fn only_delimiters(&self, token: Token, step: usize, out: &mut Writer) {
        if self.preserve_original {
            let pending = std::mem::take(&mut out.pending);
            out.push(token, if self.graph && !self.one_place { step } else { pending });
        } else if !self.graph && step == 1 && !out.first {
            // Dropped without a gap.
            out.pending -= 1;
        }
    }

    /// Every token at the place of the word, each text once unless they may
    /// be `repeated`.
    fn in_place(&self, token: Token, runs: &[Run], repeated: bool, out: &mut Writer) {
        let mut parts = self.graph_parts(&token, runs);
        match repeated {
            // Those of the text are in its order.
            true => parts.sort_by_key(|part| (part.start, std::cmp::Reverse(part.end))),
            false => parts.sort_by_key(|part| part.joined),
        }
        let adjust = self.adjusts(&token);
        let mut step = std::mem::take(&mut out.pending);
        let from = out.list.len();
        for part in parts {
            if repeated || !out.list[from..].iter().any(|token| token.text == part.text) {
                let mut new = token.with_text(part.text);
                if adjust {
                    (new.start, new.end) = (token.start + part.start, token.start + part.end);
                }
                out.push(new, std::mem::take(&mut step));
            }
        }
        out.pending = step;
    }

    /// Whether the parts of a token have places of their own in the text,
    /// which is not known if a filter has changed its length.
    fn adjusts(&self, token: &Token) -> bool {
        self.adjust_offsets && token.end - token.start == token.text.len()
    }

    fn as_graph(&self, token: Token, runs: &[Run], out: &mut Writer) {
        let mut parts = self.graph_parts(&token, runs);
        let sorted = usize::from(self.preserve_original);
        parts[sorted..].sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        let adjust = self.adjusts(&token);
        let mut from = 0;
        for part in parts {
            let mut new = token.with_text(part.text);
            new.keyword = token.keyword;
            if adjust {
                (new.start, new.end) = (token.start + part.start, token.start + part.end);
            }
            // Offsets never go back.
            let last = out.list.last().map_or(0, |last| last.start);
            (new.start, new.end) = (new.start.max(last), new.end.max(last));
            new.length = (part.to - part.from) as u32;
            let step = std::mem::take(&mut out.pending) + part.from;
            out.push_back(new, step, from);
            from = part.from;
        }
    }

    /// The parts in the order they are found, each with where it starts and
    /// ends among them.
    fn graph_parts(&self, token: &Token, runs: &[Run]) -> Vec<Part> {
        let word = &token.text;
        let part = |text: &str, from, to, start, end, joined| Part {
            text: text.to_string(),
            from,
            to,
            start,
            end,
            joined,
            step: 0,
        };
        let mut parts = Vec::with_capacity(runs.len() + 1);
        if self.preserve_original {
            parts.push(part(word, 0, 1, 0, word.len(), false));
        }
        let mut place = 0;
        if self.is_single(word, runs) {
            parts.push(part(&word[runs[0].start..runs[0].end], 0, 1, runs[0].start, runs[0].end, false));
            place = 1;
        } else {
            let mut some = Joined::default();
            let mut all = Joined::default();
            let mut last_count = 0;
            let flush = |some: &mut Joined, place: &mut usize, parts: &mut Vec<Part>, last: &mut usize| {
                if some.count == 0 {
                    return;
                }
                if *place == some.place {
                    *place += 1;
                }
                *last = some.count;
                if some.count > 1 || !self.generates(some.kind) {
                    parts.push(part(&some.text, some.place, *place, some.start, some.end, true));
                }
                *some = Joined::default();
            };
            for run in runs {
                if some.count > 0 && some.kind & run.kind == 0 {
                    flush(&mut some, &mut place, &mut parts, &mut last_count);
                }
                if self.catenate_words && run.kind & LETTER != 0
                    || self.catenate_numbers && run.kind & DIGIT != 0
                {
                    some.add(word, run, place);
                }
                if self.catenate_all {
                    all.add(word, run, place);
                }
                if self.generates(run.kind) {
                    parts.push(part(&word[run.start..run.end], place, place + 1, run.start, run.end, false));
                    place += 1;
                }
            }
            flush(&mut some, &mut place, &mut parts, &mut last_count);
            if all.count > last_count {
                if place == all.place {
                    place += 1;
                }
                parts.push(part(&all.text, all.place, place, all.start, all.end, true));
            }
        }
        if self.preserve_original {
            parts[0].to = place.max(1);
        }
        parts
    }

    fn as_list(&self, token: Token, runs: &[Run], out: &mut Writer) {
        let word = token.text.clone();
        let moved = token.end - token.start != word.len();
        let mut plain = Token { keyword: false, payload: None, length: 1, ..token.clone() };
        if self.preserve_original {
            let step = std::mem::take(&mut out.pending);
            out.push(token.clone(), step);
        }
        if self.is_single(&word, runs) {
            let run = runs[0];
            plain.text = word[run.start..run.end].to_string();
            if !moved {
                plain.end = token.start + run.end;
            }
            if !moved || token.start + run.start <= token.end {
                plain.start = token.start + run.start;
            }
            let step = if self.preserve_original { 0 } else { std::mem::take(&mut out.pending).max(1) };
            out.push(plain, step);
            return;
        }
        let mut parts = self.list_parts(&word, runs, &mut out.pending);
        let start = |part: &Part| if moved { 0 } else { part.start };
        parts.sort_by(|a, b| start(a).cmp(&start(b)).then(b.step.cmp(&a.step)));
        for part in parts {
            let mut new = plain.with_text(part.text);
            if !moved {
                (new.start, new.end) = (token.start + part.start, token.start + part.end);
            }
            let step = if out.first { part.step.max(1) } else { part.step };
            out.push(new, step);
        }
    }

    fn list_parts(&self, word: &str, runs: &[Run], pending: &mut usize) -> Vec<Part> {
        let mut parts = Vec::with_capacity(runs.len());
        let mut some = Joined::default();
        let mut all = Joined::default();
        let mut last_count = 0;
        // Whether a token was made since the kind of the runs changed, and
        // whether one follows the original word.
        let (mut written, mut following) = (false, !self.preserve_original);
        let mut step = |joined: bool, written: &mut bool, pending: &mut usize| {
            if *written {
                let step = std::mem::take(pending);
                return if joined { 0 } else { step.max(1) };
            }
            *written = true;
            if !std::mem::replace(&mut following, true) {
                return 0;
            }
            std::mem::take(pending).max(1)
        };
        let part = |text: &str, start, end, joined, step| Part {
            text: text.to_string(),
            from: 0,
            to: 1,
            start,
            end,
            joined,
            step,
        };
        for run in runs.iter().map(Some).chain([None]) {
            if some.count > 0 && run.is_none_or(|run| some.kind & run.kind == 0) {
                last_count = some.count;
                if some.count > 1 || !self.generates(some.kind) {
                    let step = step(true, &mut written, pending);
                    *pending = 0;
                    parts.push(part(&some.text, some.start, some.end, true, step));
                }
                some = Joined::default();
                written &= run.is_none();
            }
            let Some(run) = run else { break };
            if self.catenate_words && run.kind & LETTER != 0 || self.catenate_numbers && run.kind & DIGIT != 0
            {
                some.add(word, run, 0);
            }
            if self.catenate_all {
                all.add(word, run, 0);
            }
            if self.generates(run.kind) {
                let step = step(false, &mut written, pending);
                parts.push(part(&word[run.start..run.end], run.start, run.end, false, step));
            }
        }
        if all.count > last_count {
            let step = step(true, &mut written, pending);
            *pending = 0;
            parts.push(part(&all.text, all.start, all.end, true, step));
        }
        parts
    }

    fn generates(&self, kind: u8) -> bool {
        self.word_parts && kind & LETTER != 0 || self.number_parts && kind & DIGIT != 0
    }

    /// Whether the word is one run, but for punctuation around it.
    fn is_single(&self, word: &str, runs: &[Run]) -> bool {
        let end = word.trim_end_matches(|c| self.kind(c) & DELIMITER != 0).len();
        let end = if self.is_possessive(word, end) { end - 2 } else { end };
        runs[0].end == end
    }

    /// Whether the text up to `end` ends in a possessive `'s`.
    fn is_possessive(&self, word: &str, end: usize) -> bool {
        let before = word[..end].strip_suffix("'s").or_else(|| word[..end].strip_suffix("'S"));
        self.possessive
            && before
                .and_then(|before| before.chars().next_back())
                .is_some_and(|c| self.kind(c) & LETTER != 0)
            && word[end..].chars().next().is_none_or(|c| self.kind(c) & DELIMITER != 0)
    }

    fn runs(&self, word: &str) -> Vec<Run> {
        let mut runs = Vec::new();
        let mut at = 0;
        while let Some(skipped) = word[at..].find(|c| self.kind(c) & DELIMITER == 0) {
            let start = at + skipped;
            let mut kinds = word[start..].char_indices().map(|(i, c)| (start + i, self.kind(c)));
            let (_, first) = kinds.next().expect("a character was found");
            let mut last = first;
            let mut end = word.len();
            for (i, kind) in kinds {
                if self.breaks(last, kind) {
                    end = i;
                    break;
                }
                last = kind;
            }
            // Letters count as letters, whatever their case.
            runs.push(Run { start, end, kind: if first & LETTER != 0 { first | LETTER } else { first } });
            at = if word.len() >= end + 2
                && word.is_char_boundary(end + 2)
                && self.is_possessive(word, end + 2)
            {
                end + 2
            } else {
                end
            };
        }
        runs
    }

    fn breaks(&self, last: u8, next: u8) -> bool {
        let letter = |kind: u8| kind & LETTER != 0;
        let digit = |kind: u8| kind & DIGIT != 0;
        if last & next != 0 {
            false
        } else if letter(last) && letter(next) {
            // `Word` is one run: a capital goes with what follows.
            self.split_on_case_change && last & UPPER == 0
        } else if letter(last) && digit(next) || digit(last) && letter(next) {
            self.split_on_numerics
        } else {
            true
        }
    }

    fn kind(&self, c: char) -> u8 {
        if c.is_ascii_lowercase() && self.table.is_none() {
            return LOWER;
        }
        match &self.table {
            Some(table) => table.get(&c).copied().unwrap_or_else(|| by_category(c)),
            None if c < '\u{100}' => match c {
                _ if c.is_lowercase() => LOWER,
                _ if c.is_uppercase() => UPPER,
                _ if c.is_ascii_digit() => DIGIT,
                _ => DELIMITER,
            },
            None => by_category(c),
        }
    }
}

fn by_category(c: char) -> u8 {
    use GeneralCategory::*;
    if c > '\u{ffff}' {
        // Lucene sees half of the character, which could be anything.
        return LETTER | DIGIT;
    }
    match crate::unicode::category(c) {
        LowercaseLetter => LOWER,
        UppercaseLetter => UPPER,
        TitlecaseLetter | ModifierLetter | OtherLetter | NonspacingMark | EnclosingMark | SpacingMark => {
            LETTER
        }
        DecimalNumber | LetterNumber | OtherNumber => DIGIT,
        _ => DELIMITER,
    }
}

/// Rules like `$ => DIGIT`.
fn table(rules: &[String]) -> Result<HashMap<char, u8>> {
    let mut table = HashMap::new();
    for rule in rules {
        let invalid = |why: &str| bad(format!("Invalid Mapping Rule : [{rule}]{why}"));
        let (character, kind) = rule.rsplit_once("=>").ok_or_else(|| invalid(""))?;
        let character = crate::chars::unescape(character.trim())?;
        let mut characters = character.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return Err(invalid(". Only a single character is allowed."));
        };
        let kind = match kind.trim() {
            "LOWER" => LOWER,
            "UPPER" => UPPER,
            "ALPHA" => LETTER,
            "DIGIT" => DIGIT,
            "ALPHANUM" => LETTER | DIGIT,
            "SUBWORD_DELIM" => DELIMITER,
            _ => return Err(invalid(". Illegal type.")),
        };
        table.insert(character, kind);
    }
    Ok(table)
}

/// Runs put together again.
#[derive(Default)]
struct Joined {
    text: String,
    kind: u8,
    count: usize,
    start: usize,
    end: usize,
    place: usize,
}

impl Joined {
    fn add(&mut self, word: &str, run: &Run, place: usize) {
        if self.count == 0 {
            (self.start, self.kind, self.place) = (run.start, run.kind, place);
        }
        self.text.push_str(&word[run.start..run.end]);
        self.end = run.end;
        self.count += 1;
    }
}

/// Collects tokens by how far each goes on from the one before.
struct Writer {
    list: Vec<Token>,
    /// One past the position of the last token.
    next: usize,
    /// Steps of tokens that were dropped.
    pending: usize,
    first: bool,
}

impl Writer {
    fn push(&mut self, token: Token, step: usize) {
        self.push_back(token, step, 0);
    }

    fn push_back(&mut self, token: Token, step: usize, back: usize) {
        self.next = (self.next + step).saturating_sub(back);
        self.list.push(Token { position: self.next.saturating_sub(1), ..token });
        self.first = false;
    }
}
