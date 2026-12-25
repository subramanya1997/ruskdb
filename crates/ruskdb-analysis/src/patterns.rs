//! Regular expressions as they are written for Elasticsearch: Java's for
//! most things, Lucene's own smaller language for the `simple_pattern`
//! tokenizers. Both are rewritten for the libraries used here.

use std::ops::Range;

use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::util::pool::Pool;
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input, MatchKind, hybrid};
use ruskdb_common::{Error, Result};

use crate::{Kind, bad};

/// What Java's `\w`, `\s` and so on stand for. Only ASCII, unlike in Rust.
const WORD: &str = "a-zA-Z0-9_";
const DIGIT: &str = "0-9";
const SPACE: &str = r" \t\n\x0B\f\r";
const HORIZONTAL: &str = r" \t\x{A0}\x{1680}\x{180E}\x{2000}-\x{200A}\x{202F}\x{205F}\x{3000}";
const VERTICAL: &str = r"\n\x0B\f\r\x{85}\x{2028}\x{2029}";
const LINE_ENDS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];

/// Where each group of a match is; the first is the whole match.
pub(crate) type Groups = [Option<Range<usize>>];

enum Engine {
    Plain(regex::Regex),
    /// For what the other lacks: looking around and back references.
    Fancy(Box<fancy_regex::Regex>),
}

/// A Java regular expression.
pub(crate) struct Pattern {
    engine: Engine,
    /// In Java `$` also matches before a line end that ends the text, and a
    /// line can end with more than a line feed. This says so and is slower,
    /// so it is only used on texts where it matters.
    exact_lines: Option<Engine>,
    groups: usize,
}

impl Engine {
    fn new(pattern: &str, translated: &Translated) -> Result<Self> {
        let invalid = |e: String| bad(format!("invalid pattern [{pattern}]: {e}"));
        Ok(match translated.fancy {
            false => Self::Plain(regex::Regex::new(&translated.pattern).map_err(|e| invalid(e.to_string()))?),
            true => Self::Fancy(Box::new(
                fancy_regex::Regex::new(&translated.pattern).map_err(|e| invalid(e.to_string()))?,
            )),
        })
    }

    fn find_at(&self, text: &str, at: usize, groups: &mut Vec<Option<Range<usize>>>) -> bool {
        groups.clear();
        match self {
            Self::Plain(regex) => match regex.captures_at(text, at) {
                Some(found) => groups.extend(found.iter().map(|group| group.map(|m| m.range()))),
                None => return false,
            },
            // A pattern that gives up on a text has no matches in it.
            Self::Fancy(regex) => match regex.captures_from_pos(text, at) {
                Ok(Some(found)) => groups.extend(found.iter().map(|group| group.map(|m| m.range()))),
                _ => return false,
            },
        }
        true
    }
}

impl Pattern {
    /// `flags` are the names of Java's constants, joined with `|`.
    pub(crate) fn new(pattern: &str, flags: Option<&str>) -> Result<Self> {
        let flags = Flags::parse(flags.unwrap_or_default())?;
        let translated = Translator::run(pattern, flags, false)?;
        let engine = Engine::new(pattern, &translated)?;
        let exact_lines = match translated.has_lines {
            true => Some(Engine::new(pattern, &Translator::run(pattern, flags, true)?)?),
            false => None,
        };
        let groups = match &engine {
            Engine::Plain(regex) => regex.captures_len(),
            Engine::Fancy(regex) => regex.captures_len(),
        };
        Ok(Self { engine, exact_lines, groups })
    }

    /// Number of groups, not counting the whole match.
    pub(crate) fn groups(&self) -> usize {
        self.groups - 1
    }

    /// Calls `emit` with the groups of every match, from left to right.
    pub(crate) fn each_match(&self, text: &str, emit: &mut dyn FnMut(&Groups)) {
        let engine = match &self.exact_lines {
            Some(exact) if text.is_empty() || text.ends_with(LINE_ENDS) || text.contains(&LINE_ENDS[1..]) => {
                exact
            }
            _ => &self.engine,
        };
        let mut groups = Vec::with_capacity(self.groups);
        let mut at = 0;
        // Unlike in Rust, an empty match may follow another match directly.
        while at <= text.len() && engine.find_at(text, at, &mut groups) {
            let Some(whole) = groups[0].clone() else { return };
            emit(&groups);
            at = match whole.is_empty() {
                true => whole.end + text[whole.end..].chars().next().map_or(1, char::len_utf8),
                false => whole.end,
            };
        }
    }

