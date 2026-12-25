//! Filters that make different ways to write a letter the same, by the
//! rules Lucene has for each language and script.

use std::collections::HashMap;
use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;

use crate::filters::WordSet;
use crate::unicode;

pub(crate) const FRENCH_ARTICLES: &[&str] =
    &["l", "m", "t", "qu", "n", "s", "j", "d", "c", "jusqu", "quoiqu", "lorsqu", "puisqu"];

pub(crate) fn trim(text: &mut String) {
    // What Java's `trim` takes off: control characters and the space.
    let trimmed = text.trim_matches(|c| c <= ' ');
    if trimmed.len() < text.len() {
        *text = trimmed.to_string();
    }
}

/// The article before an apostrophe: `l'avion` becomes `avion`.
pub(crate) fn elide(text: &mut String, articles: &WordSet) {
    if let Some(at) = text.find(['\'', '\u{2019}'])
        && articles.contains(&text[..at])
    {
        let mark = if text[at..].starts_with('\'') { 1 } else { 3 };
        text.drain(..at + mark);
    }
}

/// What follows an apostrophe, which in Turkish is a suffix to a name.
pub(crate) fn apostrophe(text: &mut String) {
    if let Some(at) = text.find(['\'', '\u{2019}']) {
        text.truncate(at);
    }
}

/// Changes each character for itself; `None` drops it.
fn map(text: &mut String, change: impl Fn(char) -> Option<char>) {
    if text.chars().any(|c| change(c) != Some(c)) {
        *text = text.chars().filter_map(change).collect();
    }
}

pub(crate) fn digits(text: &mut String) {
    if !text.is_ascii() {
        map(text, |c| Some(unicode::digit_value(c).map_or(c, |digit| char::from(b'0' + digit))));
    }
}

/// Wide Latin letters to normal ones, and narrow Katakana to wide.
pub(crate) fn width(text: &mut String) {
    if text.is_ascii() {
        return;
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{ff01}'..='\u{ff5e}' => out.extend(char::from_u32(c as u32 - 0xfee0)),
            // A mark for the letter before.
            '\u{ff9e}' | '\u{ff9f}' => {
                let mark = if c == '\u{ff9e}' { '\u{3099}' } else { '\u{309a}' };
                let marked = out.chars().last().and_then(|last| {
                    // Lucene does not know the marked wa and its row.
                    let known = !matches!(last, 'ワ' | 'ヰ' | 'ヱ' | 'ヲ') || mark == '\u{309a}';
                    unicode_normalization::char::compose(last, mark).filter(|_| known)
                });
                match marked {
                    Some(marked) => {
                        out.pop();
                        out.push(marked);
                    }
                    None => out.push(mark),
                }
            }
            '\u{ff65}'..='\u{ff9d}' => out.extend(c.nfkc()),
            c => out.push(c),
        }
    }
    *text = out;
}

pub(crate) fn turkish_lowercase(text: &mut String) {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != 'I' {
            out.push(unicode::lower(c));
            continue;
        }
        // A dot above that follows makes it the other letter.
        let mut marks: Vec<char> = Vec::new();
        while let Some(mark) = chars.next_if(|c| unicode_normalization::char::is_combining_mark(*c)) {
            marks.push(mark);
        }
        match marks.iter().position(|mark| *mark == '\u{307}') {
            Some(dot) => {
                marks.remove(dot);
                out.push('i');
            }
            None => out.push('ı'),
        }
        out.extend(marks);
    }
    *text = out;
}

pub(crate) fn irish_lowercase(text: &mut String) {
    let mut chars = text.chars();
    let prothesis = matches!(chars.next(), Some('n' | 't'))
        && matches!(chars.next(), Some('A' | 'E' | 'I' | 'O' | 'U' | 'Á' | 'É' | 'Í' | 'Ó' | 'Ú'));
    if prothesis {
        text.insert(1, '-');
    }
    // This one looks at UTF-16 units, so it leaves rarer scripts alone.
    map(text, |c| Some(if c <= '\u{ffff}' { unicode::lower(c) } else { c }));
}

