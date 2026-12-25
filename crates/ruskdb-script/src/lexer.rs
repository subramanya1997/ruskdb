//! Cuts a Painless source into tokens.

use crate::error::{CompileError, Compiled};
use crate::types::ILLEGAL_ARGUMENT;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// Names and keywords alike; the parser knows which is which.
    Word,
    /// A name or number right after a dot, where keywords are plain names.
    Member,
    Int {
        radix: u32,
    },
    Decimal,
    Str(String),
    Regex {
        pattern: String,
        flags: String,
    },
    Punct(&'static str),
    Eof,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub kind: Tok,
    pub start: u32,
    pub end: u32,
}

pub(crate) const KEYWORDS: &[&str] = &[
    "if",
    "else",
    "while",
    "do",
    "for",
    "in",
    "continue",
    "break",
    "return",
    "new",
    "try",
    "catch",
    "throw",
    "this",
    "instanceof",
    "true",
    "false",
    "null",
];

/// Operators, longest first, so that the first match is the right one.
const PUNCT: &[&str] = &[
    ">>>=", "===", "!==", "==~", ">>>", "<<=", ">>=", "?.", "?:", "::", "->", "=~", "==", "!=", "<=", ">=",
    "&&", "||", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "^=", "|=", "<<", ">>", "{", "}", "[", "]",
    "(", ")", ".", ",", ";", "!", "~", "*", "/", "%", "+", "-", "<", ">", "&", "^", "|", "?", ":", "=", "$",
];

pub(crate) fn lex(source: &str) -> Compiled<Vec<Token>> {
    let mut lexer = Lexer { source, at: 0, tokens: Vec::new() };
    while let Some(token) = lexer.next()? {
        lexer.tokens.push(token);
    }
    let end = source.len() as u32;
    lexer.tokens.push(Token { kind: Tok::Eof, start: end, end });
    Ok(lexer.tokens)
}

struct Lexer<'a> {
    source: &'a str,
    at: usize,
    tokens: Vec<Token>,
}