    pub(crate) fn is_match(&self, text: &str) -> bool {
        let mut found = false;
        self.each_match(text, &mut |_| found = true);
        found
    }

    /// A pattern that must match a text from its start to its end.
    pub(crate) fn whole(pattern: &str) -> Result<Self> {
        Self::new(&format!("\\A(?:{pattern})\\z"), None)
    }

    /// Reads a replacement: `$1` and `${name}` stand for groups, and a
    /// backslash takes the meaning off the next character. `$12` is group
    /// 12 if there is one, otherwise group 1 followed by "2". An unknown
    /// group is refused if `strict`, and else left as it is written.
    pub(crate) fn replacement(&self, text: &str, strict: bool) -> Result<Replacement> {
        let mut pieces = Vec::new();
        let mut literal = String::new();
        let mut rest = text;
        while let Some(special) = rest.find(['$', '\\']) {
            literal.push_str(&rest[..special]);
            let escaped = rest.as_bytes()[special] == b'\\';
            rest = &rest[special + 1..];
            if escaped {
                if let Some(next) = rest.chars().next() {
                    literal.push(next);
                    rest = &rest[next.len_utf8()..];
                }
                continue;
            }
            match self.group_named(rest) {
                Ok((group, used)) => {
                    pieces.push((std::mem::take(&mut literal), Some(group)));
                    rest = &rest[used..];
                }
                Err(e) if strict => return Err(e),
                Err(_) => literal.push('$'),
            }
        }
        literal.push_str(rest);
        pieces.push((literal, None));
        Ok(Replacement(pieces))
    }

    /// The group a text refers to after the dollar sign, and the length of
    /// that reference.
    fn group_named(&self, text: &str) -> Result<(usize, usize)> {
        if let Some(named) = text.strip_prefix('{') {
            let (name, _) =
                named.split_once('}').ok_or_else(|| bad("named capturing group is missing trailing '}'"))?;
            let index = match &self.engine {
                Engine::Plain(regex) => regex.capture_names().position(|n| n == Some(name)),
                Engine::Fancy(regex) => regex.capture_names().position(|n| n == Some(name)),
            };
            return index
                .map(|index| (index, name.len() + 2))
                .ok_or_else(|| bad(format!("No group with name {{{name}}}")));
        }
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        match digits {
            0 if text.is_empty() => Err(bad("Illegal group reference: group index is missing")),
            0 => Err(bad("Illegal group reference")),
            _ => (1..=digits)
                .rev()
                .find_map(|n| text[..n].parse().ok().filter(|i| *i < self.groups).map(|i| (i, n)))
                .ok_or_else(|| bad(format!("No group {}", &text[..1]))),
        }
    }

    /// The text with matches replaced, or nothing when there are none.
    pub(crate) fn replace(&self, text: &str, with: &Replacement, all: bool) -> Option<String> {
        let mut out = String::new();
        let mut copied = 0;
        let mut found = false;
        self.each_match(text, &mut |groups| {
            let Some(whole) = groups[0].clone().filter(|_| all || !found) else { return };
            out.push_str(&text[copied..whole.start]);
            with.append(text, groups, &mut out);
            copied = whole.end;
            found = true;
        });
        out.push_str(&text[copied..]);
        found.then_some(out)
    }
}

/// Texts, each followed by a group of the match.
pub(crate) struct Replacement(Vec<(String, Option<usize>)>);

