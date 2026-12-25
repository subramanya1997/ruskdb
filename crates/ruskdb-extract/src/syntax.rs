//! Reads regular expressions as Java and Ruby write them.

use std::sync::Arc;

use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, HirKind};

/// Whose rules an expression follows. `gsub` and the like have Java's, and
/// grok has those of Ruby.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Flavour {
    Java,
    Ruby,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Greed {
    Greedy,
    Lazy,
    /// Gives nothing back once it has it.
    Possessive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Assert {
    TextStart,
    TextEnd,
    /// The end, or the line break that is the last thing before it.
    LastLineEnd,
    LineStart,
    LineEnd,
    WordEdge,
    NoWordEdge,
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Empty,
    Char(char),
    /// Shared, as repetitions are written out in the end.
    Class(Arc<ClassUnicode>),
    Assert(Assert),
    All(Vec<Node>),
    Any(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greed: Greed,
    },
    /// The first group is 1.
    Group(usize, Box<Node>),
    /// What a group has matched.
    Back(usize),
    Atomic(Box<Node>),
    Look {
        behind: bool,
        wanted: bool,
        node: Box<Node>,
    },
}

pub(crate) struct Parsed {
    pub node: Node,
    /// The names of the groups, where they have any. The first is the whole.
    pub groups: Vec<Option<String>>,
    /// How many ranges of characters its classes have.
    pub ranges: usize,
    /// What works, but is probably not what was meant.
    pub warnings: Vec<String>,
}

/// Groups inside each other. Both engines walk the tree recursively.
const DEEP: u32 = 100;
/// Repetitions of one thing.
const MOST: u32 = 10_000;
/// Characters of an expression.
const LONGEST: usize = 256 << 10;
/// Groups an expression may have. Each match has to remember them all.
const MOST_GROUPS: usize = 1000;
/// Ranges in all classes together. A few letters can stand for hundreds.
const MOST_RANGES: usize = 256 << 10;
/// More of them tell nobody anything.
const MOST_WARNINGS: usize = 10;

const ENDS_AT_ESCAPE: &str = "end pattern at escape";
/// For what only goes wrong in Java.
const UNTOLD: &str = "the expression is wrong";

#[derive(Clone, Copy, Default)]
struct Flags {
    any_case: bool,
    /// `^` and `$` are about lines.
    lines: bool,
    dot_is_all: bool,
    spaced: bool,
}

struct Parser<'a> {
    source: &'a str,
    chars: Vec<char>,
    at: usize,
    flavour: Flavour,
    flags: Flags,
    groups: Vec<Option<String>>,
    ranges: usize,
    warnings: Vec<String>,
    /// Whether it refers to groups by their numbers.
    counts: bool,
    depth: u32,
}

type Read<T> = Result<T, String>;

pub(crate) fn parse(source: &str, flavour: Flavour) -> Read<Parsed> {
    let flags = Flags { lines: flavour == Flavour::Ruby, ..Flags::default() };
    if source.len() > LONGEST {
        return Err(format!("the expression has more than {LONGEST} characters"));
    }
    let chars = source.chars().collect();
    let mut parser = Parser {
        source,
        chars,
        at: 0,
        flavour,
        flags,
        groups: vec![None],
        ranges: 0,
        warnings: Vec::new(),
        counts: false,
        depth: 0,
    };
    let node = parser.alternatives()?;
    if parser.at < parser.chars.len() {
        let at = parser.at.saturating_sub(1);
        return Err(parser.wrong("Unmatched closing ')'", "unmatched close parenthesis", at));
    }
    let groups = parser.groups.len();
    if let Some(missing) = highest_reference(&node).filter(|group| *group >= groups) {
        return Err(format!("there is no group {missing} to refer back to"));
    }
    // In Ruby, groups have either names or numbers. One name is that of the
    // group around a whole pattern.
    let ruby = flavour == Flavour::Ruby;
    if ruby && parser.counts && parser.groups.iter().flatten().count() > 1 {
        return Err("numbered backref/call is not allowed. (use name)".to_string());
    }
    let Parser { groups, ranges, warnings, .. } = parser;
    Ok(Parsed { node, groups, ranges, warnings })
}

