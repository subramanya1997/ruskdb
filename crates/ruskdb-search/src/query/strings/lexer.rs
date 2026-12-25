//! The words and signs of a `query_string`, as Lucene's classic syntax has
//! them.

/// Tokens a text may have. One clause takes a few of them.
const MAX_TOKENS: usize = 8 * super::super::MAX_CLAUSES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    And,
    Or,
    Not,
    Plus,
    Minus,
    /// `+`, `-` or `!` with a blank after it, which is a word like others.
    Sign,
    Open,
    Close,
    Colon,
    Star,
    Caret,
    Number,
    Tilde,
    Quoted,
    Word,
    /// A word with a `*` at the end.
    Beginning,
    /// A word with `*` or `?` in it.
    Pattern,
    /// A regular expression between slashes.
    Expression,
    /// Where a range starts, and whether with the bound itself.
    From(bool),
    Until(bool),
    To,
    Bound,
    QuotedBound,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Token<'t> {
    pub kind: Kind,
    pub text: &'t str,
    /// Where it starts, in bytes.
    pub at: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// Nothing can start with what is here.
    At(usize),
    TooMany,
}

/// What the next token may be depends on the one before.
enum Inside {
    Text,
    Range,
    Boost,
}

fn is_blank(letter: char) -> bool {
    matches!(letter, ' ' | '\t' | '\n' | '\r' | '\u{3000}')
}

/// All tokens of a text. The last one is its end.
pub(super) fn tokens(text: &str) -> Result<Vec<Token<'_>>, Failure> {
    let mut out = Vec::new();
    let mut inside = Inside::Text;
    let mut at = 0;
    loop {
        if !matches!(inside, Inside::Boost) {
            at = text.len() - text[at..].trim_start_matches(is_blank).len();
        }
        let rest = &text[at..];
        if rest.is_empty() {
            out.push(Token { kind: Kind::End, text: rest, at });
            return Ok(out);
        }
        let (kind, length) = match inside {
            Inside::Text => in_text(rest),
            Inside::Range => in_range(rest),
            Inside::Boost => number(rest),
        }
        .map_err(|further| Failure::At(at + further))?;
        inside = match (kind, inside) {
            (Kind::Caret, _) => Inside::Boost,
            (Kind::From(_), _) => Inside::Range,
            (Kind::To | Kind::Bound | Kind::QuotedBound, _) => Inside::Range,
            _ => Inside::Text,
        };
        if out.len() >= MAX_TOKENS {
            return Err(Failure::TooMany);
        }
        out.push(Token { kind, text: &rest[..length], at });
        at += length;
    }
}

/// A token and its length, or where it turns out to be none.
type Found = Result<(Kind, usize), usize>;

fn in_text(rest: &str) -> Found {
    let first = rest.chars().next().unwrap_or(' ');
    let blank_after = || rest[1..].starts_with(is_blank);
    let kind = match first {
        '+' | '-' | '!' if blank_after() => {
            let blank = rest[1..].chars().next().map_or(0, char::len_utf8);
            return Ok((Kind::Sign, 1 + blank));
        }
        '+' => Kind::Plus,
        '-' => Kind::Minus,
        '!' => Kind::Not,
        '(' => Kind::Open,
        ')' => Kind::Close,
        ':' => Kind::Colon,
        '^' => Kind::Caret,
        '[' => Kind::From(true),
        '{' => Kind::From(false),
        ']' | '}' => return Err(0),
        '~' => return Ok((Kind::Tilde, 1 + run(&rest[1..]).plain)),
        '"' => return quoted(rest).map(|length| (Kind::Quoted, length)).ok_or(rest.len()),
        '/' => return ended_by(rest, '/').map(|length| (Kind::Expression, length)).ok_or(rest.len()),
        _ => {
            let Run { plain, all } = run(rest);
            let kind = match &rest[..all] {
                "" => return Err(rest.len()),
                "AND" | "&&" => Kind::And,
                "OR" | "||" => Kind::Or,
                "NOT" => Kind::Not,
                "*" => Kind::Star,
                _ if plain == all => Kind::Word,
                _ if plain > 0 && &rest[plain..all] == "*" => Kind::Beginning,
                _ => Kind::Pattern,
            };
            return Ok((kind, all));
        }
    };
    Ok((kind, 1))
}

/// How far a word goes: without wildcards, and with them.
struct Run {
    plain: usize,
    all: usize,
}

fn run(text: &str) -> Run {
    let mut plain = None;
    let mut letters = text.char_indices();
    let all = loop {
        let Some((at, letter)) = letters.next() else { break text.len() };
        match letter {
            '\\' if letters.next().is_none() => break at,
            '*' | '?' => {
                plain.get_or_insert(at);
            }
            '!' | '(' | ')' | ':' | '^' | '[' | ']' | '"' | '{' | '}' | '~' | '/' => break at,
            letter if is_blank(letter) => break at,
            _ => {}
        }
    };
    Run { plain: plain.unwrap_or(all), all }
}

fn quoted(text: &str) -> Option<usize> {
    let mut letters = text.char_indices().skip(1);
    while let Some((at, letter)) = letters.next() {
        match letter {
            '\\' => {
                letters.next();
            }
            '"' => return Some(at + 1),
            _ => {}
        }
    }
    None
}

/// The same where a backslash is nothing special, except that the text goes
/// on after an `end` that follows one if it can.
fn ended_by(text: &str, end: char) -> Option<usize> {
    let mut length = None;
    let mut before = end;
    for (at, letter) in text.char_indices().skip(1) {
        if letter == end {
            length = Some(at + 1);
            if before != '\\' {
                break;
            }
        }
        before = letter;
    }
    length
}

