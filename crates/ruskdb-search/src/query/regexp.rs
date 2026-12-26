//! Lucene's regular expressions. They always match a whole word, and have
//! operators others lack: `&` for both of two, `~` for anything but,
//! `<1-100>` for numbers, `@` for any text, `#` for nothing at all, and
//! quotes for literal text.

use super::automaton::{Effort, Matcher, Nfa, Part, TooComplex, cases};

/// Groups within groups. Each takes a piece of the stack.
const MAX_DEPTH: usize = 150;

const LAST: u32 = char::MAX as u32;

/// Which of the optional operators are operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Flags {
    complement: bool,
    interval: bool,
    intersection: bool,
    any_string: bool,
    empty: bool,
    quotes: bool,
}

impl Flags {
    pub const ALL: Self = Self {
        complement: true,
        interval: true,
        intersection: true,
        any_string: true,
        empty: true,
        quotes: true,
    };
    const NONE: Self = Self {
        complement: false,
        interval: false,
        intersection: false,
        any_string: false,
        empty: false,
        quotes: true,
    };

    /// `INTERVAL|COMPLEMENT`. The flag that is not known, otherwise.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut flags = Self::NONE;
        for flag in text.split('|').filter(|flag| !flag.is_empty()) {
            match flag.to_ascii_uppercase().as_str() {
                "ALL" => return Ok(Self::ALL),
                "NONE" => return Ok(Self::NONE),
                "COMPLEMENT" => flags.complement = true,
                "INTERVAL" => flags.interval = true,
                "INTERSECTION" => flags.intersection = true,
                "ANYSTRING" => flags.any_string = true,
                "EMPTY" => flags.empty = true,
                _ => return Err(flag.to_string()),
            }
        }
        Ok(flags)
    }
}

/// An expression that has been read. Repetitions are written out later, so
/// that reading stays cheap.
#[derive(Debug, Clone)]
enum Expression {
    /// One letter in any of the ranges.
    Letter(Vec<(u32, u32)>),
    Text(String),
    AnyText,
    Never,
    Numbers(String, String),
    Sequence(Vec<Expression>),
    Either(Vec<Expression>),
    Both(Box<Expression>, Box<Expression>),
    Not(Box<Expression>),
    Repeat(Box<Expression>, u32, Option<u32>),
}

struct Parser {
    letters: Vec<char>,
    at: usize,
    depth: usize,
    flags: Flags,
    any_case: bool,
}

type Parsed<T = Expression> = Result<T, String>;

/// The machine for a regular expression, or what is wrong with it.
pub(crate) fn compile(
    pattern: &str,
    flags: Flags,
    any_case: bool,
    effort: &mut Effort,
) -> Result<Matcher, String> {
    let mut parser = Parser { letters: pattern.chars().collect(), at: 0, depth: 0, flags, any_case };
    let expression = match parser.letters.is_empty() {
        true => Expression::Text(String::new()),
        false => {
            let whole = parser.union()?;
            if parser.more() {
                return Err(format!("end-of-string expected at position {}", parser.at));
            }
            whole
        }
    };
    let mut nfa = Nfa::new();
    let built = build(&expression, &mut nfa, effort, any_case);
    let matcher = built.and_then(|part| nfa.finish(part, effort)).map_err(|TooComplex(why)| why)?;
    Ok(matcher.called(format!("/{pattern}/")))
}

impl Parser {
    fn more(&self) -> bool {
        self.at < self.letters.len()
    }

    fn peek(&self) -> Option<char> {
        self.letters.get(self.at).copied()
    }

    fn take(&mut self, letter: char) -> bool {
        let found = self.peek() == Some(letter);
        self.at += usize::from(found);
        found
    }

    fn next(&mut self) -> Parsed<char> {
        let letter = self.peek().ok_or("unexpected end-of-string")?;
        self.at += 1;
        Ok(letter)
    }

    fn expect(&mut self, letter: char) -> Parsed<()> {
        match self.take(letter) {
            true => Ok(()),
            false => Err(format!("expected '{letter}' at position {}", self.at)),
        }
    }

