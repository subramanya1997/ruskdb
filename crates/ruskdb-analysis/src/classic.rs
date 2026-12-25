//! The `classic` tokenizer: rules for English from before Unicode had its
//! own. It keeps acronyms, company names, host names and part numbers whole.

use std::sync::LazyLock;

use crate::Kind;
use crate::patterns::Lexer;

/// Chinese and Japanese characters, which are tokens by themselves.
const CJ: &str = r"\x{3100}-\x{312F}\x{3040}-\x{30FF}\x{31F0}-\x{31FF}\x{3300}-\x{337F}\x{3400}-\x{4DBF}\x{4E00}-\x{9FFF}\x{F900}-\x{FAFF}\x{FF65}-\x{FF9F}";

/// The digits these rules know: those of Unicode's early versions.
const DIGITS: &str = r"0-9\x{660}-\x{669}\x{6F0}-\x{6F9}\x{966}-\x{96F}\x{9E6}-\x{9EF}\x{A66}-\x{A6F}\x{AE6}-\x{AEF}\x{B66}-\x{B6F}\x{BE7}-\x{BEF}\x{C66}-\x{C6F}\x{CE6}-\x{CEF}\x{D66}-\x{D6F}\x{E50}-\x{E59}\x{ED0}-\x{ED9}\x{F20}-\x{F29}\x{1040}-\x{1049}\x{1369}-\x{1371}\x{17E0}-\x{17E9}\x{1810}-\x{1819}\x{FF10}-\x{FF19}";

/// The letters of the same versions, as the inside of a character class.
fn letters() -> String {
    let range = |line: &str| match line.split_once('-') {
        Some((from, to)) => format!(r"\x{{{from}}}-\x{{{to}}}"),
        None => format!(r"\x{{{line}}}"),
    };
    include_str!("../data/classic-letters.txt").lines().map(range).collect()
}

/// The longest match counts, and of equally long ones the first.
static LEXER: LazyLock<Lexer> = LazyLock::new(|| {
    let listed = letters();
    let letter = format!("[{listed}]");
    let any = format!("[{listed}{DIGITS}]");
    let word = format!(r"(?:[{listed}{DIGITS}\x{{E00}}-\x{{E59}}]+)");
    let letters = format!("(?:{letter}+)");
    // A part with a digit in it: such parts are joined by punctuation, as
    // in `AB-12/3`, when at least every other one is like this.
    let digits = format!(r"(?:{any}*[{DIGITS}]{any}*)");
    let joint = "[-_/.,]";
    let numbers = [
        format!("{word}{joint}{digits}"),
        format!("{digits}{joint}{word}"),
        format!("{word}(?:{joint}{digits}{joint}{word})+"),
        format!("{digits}(?:{joint}{word}{joint}{digits})+"),
        format!("{word}{joint}{digits}(?:{joint}{word}{joint}{digits})+"),
        format!("{digits}{joint}{word}(?:{joint}{digits}{joint}{word})+"),
    ];
    let rules = [
        (word.clone(), Kind::AlphaNum),
        (format!("{letters}(?:'{letters})+"), Kind::Apostrophe),
        (format!(r"{letter}\.(?:{letter}\.)+"), Kind::Acronym),
        (format!("{letters}[&@]{letters}"), Kind::Company),
        (format!(r"{word}(?:[-._]{word})*@{word}(?:[-.]{word})+"), Kind::Email),
        (format!(r"{word}(?:\.{word})+"), Kind::Host),
        (numbers.join("|"), Kind::Num),
        (format!("[{CJ}]"), Kind::Cj),
        // A host name at the end of a sentence; the point is not part of it.
        (format!(r"{word}\.(?:{word}\.)+"), Kind::Word),
    ];
    Lexer::new(&rules).expect("the rules are fixed")
});

/// How far to look for the end of a token at first. `ab-ab-ab` may go on
/// for long and then turn out not to be the start of an e-mail address.
const WINDOW: usize = 4096;

/// Calls `emit(start, end, kind)` for each token.
pub(crate) fn tokenize(text: &str, emit: &mut dyn FnMut(usize, usize, Kind)) {
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let window = &text[..text.floor_char_boundary(at + WINDOW)];
        let found = match LEXER.longest(window, at) {
            Some((end, _)) if end == window.len() => LEXER.longest(text, at),
            found => found,
        };
        match found {
            Some((end, Kind::Word)) => {
                emit(at, end - 1, Kind::Host);
                at = end;
            }
            Some((end, kind)) => {
                emit(at, end, kind);
                at = end;
            }
            None => at += c.len_utf8(),
        }
    }
}

/// What the `classic` filter does to these tokens: takes `'s` off words and
/// the points out of acronyms.
pub(crate) fn tidy(text: &mut String, kind: Kind) {
    match kind {
        Kind::Apostrophe if text.ends_with("'s") || text.ends_with("'S") => text.truncate(text.len() - 2),
        Kind::Acronym => text.retain(|c| c != '.'),
        _ => {}
    }
}