impl Replacement {
    pub(crate) fn append(&self, text: &str, groups: &Groups, out: &mut String) {
        for (literal, group) in &self.0 {
            out.push_str(literal);
            if let Some(range) = group.and_then(|group| groups[group].clone()) {
                out.push_str(&text[range]);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Flags {
    ignore_case: bool,
    /// Whether that goes for more than the letters of ASCII.
    unicode_case: bool,
    /// Whether only a line feed ends a line.
    unix_lines: bool,
    multiline: bool,
    dot_all: bool,
    comments: bool,
    unicode_classes: bool,
    literal: bool,
}

impl Flags {
    fn parse(names: &str) -> Result<Self> {
        let mut flags = Self::default();
        for name in names.split('|').map(str::trim).filter(|name| !name.is_empty()) {
            match name.to_ascii_uppercase().as_str() {
                "CASE_INSENSITIVE" => flags.ignore_case = true,
                "MULTILINE" => flags.multiline = true,
                "DOTALL" => flags.dot_all = true,
                "COMMENTS" => flags.comments = true,
                "LITERAL" => flags.literal = true,
                "UNICODE_CASE" => flags.unicode_case = true,
                "UNICODE_CHAR_CLASS" | "UNICODE_CHARACTER_CLASS" => {
                    flags.unicode_classes = true;
                    flags.unicode_case = true;
                }
                "UNIX_LINES" => flags.unix_lines = true,
                "CANON_EQ" => return Err(bad("regex flag [CANON_EQ] is not supported")),
                _ => return Err(bad(format!("Unknown regex flag [{name}]"))),
            }
        }
        Ok(flags)
    }
}

struct Translated {
    pattern: String,
    fancy: bool,
    /// Whether it asks where the text or a line of it starts or ends, in a
    /// way that depends on what ends a line.
    has_lines: bool,
}

/// Rewrites a Java pattern.
struct Translator<'a> {
    pattern: &'a str,
    at: usize,
    flags: Flags,
    /// The flags to go back to when each open group ends.
    open: Vec<Flags>,
    out: String,
    fancy: bool,
    has_lines: bool,
    exact_lines: bool,
}

impl<'a> Translator<'a> {
    fn run(pattern: &'a str, flags: Flags, exact_lines: bool) -> Result<Translated> {
        let fancy = exact_lines || needs_fancy(pattern);
        let mut translator = Self {
            pattern,
            at: 0,
            flags,
            open: Vec::new(),
            out: String::with_capacity(pattern.len() + 16),
            fancy,
            has_lines: false,
            exact_lines,
        };
        if flags.ignore_case && flags.unicode_case {
            translator.out.push_str("(?i)");
        }
        if flags.literal {
            translator.literal(pattern);
        } else {
            while let Some(c) = translator.next() {
                translator.one(c)?;
            }
        }
        Ok(Translated { pattern: translator.out, fancy, has_lines: translator.has_lines })
    }

    fn rest(&self) -> &'a str {
        &self.pattern[self.at..]
    }

    fn next(&mut self) -> Option<char> {
        let c = self.rest().chars().next()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text);
        if found {
            self.at += text.len();
        }
        found
    }

    fn error(&self, what: &str) -> Error {
        bad(format!("invalid pattern [{}]: {what} near index {}", self.pattern, self.at.saturating_sub(1)))
    }

    fn unsupported(&self, what: &str) -> Error {
        bad(format!("pattern [{}]: [{what}] is not supported", self.pattern))
    }

    fn one(&mut self, c: char) -> Result<()> {
        match c {
            '\\' => self.escape()?,
            '[' => self.class()?,
            '(' => self.group()?,
            ')' => {
                self.flags = self.open.pop().ok_or_else(|| self.error("Unmatched closing ')'"))?;
                self.out.push(')');
            }
            '.' if self.flags.dot_all => self.out.push_str("(?s:.)"),
            '.' if self.flags.unix_lines => self.out.push_str(r"[^\n]"),
            '.' => self.out.push_str(r"[^\n\r\x{85}\x{2028}\x{2029}]"),
            '^' if self.flags.multiline => self.start_of_line(),
            '$' if self.flags.multiline => self.end_of_line(),
            '$' => self.end_of_text(),
            '#' if self.flags.comments => while self.next().is_some_and(|c| !LINE_ENDS.contains(&c)) {},
            c if self.flags.comments && c.is_ascii_whitespace() => {}
            c if c.is_alphabetic() => self.literal(c.encode_utf8(&mut [0; 4])),
            c => self.out.push(c),
        }
        Ok(())
    }

    fn end_of_text(&mut self) {
        self.has_lines = true;
        self.out.push_str(match (self.exact_lines, self.flags.unix_lines) {
            (false, _) => r"\z",
            (true, true) => r"(?=\n?\z)",
            // Not between the two characters of one line end.
            (true, false) => r"(?:(?=(?:\r\n|[\r\x{85}\x{2028}\x{2029}])?\z)|(?<!\r)(?=\n\z))",
        });
    }

    fn end_of_line(&mut self) {
        self.has_lines = true;
        self.out.push_str(match self.exact_lines && !self.flags.unix_lines {
            false => "(?m:$)",
            true => r"(?:\z|(?=[\r\x{85}\x{2028}\x{2029}])|(?<!\r)(?=\n))",
        });
    }

    /// The end of the text starts no line, even after a line end.
    fn start_of_line(&mut self) {
        self.has_lines = true;
        self.out.push_str(match (self.exact_lines, self.flags.unix_lines) {
            (false, _) => "(?m:^)",
            (true, true) => r"(?m:^)(?!\z)",
            (true, false) => r"(?:\A|(?<=[\n\x{85}\x{2028}\x{2029}])|(?<=\r)(?!\n))(?!\z)",
        });
    }

    /// Characters that mean themselves, outside a character class.
    fn literal(&mut self, text: &str) {
        for c in text.chars() {
            match self.other_cases(c, c) {
                others if others.is_empty() => {
                    self.out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
                }
                others => self.out.push_str(&format!("[{c}{others}]")),
            }
        }
    }

    /// What else some characters stand for when case does not count, as the
    /// inside of a character class. By Unicode's rules the library does
    /// this itself, but for the letters that Java treats as an `i`.
    fn other_cases(&self, from: char, to: char) -> String {
        if !self.flags.ignore_case {
            return String::new();
        }
        if self.flags.unicode_case {
            let range = from..=to;
            return String::from(match (range.contains(&'i'), range.contains(&'I')) {
                (false, true) if from < to => "ı",
                (false, false) if from < to || !matches!(from, 'ı' | 'İ') => "",
                _ => "iıİ",
            });
        }
        let within = |first: char, last: char| (from.max(first)..=to.min(last)).map(swap_case);
        within('a', 'z').chain(within('A', 'Z')).collect()
    }

    fn group(&mut self) -> Result<()> {
        let outside = self.flags;
        if !self.eat("?") {
            self.out.push('(');
            self.open.push(outside);
            return Ok(());
        }
        for start in [":", "=", "!", ">", "<=", "<!"] {
            if self.eat(start) {
                self.out.push_str("(?");
                self.out.push_str(start);
                self.open.push(outside);
                return Ok(());
            }
        }
        if self.eat("<") {
            self.out.push_str("(?<");
            self.group_name()?;
            self.open.push(outside);
            return Ok(());
        }
        let mut on = true;
        loop {
            match self.next() {
                Some('-') => on = false,
                Some('i') => self.flags.ignore_case = on,
                Some('m') => self.flags.multiline = on,
                Some('s') => self.flags.dot_all = on,
                Some('x') => self.flags.comments = on,
                Some('U') => {
                    self.flags.unicode_classes = on;
                    self.flags.unicode_case |= on;
                }
                Some('u') => self.flags.unicode_case = on,
                Some('d') => self.flags.unix_lines = on,
                Some(end @ (':' | ')')) => {
                    let unicode = self.flags.ignore_case && self.flags.unicode_case;
                    self.out.push_str(if unicode { "(?i" } else { "(?-i" });
                    self.out.push(end);
                    if end == ':' {
                        self.open.push(outside);
                    }
                    return Ok(());
                }
                _ => return Err(self.error("Unknown inline modifier")),
            }
        }
    }

    /// The rest of `<name>`, as it is.
    fn group_name(&mut self) -> Result<()> {
        let end = self
            .rest()
            .find('>')
            .ok_or_else(|| self.error("named capturing group is missing trailing '>'"))?;
        self.out.push_str(&self.rest()[..=end]);
        self.at += end + 1;
        Ok(())
    }

    /// What follows a backslash outside a character class.
    fn escape(&mut self) -> Result<()> {
        let c = self.next().ok_or_else(|| self.error("Unexpected internal error"))?;
        match c {
            'Q' => {
                let literal = self.quoted();
                self.literal(literal);
            }
            'b' if self.flags.unicode_classes => self.out.push_str(r"\b"),
            'B' if self.flags.unicode_classes => self.out.push_str(r"\B"),
            'b' if self.fancy => {
                self.out.push_str(&format!("(?:(?<=[{WORD}])(?![{WORD}])|(?<![{WORD}])(?=[{WORD}]))"))
            }
            'B' if self.fancy => {
                self.out.push_str(&format!("(?:(?<=[{WORD}])(?=[{WORD}])|(?<![{WORD}])(?![{WORD}]))"))
            }
            'b' => self.out.push_str(r"(?-u:\b)"),
            // Elsewhere it could stand between the bytes of a character.
            'B' => return Err(self.unsupported(r"\B")),
            'A' => self.out.push_str(r"\A"),
            'z' => self.out.push_str(r"\z"),
            'Z' => self.end_of_text(),
            'R' => self.out.push_str(&format!(r"(?:\r\n|[{VERTICAL}])")),
            'k' | '1'..='9' if self.flags.ignore_case => {
                return Err(self.unsupported("a back reference without regard to case"));
            }
            'k' if self.eat("<") => {
                self.out.push_str(r"\k<");
                self.group_name()?;
            }
            'k' => return Err(self.error("\\k is not followed by '<' for named capturing group")),
            '1'..='9' => {
                self.out.push('\\');
                self.out.push(c);
            }
            _ => match self.escaped_set(c)? {
                Set::One(c) => self.literal(c.encode_utf8(&mut [0; 4])),
                // Java compares single characters without regard to case, not these.
                Set::Any(set) => self.out.push_str(&format!("(?-i:[{set}])")),
                Set::Not(set) => self.out.push_str(&format!("(?-i:[^{set}])")),
            },
        }
        Ok(())
    }

    /// What is between here and `\E`.
    fn quoted(&mut self) -> &'a str {
        let rest = self.rest();
        let end = rest.find(r"\E").unwrap_or(rest.len());
        self.at += (end + 2).min(rest.len());
        &rest[..end]
    }