    fn deeper<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!("nested more than {MAX_DEPTH} levels deep at position {}", self.at));
        }
        let read = read(self);
        self.depth -= 1;
        read
    }

    fn union(&mut self) -> Parsed {
        let mut ways = vec![self.intersection()?];
        while self.take('|') {
            ways.push(self.intersection()?);
        }
        Ok(if ways.len() == 1 { ways.remove(0) } else { Expression::Either(ways) })
    }

    fn intersection(&mut self) -> Parsed {
        let mut all = self.sequence()?;
        let mut count = 0;
        while self.flags.intersection && self.take('&') {
            count += 1;
            if count > MAX_DEPTH {
                return Err(format!("more than {MAX_DEPTH} intersections"));
            }
            all = Expression::Both(Box::new(all), Box::new(self.sequence()?));
        }
        Ok(all)
    }

    fn sequence(&mut self) -> Parsed {
        let mut parts = vec![self.repetition()?];
        while let Some(letter) = self.peek()
            && !matches!(letter, ')' | '|')
            && !(letter == '&' && self.flags.intersection)
        {
            parts.push(self.repetition()?);
        }
        Ok(if parts.len() == 1 { parts.remove(0) } else { Expression::Sequence(parts) })
    }

    fn repetition(&mut self) -> Parsed {
        let mut expression = self.complement()?;
        let mut count = 0;
        loop {
            let (min, max) = match self.peek() {
                Some('?') => (0, Some(1)),
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('{') => {
                    self.at += 1;
                    let min = self.integer()?;
                    let max = match self.take(',') {
                        true if self.peek().is_some_and(|c| c.is_ascii_digit()) => Some(self.integer()?),
                        true => None,
                        false => Some(min),
                    };
                    self.expect('}')?;
                    if let Some(max) = max.filter(|max| *max < min) {
                        return Err(format!("invalid repetition range(out of order): {min}..{max}"));
                    }
                    // The loop below steps over the last letter.
                    self.at -= 1;
                    (min, max)
                }
                _ => return Ok(expression),
            };
            self.at += 1;
            count += 1;
            // `a**` says no more than `a*`.
            if (min, max) == (0, None) && matches!(expression, Expression::Repeat(_, 0, None)) {
                continue;
            }
            if count > MAX_DEPTH {
                return Err(format!("repeated more than {MAX_DEPTH} times at position {}", self.at));
            }
            expression = Expression::Repeat(Box::new(expression), min, max);
        }
    }

    fn integer(&mut self) -> Parsed<u32> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at == start {
            return Err(format!("integer expected at position {start}"));
        }
        let digits: String = self.letters[start..self.at].iter().collect();
        digits.parse().map_err(|_| format!("For input string: \"{digits}\""))
    }

    fn complement(&mut self) -> Parsed {
        if self.flags.complement && self.take('~') {
            let inner = self.deeper(Self::complement)?;
            return Ok(Expression::Not(Box::new(inner)));
        }
        if self.take('[') {
            let but = self.take('^');
            let mut ranges = Vec::new();
            loop {
                self.class(&mut ranges)?;
                if !self.more() || self.peek() == Some(']') {
                    break;
                }
            }
            self.expect(']')?;
            return Ok(Expression::Letter(if but { all_but(ranges) } else { ranges }));
        }
        self.simple()
    }

    /// One letter, range or named class between brackets.
    fn class(&mut self, ranges: &mut Vec<(u32, u32)>) -> Parsed<()> {
        if let Some(named) = self.named_class()? {
            ranges.extend(named);
            return Ok(());
        }
        let first = self.letter()?;
        if self.take('-') {
            let last = self.letter()?;
            let (first, last) = (first as u32, last as u32);
            if first > last {
                return Err(format!("invalid range: from ({first}) cannot be > to ({last})"));
            }
            ranges.push((first, last));
        } else {
            ranges.extend(cases(first, self.any_case));
        }
        Ok(())
    }

    /// `\d` and the like.
    fn named_class(&mut self) -> Parsed<Option<Vec<(u32, u32)>>> {
        if self.peek() != Some('\\') {
            return Ok(None);
        }
        let Some(&name) = self.letters.get(self.at + 1) else { return Ok(None) };
        let ranges = |ranges: &[(char, char)]| ranges.iter().map(|(a, b)| (*a as u32, *b as u32)).collect();
        let digits: Vec<(u32, u32)> = ranges(&[('0', '9')]);
        let spaces = ranges(&[('\t', '\n'), ('\r', '\r'), (' ', ' ')]);
        let words = ranges(&[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')]);
        let class = match name {
            'd' => digits,
            'D' => all_but(digits),
            's' => spaces,
            'S' => all_but(spaces),
            'w' => words,
            'W' => all_but(words),
            // Kept for what may come to mean something.
            c if c.is_ascii_alphabetic() => return Err(format!("invalid character class \\{}", c as u32)),
            _ => return Ok(None),
        };
        self.at += 2;
        Ok(Some(class))
    }

    fn letter(&mut self) -> Parsed<char> {
        self.take('\\');
        self.next()
    }

    fn simple(&mut self) -> Parsed {
        if let Some(named) = self.named_class()? {
            return Ok(Expression::Letter(named));
        }
        let flags = self.flags;
        if self.take('.') {
            return Ok(Expression::Letter(vec![(0, LAST)]));
        }
        if flags.empty && self.take('#') {
            return Ok(Expression::Never);
        }
        if flags.any_string && self.take('@') {
            return Ok(Expression::AnyText);
        }
        if flags.quotes && self.take('"') {
            return self.until('"').map(Expression::Text);
        }
        if self.take('(') {
            if self.take(')') {
                return Ok(Expression::Text(String::new()));
            }
            let inner = self.deeper(Self::union)?;
            self.expect(')')?;
            return Ok(inner);
        }
        if flags.interval && self.take('<') {
            let numbers = self.until('>')?;
            let digits = |text: &str| {
                !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.parse::<i32>().is_ok()
            };
            return match numbers.split_once('-') {
                Some((low, high)) if digits(low) && digits(high) => {
                    Ok(Expression::Numbers(low.to_string(), high.to_string()))
                }
                _ => Err(format!("interval syntax error at position {}", self.at - 1)),
            };
        }
        let letter = self.letter()?;
        Ok(Expression::Letter(cases(letter, self.any_case)))
    }

    fn until(&mut self, end: char) -> Parsed<String> {
        let start = self.at;
        while self.peek().is_some_and(|c| c != end) {
            self.at += 1;
        }
        let text = self.letters[start..self.at].iter().collect();
        self.expect(end)?;
        Ok(text)
    }
}

/// Every letter that is in none of the ranges.
fn all_but(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out = Vec::new();
    let mut next = 0;
    for (first, last) in ranges {
        if first > next {
            out.push((next, first - 1));
        }
        next = next.max(last + 1);
    }
    if next <= LAST {
        out.push((next, LAST));
    }
    out
}

/// No deeper than what was read.
fn build(of: &Expression, nfa: &mut Nfa, effort: &mut Effort, any_case: bool) -> Result<Part, TooComplex> {
    match of {
        Expression::Letter(ranges) => nfa.letter(ranges),
        Expression::Text(text) => nfa.text(text, any_case),
        Expression::AnyText => nfa.any_text(),
        Expression::Never => nfa.never(),
        Expression::Numbers(low, high) => nfa.numbers(low, high),
        Expression::Sequence(parts) => {
            let mut whole = nfa.empty()?;
            for part in parts {
                let next = build(part, nfa, effort, any_case)?;
                whole = nfa.then(whole, next);
            }
            Ok(whole)
        }
        Expression::Either(ways) => {
            let ways = ways.iter().map(|way| build(way, nfa, effort, any_case));
            let ways = ways.collect::<Result<Vec<_>, _>>()?;
            nfa.either(&ways)
        }
        Expression::Both(a, b) => {
            let (a, b) = (build(a, nfa, effort, any_case)?, build(b, nfa, effort, any_case)?);
            nfa.both(a, b, effort)
        }
        Expression::Not(inner) => {
            let inner = build(inner, nfa, effort, any_case)?;
            nfa.anything_but(inner, effort)
        }
        Expression::Repeat(inner, min, max) => {
            nfa.repeat(*min, *max, |nfa| build(inner, nfa, effort, any_case))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::super::automaton::{DEFAULT_STATES, MOST_STATES};
    use super::*;

    fn compile(pattern: &str, flags: Flags, any_case: bool, states: u32) -> Result<Matcher, String> {
        super::compile(pattern, flags, any_case, &mut Effort::new(states))
    }

    fn matched(pattern: &str, flags: Flags, any_case: bool, words: &[&str]) -> Vec<String> {
        let matcher = compile(pattern, flags, any_case, DEFAULT_STATES)
            .unwrap_or_else(|why| panic!("{pattern}: {why}"));
        words.iter().filter(|word| matcher.matches(word)).map(|word| word.to_string()).collect()
    }

    /// The expected words are what Elasticsearch finds.
    #[test]
    fn lucenes_operators() {
        let words = [
            "quick", "abc", "ab", "a", "", "1", "01", "001", "15", "100", "0100", "7", "a.b", "a*b", "naïve",
            "日本", "~a", "a&b", "\\d", "foo123", "aaa",
        ];
        for (pattern, expected) in [
            ("qu.*", "quick"),
            ("~(.*[a-z].*)", ",1,01,001,15,100,0100,7,日本"),
            ("~a.*&.*b.*", "abc,ab,a.b,a*b,a&b"),
            (".*&a.*", "abc,ab,a,a.b,a*b,a&b,aaa"),
            ("<1-100>", "1,01,001,15,100,0100,7"),
            ("<100-1>", "1,01,001,15,100,0100,7"),
            ("<01-15>", "01,15"),
            ("<2-16>", "15,7"),
            ("foo<100-200>", "foo123"),
            ("#", ""),
            ("a@", "abc,ab,a,a.b,a*b,a&b,aaa"),
            ("\"a.b\"", "a.b"),
            ("a|ab", "ab,a"),
            ("a{3,}", "aaa"),
            ("a{1,2}", "a"),
            ("(a|b){2}c?", "abc,ab"),
            ("\\d+", "1,01,001,15,100,0100,7"),
            ("[\\d]{2}", "01,15"),
            ("[^a-z]", "1,7"),
            ("\\W+", "日本"),
            ("a**", "a,,aaa"),
            ("a\\.b", "a.b"),
            ("na.ve", "naïve"),
            ("日.", "日本"),
            ("[]a]", "a"),
            ("~(a.*)&[a-z]+", "quick"),
            ("~(~a)", "a"),
            ("*a", ""),
        ] {
            let found = matched(pattern, Flags::ALL, false, &words).join(",");
            assert_eq!(found, expected, "{pattern}");
        }
        assert_eq!(matched("", Flags::ALL, false, &words), [""]);
        assert_eq!(matched("~a", Flags::parse("NONE").unwrap(), false, &words), ["~a"]);
        assert_eq!(matched("a&b", Flags::parse("INTERVAL").unwrap(), false, &words), ["a&b"]);
        assert_eq!(Flags::parse("ALL|WHAT"), Ok(Flags::ALL));
        assert_eq!(Flags::parse("WHAT"), Err("WHAT".into()));
        let cases = ["quick", "QUICK", "É"];
        assert_eq!(matched("[q]uick|é", Flags::ALL, true, &cases), cases);
        assert_eq!(matched("[p-r]uick", Flags::ALL, true, &cases), ["quick"]);
    }

    #[test]
    fn what_is_wrong_is_said() {
        for (pattern, why) in [
            ("(", "unexpected end-of-string"),
            ("a|", "unexpected end-of-string"),
            ("a)", "end-of-string expected at position 1"),
            ("[a", "expected ']' at position 2"),
            ("[]", "expected ']' at position 2"),
            ("[c-a]", "invalid range: from (99) cannot be > to (97)"),
            ("a{2,1}", "invalid repetition range(out of order): 2..1"),
            ("a{,2}", "integer expected at position 2"),
            ("a{2", "expected '}' at position 3"),
            ("<a-b>", "interval syntax error at position 4"),
            ("\"a", "expected '\"' at position 2"),
            ("\\bq", "invalid character class \\98"),
        ] {
            assert_eq!(compile(pattern, Flags::ALL, false, DEFAULT_STATES).unwrap_err(), why, "{pattern}");
        }
    }

    /// No pattern of the length that is allowed may take long or much room,
    /// whatever is in it.
    #[test]
    fn nothing_takes_long() {
        for pattern in [
            "((a{1,50}){1,50}){1,50}".to_string(),
            "(a?){100000}".into(),
            "((((a{99}){99}){99}){99}){99}".into(),
            "(a{0}){4000000000}".into(),
            "(((a{0}){9999}){9999}){9999}".into(),
            "(.*a){400}".into(),
            "(a|b)*a(a|b){500}".into(),
            "~(".repeat(400) + "a",
            "~".repeat(1000),
            "(".repeat(1000),
            "~(a.*b)".repeat(140),
            ".*a.*&".repeat(160) + "b",
            "a?".repeat(500),
            "(a*)*".repeat(200),
            "[^a]*".repeat(200),
            "<1-2000000000>".repeat(70),
            "a+".repeat(500),
            "*".repeat(1000),
            "a".to_string() + &"*?+".repeat(333),
        ] {
            // Many times what the slowest takes, as other tests may keep the
            // machine busy. Without limits it would be hours.
            let is_quick = || {
                let started = Instant::now();
                let _ = compile(&pattern, Flags::ALL, true, MOST_STATES);
                started.elapsed() < Duration::from_secs(20)
            };
            assert!((0..3).any(|_| is_quick()), "{pattern}");
        }
    }
}