/// Lowercase without accents and without the final form of sigma.
pub(crate) fn greek_lowercase(text: &mut String) {
    map(text, |c| {
        Some(match c {
            'ς' => 'σ',
            'Ά' | 'ά' => 'α',
            'Έ' | 'έ' => 'ε',
            'Ή' | 'ή' => 'η',
            'Ί' | 'Ϊ' | 'ί' | 'ϊ' | 'ΐ' => 'ι',
            'Ύ' | 'Ϋ' | 'ύ' | 'ϋ' | 'ΰ' => 'υ',
            'Ό' | 'ό' => 'ο',
            'Ώ' | 'ώ' => 'ω',
            '\u{3a2}' => 'ς',
            c => unicode::lower(c),
        })
    });
}

/// `ß` as `ss`, and umlauts written with an `e` as without one, except
/// where the `e` is a letter of its own: after a `q`, or another vowel.
pub(crate) fn german(text: &mut String) {
    let mut out = String::with_capacity(text.len());
    // What the letter before allows: nothing, a vowel that may be an
    // umlaut, or a `u` that is not one.
    #[derive(PartialEq)]
    enum Before {
        Normal,
        Vowel,
        U,
    }
    let mut before = Before::Normal;
    for c in text.chars() {
        match c {
            'a' | 'o' => {
                before = Before::Vowel;
                out.push(c);
            }
            'u' => {
                before = if before == Before::Normal { Before::Vowel } else { Before::U };
                out.push(c);
            }
            'e' => {
                if before != Before::Vowel {
                    out.push(c);
                }
                before = Before::U;
            }
            'i' | 'q' | 'y' => {
                before = Before::U;
                out.push(c);
            }
            'ä' => {
                before = Before::U;
                out.push('a');
            }
            'ö' => {
                before = Before::U;
                out.push('o');
            }
            'ü' => {
                before = Before::U;
                out.push('u');
            }
            'ß' => {
                before = Before::Normal;
                out.push_str("ss");
            }
            c => {
                before = Before::Normal;
                out.push(c);
            }
        }
    }
    *text = out;
}

/// `ä`, `æ`, `ö`, `ø` and the ways to write them with two letters, to the
/// Danish and Norwegian letters.
pub(crate) fn scandinavian(text: &mut String) {
    pairs(text, |a, b| match (a, b) {
        ('a', Some('a' | 'A' | 'o' | 'O')) => ('å', true),
        ('A', Some('a' | 'A' | 'o' | 'O')) => ('Å', true),
        ('a', Some('e' | 'E')) => ('æ', true),
        ('A', Some('e' | 'E')) => ('Æ', true),
        ('o', Some('e' | 'E' | 'o' | 'O')) => ('ø', true),
        ('O', Some('e' | 'E' | 'o' | 'O')) => ('Ø', true),
        ('ä', _) => ('æ', false),
        ('Ä', _) => ('Æ', false),
        ('ö', _) => ('ø', false),
        ('Ö', _) => ('Ø', false),
        (c, _) => (c, false),
    });
}

/// The same, down to `a` and `o`.
pub(crate) fn scandinavian_folding(text: &mut String) {
    pairs(text, |a, b| match (a, b) {
        ('å' | 'ä' | 'æ', _) => ('a', false),
        ('Å' | 'Ä' | 'Æ', _) => ('A', false),
        ('ø' | 'ö', _) => ('o', false),
        ('Ø' | 'Ö', _) => ('O', false),
        ('a' | 'A', Some('a' | 'A' | 'o' | 'O' | 'e' | 'E')) => (a, true),
        ('o' | 'O', Some('e' | 'E' | 'o' | 'O')) => (a, true),
        (c, _) => (c, false),
    });
}

/// Replaces characters, looking at the next one too. The change says
/// whether that one was used up.
fn pairs(text: &mut String, change: impl Fn(char, Option<char>) -> (char, bool)) {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let (new, both) = change(c, chars.peek().copied());
        out.push(new);
        if both {
            chars.next();
        }
    }
    *text = out;
}