impl Lexer<'_> {
    fn rest(&self) -> &str {
        &self.source[self.at..]
    }

    fn token(&mut self, kind: Tok, len: usize) -> Compiled<Option<Token>> {
        let start = self.at;
        self.at += len;
        Ok(Some(Token { kind, start: start as u32, end: self.at as u32 }))
    }

    /// `seen` is how much of the source the lexer had to look at to give up.
    fn unexpected<T>(&self, seen: usize, hint: &str) -> Compiled<T> {
        let text = self.rest()[..seen].replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t");
        Err(Box::new(CompileError {
            class: ILLEGAL_ARGUMENT,
            message: Some(format!("unexpected character [{text}].{hint}")),
            pos: Some(self.at as u32),
            inner: Some("lexer_no_viable_alt_exception"),
            inner_message: None,
        }))
    }

    fn skip_blanks(&mut self) -> Compiled<()> {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start_matches([' ', '\t', '\n', '\r']);
            let mut skipped = rest.len() - trimmed.len();
            if trimmed.starts_with("//") {
                // Without an end of the line it does not count as a comment.
                match trimmed.find(['\n', '\r']) {
                    Some(end) => skipped += end,
                    None => {
                        self.at += skipped;
                        return Ok(());
                    }
                }
            } else if let Some(body) = trimmed.strip_prefix("/*") {
                match body.find("*/") {
                    Some(end) => skipped += end + 4,
                    None => {
                        self.at += skipped;
                        return Ok(());
                    }
                }
            }
            if skipped == 0 {
                return Ok(());
            }
            self.at += skipped;
        }
    }

    fn next(&mut self) -> Compiled<Option<Token>> {
        let after_dot = matches!(self.tokens.last(), Some(Token { kind: Tok::Punct("." | "?."), end, .. }) if *end as usize == self.at);
        if after_dot {
            return self.member();
        }
        self.skip_blanks()?;
        let rest = self.rest();
        let Some(first) = rest.chars().next() else { return Ok(None) };
        match first {
            'a'..='z' | 'A'..='Z' | '_' => {
                let len = word_len(rest);
                self.token(Tok::Word, len)
            }
            '0'..='9' => self.number(),
            '"' | '\'' => self.string(first),
            '/' if self.regex_allowed() => self.regex(),
            _ => match PUNCT.iter().find(|p| rest.starts_with(**p)) {
                Some(punct) => self.token(Tok::Punct(punct), punct.len()),
                None => self.unexpected(first.len_utf8(), ""),
            },
        }
    }

    fn member(&mut self) -> Compiled<Option<Token>> {
        let rest = self.rest();
        let len = match rest.bytes().next() {
            Some(b'0'..=b'9') => rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => word_len(rest),
            Some(_) => return self.unexpected(rest.chars().next().map_or(0, char::len_utf8), ""),
            None => return Ok(None),
        };
        self.token(Tok::Member, len)
    }

    fn number(&mut self) -> Compiled<Option<Token>> {
        let rest = self.rest();
        let bytes = rest.as_bytes();
        let run =
            |from: usize, ok: fn(&u8) -> bool| from + bytes[from..].iter().take_while(|b| ok(b)).count();
        let suffix = |at: usize, set: &[u8]| at + usize::from(bytes.get(at).is_some_and(|b| set.contains(b)));
        if bytes[0] == b'0' && matches!(bytes.get(1), Some(b'x' | b'X')) {
            let end = run(2, u8::is_ascii_hexdigit);
            if end > 2 {
                return self.token(Tok::Int { radix: 16 }, suffix(end, b"lL"));
            }
        }
        if bytes[0] == b'0' && matches!(bytes.get(1), Some(b'0'..=b'7')) {
            let end = run(1, |b| (b'0'..=b'7').contains(b));
            return self.token(Tok::Int { radix: 8 }, suffix(end, b"lL"));
        }
        let mut end = if bytes[0] == b'0' { 1 } else { run(0, u8::is_ascii_digit) };
        let mut decimal = false;
        if bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
            end = run(end + 1, u8::is_ascii_digit);
            decimal = true;
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let digits = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            if bytes.get(digits).is_some_and(u8::is_ascii_digit) {
                end = run(digits, u8::is_ascii_digit);
                decimal = true;
            }
        }
        if decimal {
            return self.token(Tok::Decimal, suffix(end, b"fFdD"));
        }
        match bytes.get(end) {
            Some(b'f' | b'F' | b'd' | b'D') => self.token(Tok::Decimal, end + 1),
            _ => self.token(Tok::Int { radix: 10 }, suffix(end, b"lL")),
        }
    }

    fn string(&mut self, quote: char) -> Compiled<Option<Token>> {
        let rest = self.rest();
        let mut text = String::new();
        let mut chars = rest.char_indices().skip(1);
        while let Some((at, c)) = chars.next() {
            if c == quote {
                return self.token(Tok::Str(text), at + 1);
            }
            if c != '\\' {
                text.push(c);
                continue;
            }
            match chars.next() {
                Some((_, e)) if e == '\\' || e == quote => text.push(e),
                other => {
                    let seen = other.map_or(rest.len(), |(at, e)| at + e.len_utf8());
                    let hint = format!(
                        " The only valid escape sequences in strings starting with [{quote}] are [\\\\] and [\\{quote}]."
                    );
                    return self.unexpected(seen, &hint);
                }
            }
        }
        self.unexpected(rest.len(), "")
    }

    /// A slash divides behind names, numbers and brackets, and begins a
    /// pattern everywhere else.
    fn regex_allowed(&self) -> bool {
        let Some(token) = self.tokens.last() else { return true };
        match &token.kind {
            Tok::Punct(p) => !matches!(*p, ")" | "]"),
            Tok::Word => KEYWORDS.contains(&&self.source[token.start as usize..token.end as usize]),
            Tok::Str(_) | Tok::Regex { .. } => true,
            _ => false,
        }
    }

    fn regex(&mut self) -> Compiled<Option<Token>> {
        let rest = self.rest();
        let mut escaped = false;
        if rest.starts_with("//") {
            return self.unexpected(rest.len(), "");
        }
        let mut seen = rest.len();
        for (at, c) in rest.char_indices().skip(1) {
            match c {
                '\n' => {
                    seen = at + 1;
                    break;
                }
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '/' if at > 1 => {
                    let flags = rest[at + 1..].bytes().take_while(|b| b"cilmsUux".contains(b)).count();
                    let kind = Tok::Regex {
                        pattern: rest[1..at].to_string(),
                        flags: rest[at + 1..at + 1 + flags].to_string(),
                    };
                    return self.token(kind, at + 1 + flags);
                }
                _ => {}
            }
        }
        if rest.starts_with("/=") { self.token(Tok::Punct("/="), 2) } else { self.unexpected(seen, "") }
    }
}

fn word_len(text: &str) -> usize {
    text.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(source: &str) -> Vec<Tok> {
        lex(source).unwrap().into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn slashes_divide_after_values_and_begin_patterns_elsewhere() {
        assert_eq!(kinds("a / b / c").iter().filter(|t| **t == Tok::Punct("/")).count(), 2);
        assert!(
            matches!(&kinds("x = /b+/i")[2], Tok::Regex { pattern, flags } if pattern == "b+" && flags == "i")
        );
    }

    #[test]
    fn numbers_keep_their_kind() {
        assert_eq!(kinds("0x1F")[0], Tok::Int { radix: 16 });
        assert_eq!(kinds("017L")[0], Tok::Int { radix: 8 });
        assert_eq!(kinds("1.5e-3f")[0], Tok::Decimal);
        assert_eq!(kinds("5d")[0], Tok::Decimal);
    }

    #[test]
    fn keywords_are_plain_names_after_a_dot() {
        assert_eq!(kinds("m.in")[2], Tok::Member);
    }

    #[test]
    fn only_two_escapes_exist() {
        assert_eq!(kinds(r#"'it\'s'"#)[0], Tok::Str("it's".into()));
        assert!(lex(r#"'a\n'"#).is_err());
        assert!(lex("'open").is_err());
    }
}
