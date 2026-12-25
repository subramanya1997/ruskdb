//! Where sentences and words end, so that fragments of a text begin and end
//! where a reader expects it.
//!
//! These are the rules of the Unicode standard for text segmentation as far
//! as they matter for fragments. Everything goes forward from an end that is
//! known, so a text is gone through once, however many fragments it has.

use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory as Category;

fn category(c: char) -> Category {
    CodePointMapData::<Category>::new().get(c)
}

fn char_at(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

/// Goes over all characters from `at` on that are of the given kind.
fn skip(text: &str, mut at: usize, of_kind: impl Fn(char) -> bool) -> usize {
    while let Some(c) = char_at(text, at).filter(|c| of_kind(*c)) {
        at += c.len_utf8();
    }
    at
}

/// What a character means for where a sentence ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Ends a sentence whatever follows, like `!`.
    End,
    /// Ends a sentence at once, like the danda.
    Bar,
    /// May end a sentence.
    Stop,
    Comma,
    Quote,
    Space,
    /// Belongs to the character before it.
    Attached,
    /// Ends a paragraph.
    Paragraph,
    Small,
    /// Any other letter.
    Letter,
    Number,
    Closing,
    Opening,
    Other,
}

fn part_of(c: char) -> Part {
    match c {
        '!' | '?' | '\u{3002}' | '\u{ff01}' | '\u{ff1f}' => Part::End,
        '\u{964}' | '\u{965}' => Part::Bar,
        '.' | '\u{ff0e}' => Part::Stop,
        ',' => Part::Comma,
        '"' | '\'' => Part::Quote,
        ' ' | '\t' | '\n' | '\r' | '\x0c' => Part::Space,
        'a'..='z' => Part::Small,
        'A'..='Z' => Part::Letter,
        '0'..='9' => Part::Number,
        ')' | ']' | '}' => Part::Closing,
        '(' | '[' | '{' => Part::Opening,
        '\0'..='\x7f' => Part::Other,
        _ => match category(c) {
            Category::NonspacingMark | Category::EnclosingMark | Category::Format => Part::Attached,
            Category::SpaceSeparator | Category::LineSeparator => Part::Space,
            Category::ParagraphSeparator => Part::Paragraph,
            Category::LowercaseLetter => Part::Small,
            Category::UppercaseLetter
            | Category::TitlecaseLetter
            | Category::ModifierLetter
            | Category::OtherLetter => Part::Letter,
            Category::DecimalNumber | Category::LetterNumber | Category::OtherNumber => Part::Number,
            Category::ClosePunctuation | Category::FinalPunctuation => Part::Closing,
            Category::OpenPunctuation | Category::InitialPunctuation => Part::Opening,
            _ => Part::Other,
        },
    }
}

/// Whether a character that can end a sentence may begin with this byte.
/// Nearly all of a text is passed over by this alone.
const MAY_END: [bool; 256] = {
    let mut table = [false; 256];
    let begins = [b'.', b'!', b'?', 0xe0, 0xe2, 0xe3, 0xef];
    let mut i = 0;
    while i < begins.len() {
        table[begins[i] as usize] = true;
        i += 1;
    }
    table
};

/// Where the sentence ends that begins at `from`: where the next one begins,
/// or the end of the text.
fn sentence_end(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut at = from;
    loop {
        match bytes[at..].iter().position(|byte| MAY_END[usize::from(*byte)]) {
            Some(more) => at += more,
            None => return text.len(),
        }
        let c = char_at(text, at).unwrap_or('.');
        let after = at + c.len_utf8();
        match part_of(c) {
            Part::Paragraph => return after,
            Part::Bar => {
                let end = skip(text, after, |c| matches!(part_of(c), Part::Space | Part::Attached));
                return match char_at(text, end) {
                    Some(c) if part_of(c) == Part::Paragraph => end + c.len_utf8(),
                    _ => end,
                };
            }
            Part::End | Part::Stop => match after_stop(text, at) {
                Ok(end) => return end,
                Err(on) => at = on,
            },
            _ => at = after,
        }
    }
}