/// Cyrillic and accented Latin letters to plain Latin ones.
pub(crate) fn serbian(text: &mut String) {
    if text.is_ascii() {
        return;
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        out.push_str(match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'ђ' | 'đ' => "dj",
            'е' => "e",
            'ж' | 'з' | 'ž' => "z",
            'и' => "i",
            'ј' => "j",
            'к' => "k",
            'л' => "l",
            'љ' => "lj",
            'м' => "m",
            'н' => "n",
            'њ' => "nj",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' | 'ш' | 'š' => "s",
            'т' => "t",
            'ћ' | 'ч' | 'ц' | 'č' | 'ć' => "c",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'џ' => "dz",
            c => {
                out.push(c);
                continue;
            }
        });
    }
    *text = out;
}

pub(crate) fn arabic(text: &mut String) {
    map(text, |c| match c {
        // Alef with a madda or a hamza.
        '\u{622}' | '\u{623}' | '\u{625}' => Some('\u{627}'),
        // Dotless yeh, and teh marbuta.
        '\u{649}' => Some('\u{64a}'),
        '\u{629}' => Some('\u{647}'),
        // Tatweel, vowel signs, shadda and sukun.
        '\u{640}' | '\u{64b}'..='\u{652}' => None,
        c => Some(c),
    });
}

pub(crate) fn persian(text: &mut String) {
    map(text, |c| match c {
        // Farsi yeh and yeh barree; keheh; heh with yeh above and heh goal.
        '\u{6cc}' | '\u{6d2}' => Some('\u{64a}'),
        '\u{6a9}' => Some('\u{643}'),
        '\u{6c0}' | '\u{6c1}' => Some('\u{647}'),
        // Hamza above.
        '\u{654}' => None,
        c => Some(c),
    });
}

/// Kurdish written with the letters of Arabic or Persian keyboards.
pub(crate) fn sorani(text: &mut String) {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '\u{64a}' | '\u{649}' => out.push('\u{6cc}'),
            '\u{643}' => out.push('\u{6a9}'),
            // A zero width non-joiner after heh makes it an ae.
            '\u{200c}' => {
                if out.last() == Some(&'\u{647}') {
                    out.pop();
                    out.push('\u{6d5}');
                }
            }
            // So does the end of the word.
            '\u{647}' if i == chars.len() - 1 => out.push('\u{6d5}'),
            '\u{629}' => out.push('\u{6d5}'),
            '\u{6be}' => out.push('\u{647}'),
            // Reh at the start is always the rolled one.
            '\u{631}' if i == 0 => out.push('\u{695}'),
            '\u{692}' => out.push('\u{695}'),
            '\u{640}' | '\u{64b}'..='\u{652}' => {}
            c if format_character(c) => {}
            c => out.push(c),
        }
    }
    *text = out.into_iter().collect();
}

fn format_character(c: char) -> bool {
    use icu_properties::CodePointMapData;
    use icu_properties::props::GeneralCategory;
    !c.is_ascii() && CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::Format
}

pub(crate) fn hindi(text: &mut String) {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    for c in text.chars() {
        match c {
            // A dead n is written as a dot above.
            '\u{94d}' if out.last() == Some(&'\u{928}') => {
                out.pop();
                out.push('\u{902}');
            }
            // Candrabindu.
            '\u{901}' => out.push('\u{902}'),
            // Nukta, zero width joiners, and the sign that ends a letter.
            '\u{93c}' | '\u{200d}' | '\u{200c}' | '\u{94d}' => {}
            '\u{929}' => out.push('\u{928}'),
            '\u{931}' => out.push('\u{930}'),
            '\u{934}' => out.push('\u{933}'),
            '\u{958}' => out.push('\u{915}'),
            '\u{959}' => out.push('\u{916}'),
            '\u{95a}' => out.push('\u{917}'),
            '\u{95b}' => out.push('\u{91c}'),
            '\u{95c}' => out.push('\u{921}'),
            '\u{95d}' => out.push('\u{922}'),
            '\u{95e}' => out.push('\u{92b}'),
            '\u{95f}' => out.push('\u{92f}'),
            // Short e and o, and vocalic r and l: to the plain vowels.
            '\u{945}' | '\u{946}' => out.push('\u{947}'),
            '\u{949}' | '\u{94a}' => out.push('\u{94b}'),
            '\u{90d}' | '\u{90e}' => out.push('\u{90f}'),
            '\u{911}' | '\u{912}' => out.push('\u{913}'),
            '\u{972}' => out.push('\u{905}'),
            // Long vowels to short ones.
            '\u{906}' => out.push('\u{905}'),
            '\u{908}' => out.push('\u{907}'),
            '\u{90a}' => out.push('\u{909}'),
            '\u{960}' => out.push('\u{90b}'),
            '\u{961}' => out.push('\u{90c}'),
            '\u{910}' => out.push('\u{90f}'),
            '\u{914}' => out.push('\u{913}'),
            '\u{940}' => out.push('\u{93f}'),
            '\u{942}' => out.push('\u{941}'),
            '\u{944}' => out.push('\u{943}'),
            '\u{963}' => out.push('\u{962}'),
            '\u{948}' => out.push('\u{947}'),
            '\u{94c}' => out.push('\u{94b}'),
            c => out.push(c),
        }
    }
    *text = out.into_iter().collect();
}

