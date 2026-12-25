//! Words as the `standard` tokenizer finds them: Unicode's rules for word
//! boundaries (UAX #29) the way Lucene applies them, which gives every token
//! a type as well. Scripts written without spaces are cut into characters
//! (Chinese, Hiragana) or left in one piece (Thai).

use std::sync::LazyLock;

use icu_properties::props::{Emoji, EmojiModifier, ExtendedPictographic, LineBreak, Script, WordBreak};
use icu_properties::{CodePointMapData, CodePointSetData};

use crate::addresses::Found;
use crate::{Kind, unicode};

/// What a character does at a word boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Other,
    Letter,
    Hangul,
    Hebrew,
    Numeric,
    Katakana,
    /// `_` and its like, which join words.
    Joiner,
    /// Inside a word only between letters: `:`.
    MidLetter,
    /// Only between digits: `,`.
    MidNumber,
    /// Between either: `.`.
    MidBoth,
    SingleQuote,
    DoubleQuote,
    /// Accents and other marks, which belong to the character before.
    Extend,
    Han,
    Hiragana,
    SoutheastAsian,
    Regional,
    Pictograph,
}

use Class::*;

/// Text beyond this has only Chinese characters in it.
const TABLE_SIZE: u32 = 0x20000;

static CLASSES: LazyLock<Vec<Class>> =
    LazyLock::new(|| (0..TABLE_SIZE).map(|c| char::from_u32(c).map_or(Other, classify)).collect());

fn classify(c: char) -> Class {
    let script = CodePointMapData::<Script>::new().get(c);
    match CodePointMapData::<WordBreak>::new().get(c) {
        WordBreak::ALetter if script == Script::Hangul => Hangul,
        WordBreak::ALetter => Letter,
        WordBreak::HebrewLetter => Hebrew,
        WordBreak::Numeric => Numeric,
        WordBreak::Katakana => Katakana,
        WordBreak::ExtendNumLet => Joiner,
        WordBreak::MidLetter => MidLetter,
        WordBreak::MidNum => MidNumber,
        WordBreak::MidNumLet => MidBoth,
        WordBreak::SingleQuote => SingleQuote,
        WordBreak::DoubleQuote => DoubleQuote,
        WordBreak::RegionalIndicator => Regional,
        WordBreak::Extend | WordBreak::Format | WordBreak::ZWJ => Extend,
        _ if script == Script::Han => Han,
        _ if script == Script::Hiragana => Hiragana,
        _ if CodePointMapData::<LineBreak>::new().get(c) == LineBreak::ComplexContext => SoutheastAsian,
        _ if CodePointSetData::new::<ExtendedPictographic>().contains(c)
            && CodePointSetData::new::<Emoji>().contains(c) =>
        {
            Pictograph
        }
        _ => Other,
    }
}

/// Reads a text with the class of each character.
struct Reader<'a> {
    text: &'a str,
    classes: &'static [Class],
}