    /// The meaning of an escape, after its backslash.
    fn escaped_set(&mut self, c: char) -> Result<Set> {
        let unicode = self.flags.unicode_classes;
        let class = |ascii: &str, all: &str| if unicode { all.to_string() } else { ascii.to_string() };
        let set = match c.to_ascii_lowercase() {
            'd' => class(DIGIT, r"\d"),
            'w' => class(WORD, r"\w"),
            's' => class(SPACE, r"\s"),
            'h' => HORIZONTAL.into(),
            'v' => VERTICAL.into(),
            'p' => self.property()?,
            _ => return Ok(Set::One(self.escaped_char(c)?)),
        };
        Ok(if c.is_ascii_uppercase() { Set::Not(set) } else { Set::Any(set) })
    }

    /// An escape that stands for one character.
    fn escaped_char(&mut self, c: char) -> Result<char> {
        let digits = |this: &mut Self, count: usize, radix: u32| -> Result<char> {
            let digits: String = this.rest().chars().take(count).take_while(|c| c.is_digit(radix)).collect();
            this.at += digits.len();
            u32::from_str_radix(&digits, radix)
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| this.error("Illegal escape sequence"))
        };
        Ok(match c {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\x0c',
            'a' => '\x07',
            'e' => '\x1b',
            '0' => digits(self, 3, 8)?,
            'x' if self.eat("{") => {
                let c = digits(self, 6, 16)?;
                if !self.eat("}") {
                    return Err(self.error("Unclosed hexadecimal escape sequence"));
                }
                c
            }
            'x' => digits(self, 2, 16)?,
            'u' => digits(self, 4, 16)?,
            c if c.is_ascii_alphanumeric() => return Err(self.unsupported(&format!("\\{c}"))),
            c => c,
        })
    }

    /// The name after `\p`, as the inside of a character class.
    fn property(&mut self) -> Result<String> {
        let name = match self.eat("{") {
            true => {
                let end = self.rest().find('}').ok_or_else(|| self.error("Unclosed character family"))?;
                let name = &self.rest()[..end];
                self.at += end + 1;
                name.to_string()
            }
            false => self.next().ok_or_else(|| self.error("Unknown character property"))?.to_string(),
        };
        let any_case = self.flags.ignore_case;
        if self.flags.unicode_classes {
            let set = match name.as_str() {
                "Lower" | "Upper" if any_case => r"\p{Lowercase}\p{Uppercase}\p{Lt}",
                "Lower" => r"\p{Lowercase}",
                "Upper" => r"\p{Uppercase}",
                "Alpha" => r"\p{Alphabetic}",
                "Digit" => r"\p{Nd}",
                "Alnum" => r"\p{Alphabetic}\p{Nd}",
                "Punct" => r"\p{P}",
                "Blank" => r"\p{Zs}\t",
                "Cntrl" => r"\p{Cc}",
                "XDigit" => r"\p{Nd}\p{Hex_Digit}",
                "Space" => r"\p{White_Space}",
                "Graph" => r"[^\p{White_Space}\p{Cc}\p{Cn}]",
                "Print" => r"[^\p{Zl}\p{Zp}\p{Cc}\p{Cn}]",
                _ => "",
            };
            if !set.is_empty() {
                return Ok(set.to_string());
            }
        }
        let set = match name.as_str() {
            "Lower" | "Upper" if any_case => "a-zA-Z",
            "Lower" => "a-z",
            "Upper" => "A-Z",
            "Lu" | "Ll" | "Lt" | "IsLu" | "IsLl" | "IsLt" if any_case => r"\p{Lu}\p{Ll}\p{Lt}",
            "javaLowerCase" | "javaUpperCase" | "IsLowercase" | "IsUppercase" if any_case => {
                r"\p{Lowercase}\p{Uppercase}\p{Lt}"
            }
            "ASCII" => r"\x00-\x7F",
            "Alpha" => "a-zA-Z",
            "Digit" => DIGIT,
            "Alnum" => "a-zA-Z0-9",
            "Punct" => r"!-/:-@\[-`{-~",
            "Graph" => "!-~",
            "Print" => " -~",
            "Blank" => r" \t",
            "Cntrl" => r"\x00-\x1F\x7F",
            "XDigit" => "0-9a-fA-F",
            "Space" => SPACE,
            "javaLowerCase" => r"\p{Lowercase}",
            "javaUpperCase" => r"\p{Uppercase}",
            "javaAlphabetic" => r"\p{Alphabetic}",
            "javaLetter" => r"\p{L}",
            "javaDigit" => r"\p{Nd}",
            "javaLetterOrDigit" => r"\p{L}\p{Nd}",
            _ => "",
        };
        if !set.is_empty() {
            return Ok(set.to_string());
        }
        if name.starts_with("In") || name.starts_with("java") || name.starts_with("blk=") {
            return Err(self.unsupported(&format!("\\p{{{name}}}")));
        }
        let name = name.strip_prefix("Is").unwrap_or(&name);
        Ok(format!("\\p{{{name}}}"))
    }

    /// A character class, after its opening bracket.
    fn class(&mut self) -> Result<()> {
        self.out.push('[');
        if self.eat("^") {
            self.out.push('^');
        }
        let mut first = true;
        loop {
            let c = self.next().ok_or_else(|| self.error("Unclosed character class"))?;
            match c {
                ']' if !first => {
                    self.out.push(']');
                    return Ok(());
                }
                '[' => self.class()?,
                '&' if self.eat("&") => self.out.push_str("&&"),
                '\\' if self.eat("Q") => {
                    let literal = self.quoted();
                    literal.chars().for_each(|c| self.characters(c, c));
                }
                c if self.flags.comments && c.is_ascii_whitespace() => {}
                c => match self.set_or_char(c)? {
                    Set::One(from) => self.range(from)?,
                    Set::Any(set) => self.out.push_str(&set),
                    Set::Not(set) => self.out.push_str(&format!("[^{set}]")),
                },
            }
            first = false;
        }
    }

    /// A character of a class, or the escape that starts with it.
    fn set_or_char(&mut self, c: char) -> Result<Set> {
        match c {
            '\\' => {
                let c = self.next().ok_or_else(|| self.error("Unclosed character class"))?;
                self.escaped_set(c)
            }
            c => Ok(Set::One(c)),
        }
    }

    /// A character of a class, with those up to the one after a dash.
    fn range(&mut self, from: char) -> Result<()> {
        let next = self.rest().strip_prefix('-').and_then(|rest| rest.chars().next());
        if next.is_none_or(|next| matches!(next, '[' | ']')) {
            self.characters(from, from);
            return Ok(());
        }
        self.at += 1;
        let c = self.next().ok_or_else(|| self.error("Illegal character range"))?;
        match self.set_or_char(c)? {
            Set::One(to) if from <= to => self.characters(from, to),
            _ => return Err(self.error("Illegal character range")),
        }
        Ok(())
    }

    fn characters(&mut self, from: char, to: char) {
        self.out.push_str(&escaped(from));
        if from < to {
            self.out.push('-');
            self.out.push_str(&escaped(to));
        }
        self.out.push_str(&self.other_cases(from, to));
    }
}