fn in_range(rest: &str) -> Found {
    let bound = rest.find([' ', ']', '}']).unwrap_or(rest.len());
    let in_quotes = rest.starts_with('"').then(|| ended_by(rest, '"')).flatten().filter(|end| *end > 2);
    Ok(match (&rest[..bound], in_quotes) {
        ("", _) => (Kind::Until(rest.starts_with(']')), 1),
        ("TO", _) => (Kind::To, bound),
        (_, Some(end)) if end >= bound => (Kind::QuotedBound, end),
        _ => (Kind::Bound, bound),
    })
}

/// What stands after a `^`.
fn number(rest: &str) -> Found {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits(rest);
    if whole == 0 {
        return Err(0);
    }
    let fraction = rest[whole..].strip_prefix('.').map_or(0, digits);
    Ok((Kind::Number, if fraction > 0 { whole + 1 + fraction } else { whole }))
}

/// What a text says without its escapes: `\:` is a colon, `\u0041` an A.
pub(super) fn unescape(text: &str) -> Result<String, String> {
    if !text.contains('\\') {
        return Ok(text.to_string());
    }
    let mut out: Vec<u16> = Vec::with_capacity(text.len());
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        let letter = match letter {
            '\\' => letters.next().ok_or("Term can not end with escape character.")?,
            letter => {
                out.extend(letter.encode_utf16(&mut [0; 2]).iter());
                continue;
            }
        };
        if letter != 'u' {
            out.extend(letter.encode_utf16(&mut [0; 2]).iter());
            continue;
        }
        let mut unit = 0;
        for _ in 0..4 {
            let digit = letters.next().ok_or("Truncated Unicode escape sequence.")?;
            let value = digit.to_digit(16);
            let value =
                value.ok_or_else(|| format!("Non-hex character in Unicode escape sequence: {digit}"))?;
            unit = unit * 16 + value as u16;
        }
        out.push(unit);
    }
    Ok(String::from_utf16_lossy(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_into_the_longest_tokens() {
        use Kind::*;
        for (text, expected) in [
            ("a AND b", vec![(Word, "a"), (And, "AND"), (Word, "b")]),
            ("ANDy &&b && NOTa", vec![(Word, "ANDy"), (Word, "&&b"), (And, "&&"), (Word, "NOTa")]),
            ("a-b +c - d", vec![(Word, "a-b"), (Plus, "+"), (Word, "c"), (Sign, "- "), (Word, "d")]),
            ("a!b !c", vec![(Word, "a"), (Not, "!"), (Word, "b"), (Not, "!"), (Word, "c")]),
            (
                "* a* a** *a a?",
                vec![(Star, "*"), (Beginning, "a*"), (Pattern, "a**"), (Pattern, "*a"), (Pattern, "a?")],
            ),
            (r"a\*b* \* a\ b", vec![(Beginning, r"a\*b*"), (Word, r"\*"), (Word, r"a\ b")]),
            (
                "a~1^2.5 b^3.c",
                vec![
                    (Word, "a"),
                    (Tilde, "~1"),
                    (Caret, "^"),
                    (Number, "2.5"),
                    (Word, "b"),
                    (Caret, "^"),
                    (Number, "3"),
                    (Word, ".c"),
                ],
            ),
            (r#""a \" b"~2 """#, vec![(Quoted, r#""a \" b""#), (Tilde, "~2"), (Quoted, "\"\"")]),
            (r"/a\/b/ /a\/ c", vec![(Expression, r"/a\/b/"), (Expression, r"/a\/"), (Word, "c")]),
            (
                "[a TO TOM}b",
                vec![
                    (From(true), "["),
                    (Bound, "a"),
                    (To, "TO"),
                    (Bound, "TOM"),
                    (Until(false), "}"),
                    (Word, "b"),
                ],
            ),
            (
                r#"{"a b" TO "c"d]"#,
                vec![
                    (From(false), "{"),
                    (QuotedBound, "\"a b\""),
                    (To, "TO"),
                    (Bound, "\"c\"d"),
                    (Until(true), "]"),
                ],
            ),
            ("a\u{3000}b\tc", vec![(Word, "a"), (Word, "b"), (Word, "c")]),
        ] {
            let mut found: Vec<_> = tokens(text).unwrap().iter().map(|t| (t.kind, t.text)).collect();
            assert_eq!(found.pop(), Some((End, "")), "{text}");
            assert_eq!(found, expected, "{text}");
        }
        for (text, at) in [("a \"b", 4), ("/a", 2), ("a]", 1), ("}", 0), ("a\\", 2), ("a^b", 2), ("a^ 2", 2)]
        {
            assert_eq!(tokens(text), Err(Failure::At(at)), "{text}");
        }
        assert_eq!(tokens(&"(".repeat(MAX_TOKENS + 1)), Err(Failure::TooMany));
    }

    #[test]
    fn escapes_are_taken_away() {
        for (text, expected) in [(r"a\:b", "a:b"), (r"\\", r"\"), (r"\u0041\ud83d\ude00", "A😀"), ("é", "é")]
        {
            assert_eq!(unescape(text).as_deref(), Ok(expected));
        }
        for wrong in [r"a\", r"\u00", r"\uzzzz"] {
            assert!(unescape(wrong).is_err(), "{wrong}");
        }
    }
}