/// Where the sentence ends that the character at `from` may end, or where to
/// go on if it does not.
fn after_stop(text: &str, from: usize) -> Result<usize, usize> {
    let mut stops = from;
    let (mut ends, mut last) = (false, Part::Stop);
    while let Some(c) = char_at(text, stops) {
        let part = part_of(c);
        match part {
            Part::End => ends = true,
            Part::Stop | Part::Closing | Part::Quote | Part::Attached => {}
            _ => break,
        }
        last = part;
        stops += c.len_utf8();
    }
    let mut spaces = 0;
    let mut at = stops;
    while let Some(c) = char_at(text, at) {
        match part_of(c) {
            Part::Space => spaces += 1,
            Part::Attached => {}
            _ => break,
        }
        at += c.len_utf8();
    }
    let Some(next) = char_at(text, at) else { return Ok(at) };
    let part = part_of(next);
    if part == Part::Paragraph {
        return Ok(at + next.len_utf8());
    }
    let is_letter = |part: Part| matches!(part, Part::Small | Part::Letter);
    let is_around = |part: Part| matches!(part, Part::Opening | Part::Other | Part::Quote);
    let begins = match part {
        _ if ends => true,
        part if spaces > 1 && is_letter(part) => true,
        part if spaces > 1 && is_around(part) => {
            char_at(text, at + next.len_utf8()).is_some_and(|c| part_of(c) == Part::Space)
        }
        _ => false,
    };
    let begins = begins
        || (part == Part::Letter && at > stops)
        || (at == stops && is_letter(part) && last == Part::Quote)
        || (is_around(part) && {
            // What is around a word goes with it.
            let word = skip(text, at, |c| part_of(c) == Part::Attached || is_around(part_of(c)));
            char_at(text, word).is_none_or(|c| is_letter(part_of(c)))
        });
    if begins { Ok(at) } else { Err(at) }
}

/// The sentences of a text, from the front to the back.
pub(super) struct Sentences<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

impl<'a> Sentences<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, start: 0, end: sentence_end(text, 0) }
    }

    /// Start and end of the sentence that this place is in, which must not
    /// be before one that was asked for earlier.
    pub fn at(&mut self, place: usize) -> (usize, usize) {
        while self.end <= place && self.end < self.text.len() {
            (self.start, self.end) = (self.end, sentence_end(self.text, self.end));
        }
        (self.start, self.end)
    }

    pub fn end(&self) -> usize {
        self.end
    }

    /// Makes one of all sentences up to there.
    pub fn join_to(&mut self, end: usize) {
        self.end = end;
    }

    /// Where the sentence after the present one ends, if there is one and it
    /// is not longer than so many bytes.
    pub fn following(&self, most: usize) -> Option<usize> {
        if self.end >= self.text.len() {
            return None;
        }
        // A bit more, as what ends a sentence depends on what follows.
        let mut enough = self.end.saturating_add(most).saturating_add(64).min(self.text.len());
        while !self.text.is_char_boundary(enough) {
            enough += 1;
        }
        let end = sentence_end(&self.text[..enough], self.end);
        (end - self.end <= most).then_some(end)
    }
}

/// What a character means for where a word ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece {
    Letter,
    Digit,
    /// Belongs to the character before it.
    Attached,
    /// Joins two letters.
    JoinsLetters,
    /// Joins two digits.
    JoinsDigits,
    /// Joins either.
    Joins,
    /// A full stop, which also does that and may begin a number.
    Stop,
    /// Belongs to the number after it.
    BeforeNumber,
    /// Belongs to the number before it.
    AfterNumber,
    /// Belongs to the letters before it.
    AfterLetters,
    Hiragana,
    Katakana,
    /// Goes with either of these two.
    Kana,
    Ideograph,
    Space,
    Other,
}