impl Reader<'_> {
    /// The character at `at`, its class, and where the next one starts.
    fn read(&self, at: usize) -> Option<(char, Class, usize)> {
        let byte = *self.text.as_bytes().get(at)?;
        if byte.is_ascii() {
            return Some((byte as char, self.classes[byte as usize], at + 1));
        }
        let c = self.text[at..].chars().next()?;
        let class = match self.classes.get(c as usize) {
            Some(class) => *class,
            None => classify(c),
        };
        Some((c, class, at + c.len_utf8()))
    }

    /// Past the marks that belong to the character before `at`.
    fn past_marks(&self, mut at: usize) -> usize {
        while let Some((_, Extend, next)) = self.read(at) {
            at = next;
        }
        at
    }

    fn past_joiners(&self, mut at: usize) -> usize {
        while let Some((Joiner, next)) = self.step(at) {
            at = next;
        }
        at
    }

    /// The class of the character at `at`, and where it and its marks end.
    fn step(&self, at: usize) -> Option<(Class, usize)> {
        let (_, class, next) = self.read(at)?;
        Some((class, self.past_marks(next)))
    }

    /// Where the token starting at `at` ends, and its kind. Nothing when
    /// no token starts there.
    fn token(&self, at: usize) -> Option<(usize, Kind)> {
        let (c, class, next) = self.read(at)?;
        match class {
            Letter | Hangul | Hebrew | Katakana | Joiner => self.word(at),
            Numeric => match (self.word(at), self.keycap(next)) {
                (Some((end, _)), Some(keycap)) if keycap >= end => Some((keycap, Kind::Emoji)),
                (word, _) => word,
            },
            Han => Some((self.past_marks(next), Kind::Ideographic)),
            Hiragana => Some((self.past_marks(next), Kind::Hiragana)),
            SoutheastAsian => {
                let mut end = self.past_marks(next);
                while let Some((SoutheastAsian, next)) = self.step(end) {
                    end = next;
                }
                Some((end, Kind::SoutheastAsian))
            }
            Regional => match self.step(self.past_marks(next)) {
                Some((Regional, end)) => Some((end, Kind::Emoji)),
                _ => None,
            },
            Pictograph => Some((self.emoji(next), Kind::Emoji)),
            _ if matches!(c, '#' | '*') => self.keycap(next).map(|end| (end, Kind::Emoji)),
            _ => None,
        }
    }

    /// The end of a key such as `1️⃣`, after its digit.
    fn keycap(&self, at: usize) -> Option<usize> {
        let rest = &self.text[at..];
        let rest = rest.strip_prefix('\u{fe0f}').unwrap_or(rest);
        rest.starts_with('\u{20e3}').then(|| self.past_marks(self.text.len() - rest.len()))
    }

    /// The end of an emoji, after its first character: its variations, and
    /// those joined to it.
    fn emoji(&self, mut at: usize) -> usize {
        loop {
            while let Some((c, class, next)) = self.read(at) {
                let modifier = CodePointSetData::new::<EmojiModifier>().contains(c);
                if class != Extend && !modifier {
                    break;
                }
                at = next;
            }
            let joined = self.text[..at].ends_with('\u{200d}');
            match self.read(at) {
                Some((_, Pictograph, next)) if joined => at = next,
                _ => return at,
            }
        }
    }

    /// The end of the word at `at` if it is one of plain ASCII letters and
    /// digits, at most `longest`, with nothing after it that could join.
    /// Most words are.
    fn plain_word(&self, at: usize, longest: usize) -> Option<(usize, Kind)> {
        let bytes = self.text.as_bytes();
        let seen = bytes[at..].iter().take(longest);
        let length = seen.take_while(|byte| byte.is_ascii_alphanumeric()).count();
        let end = at + length;
        let alone =
            bytes.get(end).is_none_or(|byte| byte.is_ascii() && self.classes[*byte as usize] == Other);
        if length == 0 || !alone {
            return None;
        }
        let digits = bytes[at..end].iter().all(u8::is_ascii_digit);
        Some((end, if digits { Kind::Num } else { Kind::AlphaNum }))
    }

    /// Past the spaces and signs at `at` that are in no token.
    fn past_others(&self, at: usize) -> usize {
        let other = |byte: &&u8| {
            byte.is_ascii() && !matches!(byte, b'#' | b'*') && self.classes[**byte as usize] == Other
        };
        at + self.text.as_bytes()[at..].iter().take_while(other).count()
    }

    fn word(&self, start: usize) -> Option<(usize, Kind)> {
        let bytes = self.text.as_bytes();
        let (first, mut end) = self.step(start)?;
        let mut previous = first;
        // What the word is made of so far.
        let mut joiners = first == Joiner;
        let mut numeric = first == Numeric || first == Joiner;
        let mut anything = first != Joiner;
        let mut same = true;
        // Set after a Hebrew letter and a quote, when anything may follow.
        let mut quoted = false;
        loop {
            // Runs of plain letters are most of all text.
            if previous == Letter {
                while bytes.get(end).is_some_and(u8::is_ascii_alphabetic) {
                    end += 1;
                }
                end = self.past_marks(end);
            }
            let Some((class, next)) = self.step(end) else { break };
            let letter = |class| matches!(class, Letter | Hangul | Hebrew);
            let after = |wanted: &dyn Fn(Class) -> bool| self.step(next).filter(|(class, _)| wanted(*class));
            let was_letter = letter(previous) && !quoted;
            let (joined, now) = match class {
                Letter | Hangul | Hebrew | Numeric if previous != Katakana => (true, (class, next)),
                Katakana if matches!(previous, Katakana | Joiner) => (true, (class, next)),
                Joiner => (true, (class, next)),
                MidLetter | MidBoth | SingleQuote if was_letter && after(&letter).is_some() => {
                    (true, after(&letter)?)
                }
                MidNumber | MidBoth | SingleQuote if previous == Numeric => {
                    match after(&|class| class == Numeric) {
                        Some(now) => (true, now),
                        None => (false, (class, next)),
                    }
                }
                SingleQuote if previous == Hebrew && !quoted => {
                    quoted = true;
                    end = next;
                    same = false;
                    numeric = false;
                    continue;
                }
                DoubleQuote if previous == Hebrew && !quoted => match after(&|class| class == Hebrew) {
                    Some(now) => (true, now),
                    None => (false, (class, next)),
                },
                _ => (false, (class, next)),
            };
            if !joined {
                break;
            }
            same &= class == first;
            joiners |= now.0 == Joiner;
            numeric &= matches!(now.0, Numeric | Joiner);
            anything |= now.0 != Joiner;
            quoted = false;
            (previous, end) = now;
        }
        if !anything {
            return None;
        }
        let kind = match first {
            _ if numeric => Kind::Num,
            Hangul if same && !joiners => Kind::Hangul,
            Katakana if same && !joiners => Kind::Katakana,
            _ => Kind::AlphaNum,
        };
        Some((end, kind))
    }
}