/// Bengali letters that sound the same, or are silent, become one.
pub(crate) fn bengali(text: &mut String) {
    const HASANTA: char = '\u{9cd}';
    let mut chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let joined = at > 0 && chars[at - 1] == HASANTA;
        // What a silent letter leaves is looked at again from there.
        let mut back = 0;
        match chars[at] {
            '\u{981}' => {
                chars.remove(at);
                back = 1;
            }
            '\u{9c0}' => chars[at] = '\u{9bf}',
            '\u{9c2}' => chars[at] = '\u{9c1}',
            '\u{995}' if chars[at + 1..].starts_with(&[HASANTA, '\u{9bf}']) => {
                chars[if at == 0 { 0 } else { at + 1 }] = '\u{996}';
                chars.remove(at + 2);
                if at == 0 {
                    chars.remove(1);
                }
            }
            '\u{999}' => chars[at] = '\u{982}',
            '\u{9af}' if joined && at == 2 => {
                chars[1] = '\u{9c7}';
                if chars.get(3) == Some(&'\u{9be}') {
                    chars.remove(3);
                }
                chars.remove(2);
                back = 1;
            }
            '\u{9af}' if joined => {
                chars.drain(at - 1..=at);
                back = 2;
            }
            '\u{9ac}' if joined => {
                if at == 2 || at >= 5 && chars[at - 3] == HASANTA {
                    chars.drain(at - 1..=at);
                    back = 2;
                } else if at > 2 {
                    chars[at - 1] = chars[at - 2];
                    chars.remove(at);
                    back = 1;
                }
            }
            '\u{983}' => match chars.get(at + 1) {
                Some(next) => chars[at] = *next,
                None if chars.len() > 3 => {
                    chars.remove(at);
                }
                None => chars[at] = '\u{9b9}',
            },
            '\u{9b6}' | '\u{9b7}' => chars[at] = '\u{9b8}',
            '\u{9a3}' => chars[at] = '\u{9a8}',
            '\u{9dc}' | '\u{9dd}' => chars[at] = '\u{9b0}',
            '\u{9ce}' => chars[at] = '\u{9a4}',
            _ => {}
        }
        at = (at + 1).saturating_sub(back);
    }
    *text = chars.into_iter().collect();
}

/// The parts of a letter after the first, and the whole letter.
type Composed = (Vec<char>, char);

/// Letters of Indian scripts that can be written in parts, by the first
/// part.
static INDIC_LETTERS: LazyLock<HashMap<char, Vec<Composed>>> = LazyLock::new(|| {
    let mut map: HashMap<char, Vec<Composed>> = HashMap::new();
    for line in include_str!("../data/indic-letters.txt").lines() {
        let mut codes =
            line.split(' ').filter_map(|code| char::from_u32(u32::from_str_radix(code, 16).ok()?));
        if let (Some(whole), Some(first)) = (codes.next(), codes.next()) {
            map.entry(first).or_default().push((codes.collect(), whole));
        }
    }
    map
});

pub(crate) fn indic(text: &mut String) {
    if text.is_ascii() {
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let rest = &chars[at + 1..];
        let found = INDIC_LETTERS.get(&chars[at]);
        match found.and_then(|parts| parts.iter().find(|(others, _)| rest.starts_with(others))) {
            Some((others, whole)) => {
                out.push(*whole);
                at += 1 + others.len();
            }
            None => {
                out.push(chars[at]);
                at += 1;
            }
        }
    }
    *text = out;
}