fn piece_of(c: char) -> Piece {
    match c {
        'a'..='z' | 'A'..='Z' => Piece::Letter,
        '0'..='9' => Piece::Digit,
        '\0'..=' ' | '\x7f' => Piece::Space,
        '.' => Piece::Stop,
        '\'' | '"' => Piece::Joins,
        ',' | '\u{66b}' => Piece::JoinsDigits,
        '-' | '_' | '\u{ad}' | '\u{2027}' => Piece::JoinsLetters,
        '#' | '$' => Piece::BeforeNumber,
        '%' | '&' | '\u{66a}' | '\u{2030}' | '\u{2031}' | '¢' => Piece::AfterNumber,
        '\0'..='\x7f' => Piece::Other,
        '\u{964}' | '\u{965}' => Piece::AfterLetters,
        '\u{30fb}' | '\u{30fc}' => Piece::Kana,
        '\u{3005}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2ffff}' => Piece::Ideograph,
        _ => match category(c) {
            Category::NonspacingMark | Category::EnclosingMark | Category::Format => Piece::Attached,
            _ if ('\u{3041}'..='\u{309f}').contains(&c) => Piece::Hiragana,
            _ if ('\u{30a0}'..='\u{30ff}').contains(&c) => Piece::Katakana,
            Category::UppercaseLetter
            | Category::LowercaseLetter
            | Category::TitlecaseLetter
            | Category::ModifierLetter
            | Category::OtherLetter
            | Category::SpacingMark => Piece::Letter,
            Category::DecimalNumber | Category::LetterNumber | Category::OtherNumber => Piece::Digit,
            Category::ConnectorPunctuation | Category::DashPunctuation => Piece::JoinsLetters,
            Category::CurrencySymbol => Piece::BeforeNumber,
            Category::SpaceSeparator
            | Category::LineSeparator
            | Category::ParagraphSeparator
            | Category::Control => Piece::Space,
            _ => Piece::Other,
        },
    }
}

fn is_attached(c: char) -> bool {
    piece_of(c) == Piece::Attached
}

/// Where the word ends that begins at `from`. Spaces between words count as
/// one, and any other character is one by itself.
pub(super) fn word_end(text: &str, from: usize) -> usize {
    let Some(first) = char_at(text, from) else { return from };
    let mut at = from + first.len_utf8();
    let mut piece = piece_of(first);
    if matches!(piece, Piece::BeforeNumber | Piece::Stop) {
        let number = skip(text, at, is_attached);
        match char_at(text, number).filter(|c| piece_of(*c) == Piece::Digit) {
            Some(digit) => (at, piece) = (number + digit.len_utf8(), Piece::Digit),
            None => return number,
        }
    }
    match piece {
        Piece::Letter | Piece::Digit | Piece::Attached => rest_of_word(text, at, piece),
        Piece::Hiragana | Piece::Katakana | Piece::Kana | Piece::Ideograph => {
            while let Some(c) = char_at(text, at) {
                match piece_of(c) {
                    Piece::Attached => {}
                    next if next == piece => {}
                    Piece::Kana if piece != Piece::Ideograph => {}
                    next @ (Piece::Hiragana | Piece::Katakana) if piece == Piece::Kana => piece = next,
                    _ => break,
                }
                at += c.len_utf8();
            }
            at
        }
        Piece::Space => skip(text, at, |c| piece_of(c) == Piece::Space),
        _ => skip(text, at, is_attached),
    }
}

/// The same after its first letter or digit.
fn rest_of_word(text: &str, mut at: usize, mut last: Piece) -> usize {
    while let Some(c) = char_at(text, at) {
        let piece = piece_of(c);
        let after = at + c.len_utf8();
        match piece {
            Piece::Letter | Piece::Digit => (at, last) = (after, piece),
            Piece::Attached => at = after,
            _ => {
                let next = skip(text, after, is_attached);
                let follows = char_at(text, next).is_some_and(|c| piece_of(c) == last);
                let joins = match piece {
                    Piece::Stop | Piece::Joins => follows,
                    Piece::JoinsLetters => follows && last == Piece::Letter,
                    Piece::JoinsDigits => follows && last == Piece::Digit,
                    _ => false,
                };
                match piece {
                    _ if joins => at = next,
                    Piece::AfterNumber if last == Piece::Digit => return next,
                    Piece::AfterLetters if last == Piece::Letter => return next,
                    _ => return at,
                }
            }
        }
    }
    at
}

/// The start of a word at or before a place, but not before `floor`, which
/// is one as well. A space parts words whatever is around it.
fn word_near(text: &str, floor: usize, place: usize) -> usize {
    let bytes = text.as_bytes();
    let back = |mut at: usize, spaces: bool| {
        while at > floor && bytes[at - 1].is_ascii_whitespace() == spaces {
            at -= 1;
        }
        at
    };
    back(back(place, true), false)
}

/// The last place before this one where a word ends, but not before `floor`.
pub(super) fn word_before(text: &str, floor: usize, place: usize) -> usize {
    let (mut last, mut at) = (floor, word_near(text, floor, place));
    while at < place {
        last = at;
        at = word_end(text, at);
    }
    last
}