/// What an escape stands for: one character, or the inside of a character
/// class with the characters it means or does not mean.
enum Set {
    One(char),
    Any(String),
    Not(String),
}

fn swap_case(c: char) -> char {
    if c.is_ascii_lowercase() { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }
}

/// A character that means itself, inside a character class.
fn escaped(c: char) -> String {
    match c.is_alphanumeric() || !c.is_ascii() || c.is_ascii_control() || matches!(c, ' ' | '<' | '>') {
        true => c.to_string(),
        false => format!("\\{c}"),
    }
}

/// Whether the pattern looks around, refers back to a group, or never gives
/// back what it matched.
fn needs_fancy(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                if matches!(bytes.get(at + 1), Some(b'1'..=b'9' | b'k' | b'B')) {
                    return true;
                }
                at += 1;
            }
            b'(' if ["(?=", "(?!", "(?<=", "(?<!", "(?>"].iter().any(|g| pattern[at..].starts_with(g)) => {
                return true;
            }
            b'*' | b'+' | b'?' | b'}' if at > 0 && bytes.get(at + 1) == Some(&b'+') => return true,
            _ => {}
        }
        at += 1;
    }
    false
}

/// Finds the longest of several patterns at a place, with the kind of token
/// each stands for. Of those that match as much, the first counts.
pub(crate) struct Lexer {
    dfa: DFA,
    caches: Pool<
        Cache,
        Box<dyn Fn() -> Cache + Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>,
    >,
    kinds: Vec<Kind>,
}