fn highest_reference(node: &Node) -> Option<usize> {
    match node {
        Node::Back(group) => Some(*group),
        Node::All(nodes) | Node::Any(nodes) => nodes.iter().filter_map(highest_reference).max(),
        Node::Repeat { node, .. } | Node::Group(_, node) | Node::Atomic(node) | Node::Look { node, .. } => {
            highest_reference(node)
        }
        _ => None,
    }
}

impl Parser<'_> {
    /// An error the way Java words it, pointing at the place, or the way that
    /// Ruby does. The latter's patterns are part of a longer one, so a place
    /// in that would tell nothing.
    fn wrong(&self, what: &str, in_ruby: &str, at: usize) -> String {
        if self.flavour == Flavour::Ruby {
            return in_ruby.to_string();
        }
        let pointer = if at < self.chars.len() { format!("\n{}^", " ".repeat(at)) } else { String::new() };
        format!("{what} near index {at}\n{}{pointer}", self.source)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn take(&mut self, text: &str) -> bool {
        let there = text.chars().enumerate().all(|(i, c)| self.chars.get(self.at + i) == Some(&c));
        if there {
            self.at += text.chars().count();
        }
        there
    }

    /// Steps over blanks and comments, where they mean nothing.
    fn skip_blanks(&mut self) {
        while self.flags.spaced {
            match self.peek() {
                Some(c) if c.is_ascii_whitespace() => self.at += 1,
                Some('#') => while self.next().is_some_and(|c| c != '\n') {},
                _ => break,
            }
        }
    }

    fn alternatives(&mut self) -> Read<Node> {
        let outer = self.flags;
        let mut choices = vec![self.sequence()?];
        while self.take("|") {
            choices.push(self.sequence()?);
        }
        self.flags = outer;
        Ok(if choices.len() == 1 { choices.remove(0) } else { Node::Any(choices) })
    }

    fn sequence(&mut self) -> Read<Node> {
        let mut nodes = Vec::new();
        loop {
            self.skip_blanks();
            match self.peek() {
                None | Some('|' | ')') => break,
                _ => {}
            }
            let node = self.atom()?;
            nodes.push(self.repeated(node)?);
        }
        Ok(match nodes.len() {
            0 => Node::Empty,
            1 => nodes.remove(0),
            _ => Node::All(nodes),
        })
    }

    fn repeated(&mut self, mut node: Node) -> Read<Node> {
        let mut rounds = 0;
        loop {
            self.skip_blanks();
            let begin = self.at;
            let (min, max, counted) = match self.peek() {
                Some('*') => (0, None, false),
                Some('+') => (1, None, false),
                Some('?') => (0, Some(1), false),
                Some('{') => match self.counts()? {
                    Some((min, max)) => (min, max, true),
                    None => return Ok(node),
                },
                _ => return Ok(node),
            };
            // Ruby allows one after the other, which only makes sense twice.
            if rounds > 0 && self.flavour == Flavour::Java {
                let sign = self.chars[begin];
                return Err(self.wrong(&format!("Dangling meta character '{sign}'"), UNTOLD, begin));
            }
            rounds += 1;
            if rounds > 3 {
                return Err("there are too many repetitions of repetitions".to_string());
            }
            if !counted {
                self.at += 1;
            }
            let possessive = self.flavour == Flavour::Java || !counted;
            // What Ruby has a fixed number of is optional with a `?` behind.
            let fixed = counted && !self.chars[begin..self.at].contains(&',');
            let greed = if !(fixed && self.flavour == Flavour::Ruby) && self.take("?") {
                Greed::Lazy
            } else if possessive && self.take("+") {
                Greed::Possessive
            } else {
                Greed::Greedy
            };
            node = Node::Repeat { node: Box::new(node), min, max, greed };
        }
    }

    /// `{2}`, `{2,}` or `{2,5}`, and in Ruby `{,5}`. There, anything else is
    /// just text.
    fn counts(&mut self) -> Read<Option<(u32, Option<u32>)>> {
        let begin = self.at;
        self.at += 1;
        let from = self.digits();
        let (min, max) = if self.take(",") { (from, self.digits()) } else { (from, from) };
        let one = self.chars.get(self.at - 1) != Some(&',') && from == max;
        let ruby = self.flavour == Flavour::Ruby;
        let closed = self.take("}");
        let valid = closed && (min.is_some() || (ruby && max.is_some()));
        if !valid {
            if ruby {
                self.at = begin;
                return Ok(None);
            }
            let at = if min.is_some() { self.at } else { begin + 1 };
            let what = if min.is_some() { "Unclosed counted closure" } else { "Illegal repetition" };
            return Err(self.wrong(what, UNTOLD, at));
        }
        let min = min.unwrap_or(0);
        let max = if one { Some(min) } else { max };
        if min > MOST || max.is_some_and(|max| max > MOST) {
            return Err(format!("no more than {MOST} repetitions can be asked for"));
        }
        if max.is_some_and(|max| max < min) {
            let in_ruby = "upper is smaller than lower in repeat range";
            return Err(self.wrong("Illegal repetition range", in_ruby, self.at - 1));
        }
        Ok(Some((min, max)))
    }

    fn digits(&mut self) -> Option<u32> {
        let begin = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        let digits: String = self.chars[begin..self.at].iter().collect();
        if digits.is_empty() { None } else { Some(digits.parse().unwrap_or(u32::MAX)) }
    }

    fn atom(&mut self) -> Read<Node> {
        let begin = self.at;
        let Some(c) = self.next() else { return Ok(Node::Empty) };
        Ok(match c {
            '(' => return self.group(begin),
            '[' => {
                let class = self.class()?;
                return self.one_of(class);
            }
            '.' => return self.one_of(self.dot()),
            '^' if self.flags.lines => Node::Assert(Assert::LineStart),
            '^' => Node::Assert(Assert::TextStart),
            '$' if self.flags.lines => Node::Assert(Assert::LineEnd),
            '$' => Node::Assert(Assert::LastLineEnd),
            '\\' => return self.escape(),
            '*' | '+' | '?' => {
                let what = format!("Dangling meta character '{c}'");
                return Err(self.wrong(&what, "target of repeat operator is not specified", begin));
            }
            '{' if self.flavour == Flavour::Java => {
                return Err(self.wrong("Illegal repetition", UNTOLD, begin));
            }
            ']' => {
                self.warn("regular expression has ']' without escape");
                self.literal(c)
            }
            c => self.literal(c),
        })
    }

    fn warn(&mut self, what: &str) {
        if self.flavour == Flavour::Ruby && self.warnings.len() < MOST_WARNINGS {
            self.warnings.push(what.to_string());
        }
    }

    fn count(&mut self, class: &ClassUnicode) -> Read<()> {
        self.ranges += class.ranges().len();
        match self.ranges > MOST_RANGES {
            true => Err("the expression is too large".to_string()),
            false => Ok(()),
        }
    }

    fn one_of(&mut self, class: ClassUnicode) -> Read<Node> {
        self.count(&class)?;
        Ok(Node::Class(Arc::new(class)))
    }

    fn literal(&self, c: char) -> Node {
        if self.flags.any_case && c.is_ascii_alphabetic() {
            let both = [c.to_ascii_lowercase(), c.to_ascii_uppercase()];
            return Node::Class(Arc::new(ClassUnicode::new(both.map(|c| ClassUnicodeRange::new(c, c)))));
        }
        Node::Char(c)
    }

    fn dot(&self) -> ClassUnicode {
        let breaks: &[(char, char)] = match self.flavour {
            _ if self.flags.dot_is_all => &[],
            Flavour::Java => &[('\n', '\n'), ('\r', '\r'), ('\u{85}', '\u{85}'), ('\u{2028}', '\u{2029}')],
            Flavour::Ruby => &[('\n', '\n')],
        };
        let mut class = ranges(breaks);
        class.negate();
        class
    }

    fn nested(&mut self) -> Read<Node> {
        self.depth += 1;
        if self.depth > DEEP {
            return Err("the groups are nested too deeply".to_string());
        }
        let node = self.alternatives()?;
        self.depth -= 1;
        Ok(node)
    }

    fn deeper(&mut self) -> Read<Node> {
        let node = self.nested()?;
        if !self.take(")") {
            let in_ruby = "end pattern with unmatched parenthesis";
            return Err(self.wrong("Unclosed group", in_ruby, self.chars.len()));
        }
        Ok(node)
    }

    fn group(&mut self, begin: usize) -> Read<Node> {
        if self.groups.len() > MOST_GROUPS {
            return Err(format!("the expression has more than {MOST_GROUPS} groups"));
        }
        if !self.take("?") {
            let number = self.groups.len();
            self.groups.push(None);
            return Ok(Node::Group(number, Box::new(self.deeper()?)));
        }
        let look = [("=", false, true), ("!", false, false), ("<=", true, true), ("<!", true, false)];
        for (sign, behind, wanted) in look {
            if self.take(sign) {
                return Ok(Node::Look { behind, wanted, node: Box::new(self.deeper()?) });
            }
        }
        if self.take(">") {
            return Ok(Node::Atomic(Box::new(self.deeper()?)));
        }
        if self.take(":") {
            return self.deeper();
        }
        if self.take("#") {
            while self.next().is_some_and(|c| c != ')') {}
            return Ok(Node::Empty);
        }
        if self.take("<") || self.take("P<") {
            let name = self.name('>')?;
            if self.groups.iter().flatten().any(|known| *known == name) && self.flavour == Flavour::Java {
                let what = format!("Named capturing group <{name}> is already defined");
                return Err(self.wrong(&what, UNTOLD, self.at - 1));
            }
            if self.flavour == Flavour::Ruby && name.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
                return Err(format!("invalid group name <{name}>"));
            }
            let number = self.groups.len();
            self.groups.push(Some(name));
            return Ok(Node::Group(number, Box::new(self.deeper()?)));
        }
        let outer = self.flags;
        let mut on = true;
        loop {
            match self.next() {
                Some('-') => on = false,
                Some('i') => self.flags.any_case = on,
                Some('m') if self.flavour == Flavour::Ruby => self.flags.dot_is_all = on,
                Some('m') => self.flags.lines = on,
                Some('s') if self.flavour == Flavour::Java => self.flags.dot_is_all = on,
                Some('x') => self.flags.spaced = on,
                // Unicode's idea of cases and classes, and `\n` as the only
                // line break, make a difference to no sensible pattern here.
                Some('u' | 'U' | 'd') if self.flavour == Flavour::Java => {}
                // In Ruby they hold for all that is left of the group around
                // them, with its alternatives.
                Some(')') if self.flavour == Flavour::Ruby => {
                    let node = self.nested()?;
                    self.flags = outer;
                    return Ok(node);
                }
                Some(')') => return Ok(Node::Empty),
                Some(':') => {
                    let node = self.deeper();
                    self.flags = outer;
                    return node;
                }
                Some(_) => {
                    let in_ruby = "undefined group option";
                    return Err(self.wrong("Unknown inline modifier", in_ruby, self.at - 1));
                }
                None => return Err(self.wrong("Unclosed group", "end pattern in group", begin + 1)),
            }
        }
    }

    fn name(&mut self, end: char) -> Read<String> {
        let mut name = String::new();
        loop {
            match self.next() {
                Some(c) if c == end => break,
                Some(c) => name.push(c),
                None => {
                    // The last one closes the group around the pattern.
                    let in_ruby = format!("invalid group name <{}>", name.strip_suffix(')').unwrap_or(&name));
                    let what = "named capturing group is missing trailing '>'";
                    return Err(self.wrong(what, &in_ruby, self.at));
                }
            }
        }
        if name.is_empty() {
            let what = "named capturing group has 0 length name";
            return Err(self.wrong(what, "group name is empty", self.at));
        }
        Ok(name)
    }

    /// Everything after a backslash that is not in a class.
    fn escape(&mut self) -> Read<Node> {
        let ruby = self.flavour == Flavour::Ruby;
        let Some(c) = self.peek() else {
            return Err(self.wrong("Unescaped trailing backslash", ENDS_AT_ESCAPE, self.at));
        };
        let assert = match c {
            'A' => Some(Assert::TextStart),
            'z' => Some(Assert::TextEnd),
            'Z' => Some(Assert::LastLineEnd),
            'b' => Some(Assert::WordEdge),
            'B' => Some(Assert::NoWordEdge),
            _ => None,
        };
        if let Some(assert) = assert {
            self.at += 1;
            return Ok(Node::Assert(assert));
        }
        match c {
            '1'..='9' => {
                self.at += 1;
                let mut group = c as usize - '0' as usize;
                // More digits belong to it as long as there is such a group.
                while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
                    let more = group * 10 + digit as usize;
                    if self.numbered(more).is_none() {
                        break;
                    }
                    group = more;
                    self.at += 1;
                }
                if ruby { self.back_to(group) } else { Ok(Node::Back(group)) }
            }
            'k' => {
                self.at += 1;
                if !self.take("<") {
                    let what = "\\k is not followed by '<' for named capturing group";
                    return Err(self.wrong(what, what, self.at));
                }
                let name = self.name('>')?;
                if let Some(group) = name.parse().ok().filter(|_| ruby) {
                    return self.back_to(group);
                }
                match self.groups.iter().rposition(|known| known.as_deref() == Some(&*name)) {
                    Some(group) => Ok(Node::Back(group)),
                    None => {
                        let what = format!("named capturing group <{name}> does not exist");
                        Err(self.wrong(&what, &format!("undefined name <{name}> reference"), self.at - 1))
                    }
                }
            }
            'R' => {
                self.at += 1;
                let one = ranges(&[('\n', '\r'), ('\u{85}', '\u{85}'), ('\u{2028}', '\u{2029}')]);
                let one = self.one_of(one)?;
                Ok(Node::Any(vec![Node::All(vec![Node::Char('\r'), Node::Char('\n')]), one]))
            }
            'Q' if !ruby => {
                self.at += 1;
                let mut nodes = Vec::new();
                while self.peek().is_some() && !self.take("\\E") {
                    let c = self.next().unwrap_or_default();
                    nodes.push(self.literal(c));
                }
                // What follows repeats only the last one.
                let Some(last) = nodes.pop() else { return Ok(Node::Empty) };
                nodes.push(self.repeated(last)?);
                Ok(Node::All(nodes))
            }
            'G' | 'X' => Err(format!("\\{c} is not supported")),
            'K' | 'g' if ruby => Err(format!("\\{c} is not supported")),
            _ => match self.escaped(false)? {
                Escaped::Char(c) => Ok(self.literal(c)),
                Escaped::Class(class) => self.one_of(class),
            },
        }
    }

    /// The group a number stands for, of those there are so far. Ruby counts
    /// only those that have no names.
    fn numbered(&self, number: usize) -> Option<usize> {
        let mut groups = self.groups.iter().enumerate();
        let ruby = self.flavour == Flavour::Ruby;
        groups.by_ref().filter(|(_, name)| !ruby || name.is_none()).nth(number).map(|(group, _)| group)
    }

    fn back_to(&mut self, number: usize) -> Read<Node> {
        self.counts = true;
        let group = self.numbered(number).filter(|group| *group > 0);
        group.map(Node::Back).ok_or_else(|| "invalid backref number/name".to_string())
    }

    /// What stands for characters, in a class or outside.
    fn escaped(&mut self, in_class: bool) -> Read<Escaped> {
        let Some(c) = self.next() else {
            return Err(self.wrong("Unescaped trailing backslash", ENDS_AT_ESCAPE, self.at));
        };
        let ruby = self.flavour == Flavour::Ruby;
        let class = match c.to_ascii_lowercase() {
            'd' => Some(ranges(&[('0', '9')])),
            'w' => Some(ranges(&[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')])),
            's' => Some(ranges(&[('\t', '\r'), (' ', ' ')])),
            'h' if ruby => Some(ranges(&[('0', '9'), ('A', 'F'), ('a', 'f')])),
            'h' => Some(ranges(&[
                ('\t', '\t'),
                (' ', ' '),
                ('\u{a0}', '\u{a0}'),
                ('\u{1680}', '\u{1680}'),
                ('\u{180e}', '\u{180e}'),
                ('\u{2000}', '\u{200a}'),
                ('\u{202f}', '\u{202f}'),
                ('\u{205f}', '\u{205f}'),
                ('\u{3000}', '\u{3000}'),
            ])),
            'v' => Some(ranges(&[('\n', '\r'), ('\u{85}', '\u{85}'), ('\u{2028}', '\u{2029}')])),
            'p' => Some(self.property()?),
            _ => None,
        };
        if let Some(mut class) = class {
            if c.is_ascii_uppercase() {
                class.negate();
            }
            return Ok(Escaped::Class(class));
        }
        let one = match c {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\u{c}',
            'a' => '\u{7}',
            'e' => '\u{1b}',
            '0' => self.code(8, if ruby { 2 } else { 3 })?,
            'x' if self.take("{") => {
                let code = self.code(16, 8)?;
                if !self.take("}") {
                    let in_ruby = "invalid code point value";
                    return Err(self.wrong("Unclosed hexadecimal escape sequence", in_ruby, self.at));
                }
                code
            }
            'x' => self.code(16, 2)?,
            'u' if !ruby => self.unit()?,
            'c' => {
                let c = self.next().unwrap_or('@') as u32 as u8;
                char::from(if ruby { c & 31 } else { c ^ 64 })
            }
            'C' | 'M' if ruby => return Err(format!("\\{c} is not supported")),
            c if c.is_ascii_alphabetic() && !ruby => {
                return Err(self.wrong("Illegal/unsupported escape sequence", UNTOLD, self.at - 1));
            }
            c => {
                if c.is_ascii_alphabetic() && c != 'u' && (in_class || c != 'Q') {
                    self.warn(&format!("Unknown escape \\{c} is ignored"));
                }
                c
            }
        };
        Ok(Escaped::Char(one))
    }

    fn code(&mut self, radix: u32, most: usize) -> Read<char> {
        let mut code = 0;
        for _ in 0..most {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(radix)) else { break };
            code = code * radix + digit;
            self.at += 1;
        }
        char::from_u32(code)
            .ok_or_else(|| self.wrong("Illegal character code", "too big wide-char value", self.at))
    }

    /// `\u0041`, or two of them for one character.
    fn unit(&mut self) -> Read<char> {
        let mut four = || {
            let digits: String = self.chars.iter().skip(self.at).take(4).collect();
            self.at += digits.chars().count();
            if digits.len() == 4 { u16::from_str_radix(&digits, 16).ok() } else { None }
        };
        let Some(first) = four() else {
            return Err(self.wrong("Illegal Unicode escape sequence", UNTOLD, self.at));
        };
        let mut units = vec![first];
        if (0xD800..0xDC00).contains(&first) && self.take("\\u") {
            let digits: String = self.chars.iter().skip(self.at).take(4).collect();
            self.at += digits.chars().count();
            units.extend(u16::from_str_radix(&digits, 16));
        }
        match char::decode_utf16(units).next() {
            Some(Ok(c)) => Ok(c),
            _ => Err(self.wrong("Illegal Unicode escape sequence", UNTOLD, self.at)),
        }
    }

    /// `\p{Alpha}`, `\p{IsLatin}`, `\p{javaLowerCase}`, `\pL`.
    fn property(&mut self) -> Read<ClassUnicode> {
        let begin = self.at;
        let mut name = String::new();
        if self.take("{") {
            while let Some(c) = self.next().filter(|c| *c != '}') {
                name.push(c);
            }
        } else {
            name.extend(self.next());
        }
        let (name, negated) = name.strip_prefix('^').map_or((name.as_str(), false), |name| (name, true));
        if let Some(mut class) = posix(name) {
            if negated {
                class.negate();
            }
            return Ok(class);
        }
        let known = match name {
            "javaLowerCase" => "Lowercase",
            "javaUpperCase" => "Uppercase",
            "javaWhitespace" => "White_Space",
            "javaLetter" => "L",
            "javaDigit" => "Nd",
            other => other.strip_prefix("Is").or(other.strip_prefix("In")).unwrap_or(other),
        };
        let braced = known.chars().all(|c| c.is_ascii_alphanumeric() || "_ -=".contains(c));
        let hir = braced.then(|| regex_syntax::parse(&format!(r"\p{{{known}}}")).ok()).flatten();
        match hir.map(|hir| hir.into_kind()) {
            Some(HirKind::Class(Class::Unicode(mut class))) => {
                if negated {
                    class.negate();
                }
                Ok(class)
            }
            _ => Err(self.wrong(
                &format!("Unknown character property name {{{name}}}"),
                &format!("invalid character property name <{name}>"),
                if begin < self.at { self.at - 1 } else { begin },
            )),
        }
    }

    /// The rest of a class, after its bracket.
    fn class(&mut self) -> Read<ClassUnicode> {
        self.depth += 1;
        if self.depth > DEEP {
            return Err("the classes are nested too deeply".to_string());
        }
        let negated = self.take("^");
        let opened = self.at;
        let mut class = ClassUnicode::empty();
        // Single characters and ranges, to be sorted once.
        let mut ones = Vec::new();
        // The left sides of `&&`.
        let mut both: Option<ClassUnicode> = None;
        let mut first = true;
        loop {
            let begin = self.at;
            let Some(c) = self.next() else {
                let is_empty = self.chars[opened..].starts_with(&[']']);
                let in_ruby = if is_empty { "empty char-class" } else { "premature end of char-class" };
                return Err(self.wrong("Unclosed character class", in_ruby, self.chars.len() - 1));
            };
            let low = match c {
                ']' if !first => break,
                '[' if self.take(":") => {
                    let name: String = self.chars[self.at..].iter().take_while(|c| **c != ':').collect();
                    self.at += name.chars().count();
                    let (plain, not) = name.strip_prefix('^').map_or((&*name, false), |name| (name, true));
                    let plain = match plain {
                        "xdigit" => "XDigit".to_string(),
                        "ascii" => "ASCII".to_string(),
                        // As it stands, if the first is not a letter of ASCII.
                        name => match name.split_at_checked(1) {
                            Some((first, rest)) => first.to_ascii_uppercase() + rest,
                            None => name.to_string(),
                        },
                    };
                    let known = posix(&plain).filter(|_| self.take(":]"));
                    let Some(mut known) = known else {
                        return Err(self.wrong("Unknown POSIX class", "invalid POSIX bracket type", begin));
                    };
                    if not {
                        known.negate();
                    }
                    class.union(&known);
                    None
                }
                '[' => {
                    class.union(&self.class()?);
                    None
                }
                '&' if self.take("&") => {
                    class.union(&ClassUnicode::new(ones.drain(..)));
                    let left = std::mem::replace(&mut class, ClassUnicode::empty());
                    match &mut both {
                        Some(both) => both.intersect(&left),
                        None => both = Some(left),
                    }
                    None
                }
                '\\' if self.flavour == Flavour::Java && self.take("Q") => {
                    while self.peek().is_some() && !self.take("\\E") {
                        let c = self.next().unwrap_or_default();
                        ones.push(ClassUnicodeRange::new(c, c));
                    }
                    None
                }
                '\\' if self.flavour == Flavour::Ruby && self.take("b") => Some('\u{8}'),
                '\\' => match self.escaped(true)? {
                    Escaped::Char(c) => Some(c),
                    Escaped::Class(known) => {
                        self.count(&known)?;
                        class.union(&known);
                        None
                    }
                },
                c if self.flags.spaced && self.flavour == Flavour::Java && c.is_ascii_whitespace() => None,
                c => Some(c),
            };
            first = false;
            let Some(low) = low else { continue };
            // A dash at the end stands for itself.
            let ranged = self.peek() == Some('-')
                && !matches!(self.chars.get(self.at + 1), None | Some(']' | '['))
                && !(self.chars.get(self.at + 1) == Some(&'&') && self.chars.get(self.at + 2) == Some(&'&'));
            let mut high = low;
            if ranged {
                self.at += 1;
                high = match self.next() {
                    Some('\\') => match self.escaped(true)? {
                        Escaped::Char(c) => c,
                        Escaped::Class(known) => {
                            self.count(&known)?;
                            class.union(&known);
                            ones.push(ClassUnicodeRange::new('-', '-'));
                            low
                        }
                    },
                    Some(c) => c,
                    None => low,
                };
                if high < low {
                    let in_ruby = "empty range in char class";
                    return Err(self.wrong("Illegal character range", in_ruby, self.at - 1));
                }
            }
            ones.push(ClassUnicodeRange::new(low, high));
        }
        class.union(&ClassUnicode::new(ones));
        if let Some(both) = both {
            class.intersect(&both);
        }
        if self.flags.any_case {
            fold(&mut class);
        }
        if negated {
            class.negate();
        }
        self.depth -= 1;
        Ok(class)
    }
}

enum Escaped {
    Char(char),
    Class(ClassUnicode),
}

fn ranges(ranges: &[(char, char)]) -> ClassUnicode {
    ClassUnicode::new(ranges.iter().map(|(from, to)| ClassUnicodeRange::new(*from, *to)))
}

/// Adds the other case of each ASCII letter.
fn fold(class: &mut ClassUnicode) {
    let mut letters = class.clone();
    letters.intersect(&ranges(&[('A', 'Z'), ('a', 'z')]));
    let other =
        |c: char| if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() };
    for range in letters.ranges() {
        class.push(ClassUnicodeRange::new(other(range.start()), other(range.end())));
    }
}

fn posix(name: &str) -> Option<ClassUnicode> {
    Some(match name {
        "Lower" => ranges(&[('a', 'z')]),
        "Upper" => ranges(&[('A', 'Z')]),
        "ASCII" => ranges(&[('\0', '\x7f')]),
        "Alpha" => ranges(&[('A', 'Z'), ('a', 'z')]),
        "Digit" => ranges(&[('0', '9')]),
        "Alnum" => ranges(&[('0', '9'), ('A', 'Z'), ('a', 'z')]),
        "Punct" => ranges(&[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')]),
        "Graph" => ranges(&[('!', '~')]),
        "Print" => ranges(&[(' ', '~')]),
        "Blank" => ranges(&[('\t', '\t'), (' ', ' ')]),
        "Cntrl" => ranges(&[('\0', '\x1f'), ('\x7f', '\x7f')]),
        "XDigit" => ranges(&[('0', '9'), ('A', 'F'), ('a', 'f')]),
        "Space" => ranges(&[('\t', '\r'), (' ', ' ')]),
        "Word" => ranges(&[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')]),
        _ => return None,
    })
}