/// The first place after this one where a word ends. A word begins at
/// `floor`, which is not after it.
pub(super) fn word_after(text: &str, floor: usize, place: usize) -> usize {
    let mut at = word_near(text, floor, place);
    while at <= place && at < text.len() {
        at = word_end(text, at);
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentences(text: &str) -> Vec<&str> {
        let (mut out, mut at) = (Vec::new(), 0);
        while at < text.len() {
            let end = sentence_end(text, at);
            assert_eq!(Sentences::new(text).at(at), (at, end), "{text}");
            out.push(&text[at..end]);
            at = end;
        }
        out
    }

    fn words(text: &str) -> Vec<&str> {
        let (mut out, mut at) = (Vec::new(), 0);
        while at < text.len() {
            let end = word_end(text, at);
            assert!(end > at);
            out.push(&text[at..end]);
            at = end;
        }
        out
    }

    /// Checked against Elasticsearch 9.6 on random texts of such characters.
    #[test]
    fn sentences_end() {
        for (text, expected) in [
            ("One. Two! three? Four", vec!["One. ", "Two! ", "three? ", "Four"]),
            ("Weighs 1.5 kg, e.g. for you.", vec!["Weighs 1.5 kg, e.g. for you."]),
            ("Dr. No came. he left.  so", vec!["Dr. ", "No came. he left.  ", "so"]),
            ("He said \"no.\" Then (yes.) 3. 4", vec!["He said \"no.\" ", "Then (yes.) 3. 4"]),
            ("a line\nand another.\nThen", vec!["a line\nand another.\n", "Then"]),
            ("a. (b) c. (3) d. - e", vec!["a. ", "(b) c. (3) d. - e"]),
            ("one\u{2029}two.\u{2029}three", vec!["one\u{2029}", "two.\u{2029}", "three"]),
            ("\u{4e2d}\u{3002}\u{6587}\u{ff01}", vec!["\u{4e2d}\u{3002}", "\u{6587}\u{ff01}"]),
            ("\u{915}\u{964} \u{916}", vec!["\u{915}\u{964} ", "\u{916}"]),
            ("...", vec!["..."]),
        ] {
            assert_eq!(sentences(text), expected);
        }
    }

    #[test]
    fn a_sentence_that_follows_must_fit() {
        let text = "One. Two three. Four";
        let mut sentences = Sentences::new(text);
        assert_eq!(sentences.following(10), None);
        assert_eq!(sentences.following(11), Some(16));
        assert_eq!(sentences.at(5), (5, 16));
        assert_eq!(sentences.following(4), Some(20));
        assert_eq!(sentences.at(17), (16, 20));
        assert_eq!(sentences.following(100), None);
    }

    #[test]
    fn words_end() {
        for (text, expected) in [
            ("a  bc,d", vec!["a", "  ", "bc", ",", "d"]),
            (
                "well-known don't 3,5 $2.50 10% a.b",
                vec!["well-known", " ", "don't", " ", "3,5", " ", "$2.50", " ", "10%", " ", "a.b"],
            ),
            ("end. (x) a - b", vec!["end", ".", " ", "(", "x", ")", " ", "a", " ", "-", " ", "b"]),
            ("e\u{301}t\u{e9}", vec!["e\u{301}t\u{e9}"]),
            (
                "\u{4e2d}\u{6587}\u{304b}\u{306a}\u{30ab}\u{30fc}a",
                vec!["\u{4e2d}\u{6587}", "\u{304b}\u{306a}", "\u{30ab}\u{30fc}", "a"],
            ),
        ] {
            assert_eq!(words(text), expected);
        }
    }

    /// From wherever it begins, going back to a space finds the same ends as
    /// going through the whole text.
    #[test]
    fn words_near_a_place() {
        let text = " well-known  \u{4e2d}\u{304b}. $2.50, a.b\t(x)  \u{e9}t\u{e9} ";
        let mut ends: Vec<usize> = words(text).iter().map(|word| word.len()).collect();
        ends.iter_mut().fold(0, |at, end| {
            *end += at;
            *end
        });
        ends.insert(0, 0);
        for place in 0..text.len() {
            let before = ends.iter().rev().find(|end| **end < place).copied().unwrap_or(0);
            let after = *ends.iter().find(|end| **end > place).unwrap();
            assert_eq!((word_before(text, 0, place), word_after(text, 0, place)), (before, after), "{place}");
        }
    }
}
