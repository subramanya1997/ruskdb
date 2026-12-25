//! What Java's `Character` class says about characters. The rules of
//! Elasticsearch's filters are written in its terms, which differ from
//! Rust's: a letter is one by its general category, and changing case never
//! changes the number of characters.

use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

pub(crate) fn category(c: char) -> GeneralCategory {
    CodePointMapData::<GeneralCategory>::new().get(c)
}

/// The categories by the names an n-gram tokenizer knows them by.
pub(crate) const CATEGORIES: &[(&str, GeneralCategory)] = &[
    ("uppercase_letter", GeneralCategory::UppercaseLetter),
    ("lowercase_letter", GeneralCategory::LowercaseLetter),
    ("titlecase_letter", GeneralCategory::TitlecaseLetter),
    ("modifier_letter", GeneralCategory::ModifierLetter),
    ("other_letter", GeneralCategory::OtherLetter),
    ("non_spacing_mark", GeneralCategory::NonspacingMark),
    ("combining_spacing_mark", GeneralCategory::SpacingMark),
    ("enclosing_mark", GeneralCategory::EnclosingMark),
    ("decimal_digit_number", GeneralCategory::DecimalNumber),
    ("letter_number", GeneralCategory::LetterNumber),
    ("other_number", GeneralCategory::OtherNumber),
    ("space_separator", GeneralCategory::SpaceSeparator),
    ("line_separator", GeneralCategory::LineSeparator),
    ("paragraph_separator", GeneralCategory::ParagraphSeparator),
    ("control", GeneralCategory::Control),
    ("format", GeneralCategory::Format),
    ("private_use", GeneralCategory::PrivateUse),
    ("surrogate", GeneralCategory::Surrogate),
    ("unassigned", GeneralCategory::Unassigned),
    ("dash_punctuation", GeneralCategory::DashPunctuation),
    ("start_punctuation", GeneralCategory::OpenPunctuation),
    ("end_punctuation", GeneralCategory::ClosePunctuation),
    ("connector_punctuation", GeneralCategory::ConnectorPunctuation),
    ("initial_quote_punctuation", GeneralCategory::InitialPunctuation),
    ("final_quote_punctuation", GeneralCategory::FinalPunctuation),
    ("other_punctuation", GeneralCategory::OtherPunctuation),
    ("math_symbol", GeneralCategory::MathSymbol),
    ("currency_symbol", GeneralCategory::CurrencySymbol),
    ("modifier_symbol", GeneralCategory::ModifierSymbol),
    ("other_symbol", GeneralCategory::OtherSymbol),
];

pub(crate) fn is_letter(c: char) -> bool {
    match c.is_ascii() {
        true => c.is_ascii_alphabetic(),
        false => GeneralCategoryGroup::Letter.contains(category(c)),
    }
}

pub(crate) fn is_digit(c: char) -> bool {
    match c.is_ascii() {
        true => c.is_ascii_digit(),
        false => category(c) == GeneralCategory::DecimalNumber,
    }
}

/// Spaces that a line may be broken at, and the control characters that
/// separate things.
pub(crate) fn is_whitespace(c: char) -> bool {
    match c {
        '\t'..='\r' | '\u{1c}'..='\u{1f}' | ' ' => true,
        _ if c.is_ascii() => false,
        '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}' => false,
        _ => c.is_whitespace(),
    }
}

pub(crate) fn is_punctuation(c: char) -> bool {
    GeneralCategoryGroup::Punctuation.contains(category(c))
}

pub(crate) fn is_symbol(c: char) -> bool {
    GeneralCategoryGroup::Symbol.contains(category(c))
}

/// The value of a decimal digit of any script. They come in runs of ten.
pub(crate) fn digit_value(c: char) -> Option<u8> {
    if !is_digit(c) {
        return None;
    }
    if c.is_ascii() {
        return Some(c as u8 - b'0');
    }
    // Mathematical digits are five runs without a gap between them.
    let first = match c {
        '\u{1d7ce}'..='\u{1d7ff}' => 0x1d7ce,
        _ => {
            let before = |n: u32| char::from_u32(c as u32 - n).is_some_and(is_digit);
            c as u32 - (1..10).take_while(|n| before(*n)).last().unwrap_or(0)
        }
    };
    Some(((c as u32 - first) % 10) as u8)
}

pub(crate) fn lower(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(one), None) => one,
        // Only the dotted capital I becomes two characters.
        _ => 'i',
    }
}

pub(crate) fn upper(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(one), None) => one,
        // Greek letters with an iota below have a capital of their own.
        _ => match c {
            '\u{1f80}'..='\u{1faf}' if c as u32 & 8 == 0 => char::from_u32(c as u32 + 8).unwrap_or(c),
            '\u{1fb3}' | '\u{1fc3}' | '\u{1ff3}' => char::from_u32(c as u32 + 9).unwrap_or(c),
            _ => c,
        },
    }
}

pub(crate) fn lowercase(text: &mut String) {
    // Most words are lowercase ASCII already.
    if !text.bytes().any(|b| !b.is_ascii() || b.is_ascii_uppercase()) {
        return;
    }
    if text.is_ascii() {
        text.make_ascii_lowercase();
    } else {
        *text = text.chars().map(lower).collect();
    }
}

pub(crate) fn uppercase(text: &mut String) {
    if text.is_ascii() {
        text.make_ascii_uppercase();
    } else {
        *text = text.chars().map(upper).collect();
    }
}

/// Length as Java counts it, which is how Elasticsearch's limits are meant.
pub(crate) fn utf16_len(text: &str) -> usize {
    match text.is_ascii() {
        true => text.len(),
        false => text.chars().map(char::len_utf16).sum(),
    }
}

/// The longest start of `text` that has at most `units` UTF-16 units.
pub(crate) fn utf16_prefix(text: &str, units: usize) -> &str {
    if text.len() <= units {
        return text;
    }
    let mut left = units;
    for (at, c) in text.char_indices() {
        match left.checked_sub(c.len_utf16()) {
            Some(rest) => left = rest,
            None => return &text[..at],
        }
    }
    text
}