/// Looks in a text for a token of another sort that starts at a place.
pub(crate) type Look<'a> = &'a dyn Fn(&str, usize) -> Option<Found>;

/// Calls `emit(start, end, kind)` for each word. Those longer than
/// `max_length` UTF-16 units are cut. What
/// `other` finds counts if it reaches as far.
pub(crate) fn tokenize(
    text: &str,
    max_length: usize,
    other: Option<Look<'_>>,
    emit: &mut dyn FnMut(usize, usize, Kind),
) {
    let classes = CLASSES.as_slice();
    let longest = |text: &str, at: usize| {
        let word = Reader { text, classes }.token(at);
        match (other.and_then(|other| other(text, at)), word) {
            (Some(other), Some(word)) if other.reach < word.0 => Some(word),
            (Some(other), _) => Some((other.end, other.kind)),
            (None, word) => word,
        }
    };
    let reader = Reader { text, classes };
    let mut at = 0;
    loop {
        if other.is_none() {
            at = reader.past_others(at);
            if let Some((end, kind)) = reader.plain_word(at, max_length) {
                emit(at, end, kind);
                at = end;
                continue;
            }
        }
        let Some((_, class, next)) = reader.read(at) else { return };
        // Lucene sees no more of the text at a time than a token may have,
        // and going on to the end of a huge one for each piece takes ages.
        // This is at least as much.
        let most = at.saturating_add(max_length.saturating_mul(3)).min(text.len());
        let window = &text[..text.floor_char_boundary(most)];
        let mut found = longest(window, at);
        if let Some((end, _)) = found
            && end - at > max_length
        {
            let limit = at + unicode::utf16_prefix(&window[at..], max_length).len();
            if end > limit {
                found = longest(&window[..limit], at);
            }
        }
        at = match found {
            Some((end, kind)) => {
                emit(at, end, kind);
                end
            }
            None if class == Joiner => {
                let end = reader.past_joiners(next);
                // A word may still begin with the last of them, as many as
                // leave room for something else.
                let last = max_length.checked_sub(2).and_then(|n| text[at..end].char_indices().rev().nth(n));
                match last {
                    Some((skipped, _)) if skipped > 0 => at + skipped,
                    _ => end,
                }
            }
            None => next,
        };
    }
}