impl Lexer {
    pub(crate) fn new(patterns: &[(String, Kind)]) -> Result<Self> {
        let config = hybrid::dfa::Config::new().match_kind(MatchKind::All).skip_cache_capacity_check(true);
        let texts: Vec<&str> = patterns.iter().map(|(pattern, _)| pattern.as_str()).collect();
        let dfa = DFA::builder()
            .configure(config)
            .syntax(syntax::Config::new().dot_matches_new_line(true))
            .build_many(&texts)
            .map_err(|e| {
                let cause = std::error::Error::source(&e).map(ToString::to_string);
                bad(format!("invalid pattern [{}]: {}", texts.join("|"), cause.unwrap_or(e.to_string())))
            })?;
        let for_caches = dfa.clone();
        let caches: Box<
            dyn Fn() -> Cache + Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe,
        > = Box::new(move || for_caches.create_cache());
        Ok(Self { dfa, caches: Pool::new(caches), kinds: patterns.iter().map(|(_, kind)| *kind).collect() })
    }

    /// Where the longest match that starts at `at` ends, and its kind.
    pub(crate) fn longest(&self, text: &str, at: usize) -> Option<(usize, Kind)> {
        let input = Input::new(text).range(at..).anchored(Anchored::Yes);
        let found = self.dfa.try_search_fwd(&mut self.caches.get(), &input).ok()??;
        Some((found.offset(), self.kinds[found.pattern().as_usize()]))
    }

    /// Rewrites a pattern of Lucene's language, in which `^`, `$` and `\d`
    /// have no meaning outside a character class.
    pub(crate) fn lucene(pattern: &str) -> Result<Self> {
        let mut out = String::with_capacity(pattern.len() + 8);
        let mut chars = pattern.chars().peekable();
        let mut in_class = false;
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    let next = chars.next().ok_or_else(|| bad("unexpected end-of-string"))?;
                    match next {
                        'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                            let set = match next.to_ascii_lowercase() {
                                'd' => DIGIT,
                                's' => r" \t\n\r",
                                _ => WORD,
                            };
                            let not = if next.is_ascii_uppercase() { "^" } else { "" };
                            out.push_str(&format!("[{not}{set}]"));
                        }
                        _ => out.push_str(&escaped(next)),
                    }
                }
                '"' if !in_class => {
                    let quoted: String = chars.by_ref().take_while(|c| *c != '"').collect();
                    out.push_str(&format!("(?:{})", regex::escape(&quoted)));
                }
                '~' | '&' | '<' | '>' | '@' | '#' if !in_class => {
                    return Err(bad(format!("pattern [{pattern}]: operator [{c}] is not supported")));
                }
                '[' if !in_class => {
                    in_class = true;
                    out.push('[');
                    if chars.next_if_eq(&'^').is_some() {
                        out.push('^');
                    }
                }
                ']' if in_class => {
                    in_class = false;
                    out.push(']');
                }
                '-' if in_class => out.push('-'),
                '^' | '$' => out.push_str(&escaped(c)),
                c if in_class => out.push_str(&escaped(c)),
                '(' => out.push_str("(?:"),
                c => out.push(c),
            }
        }
        Self::new(&[(out, Kind::Word)])
    }
}
