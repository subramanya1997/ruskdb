//! Regular expressions with the syntax of Java and Ruby.
//!
//! Most of them run on the `regex` crate, whose time is linear in the text.
//! Those that look around, refer back or never give back what they have run on
//! a matcher of our own that counts its steps.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use crate::machine::{Places, Program, TooManySteps};
use crate::syntax::{self, Assert, Flavour, Greed, Node, Parsed};

/// Bytes that a compiled expression may take. The smallest of these that is
/// enough is what it is said to take, as the `regex` crate does not tell.
const SIZES: [usize; 3] = [64 << 10, 512 << 10, 4 << 20];
/// Steps for one text, whatever is done to it. They take a few nanoseconds.
const STEPS: u64 = 20_000_000;
/// Matches before the time they take is looked at, and how long it may be.
/// One search is linear in the text, but there can be one for each character.
const MANY: usize = 1000;
const LONGEST: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Expression {
    source: String,
    groups: Vec<Option<String>>,
    engine: Engine,
    room: usize,
    warnings: Vec<String>,
}

#[derive(Debug)]
enum Engine {
    Plain(regex::Regex),
    /// The same for texts that do not end in a line break. `$` has a meaning
    /// before one that the plain expression cannot have.
    Almost(regex::Regex, Program),
    /// The same unless a match ends behind the line break that a text ends
    /// in. No line begins there, but the plain expression finds one.
    Lines(regex::Regex, Program),
    Stepped(Program),
}

impl Expression {
    pub fn new(source: &str, flavour: Flavour) -> Result<Expression, String> {
        let parsed = syntax::parse(source, flavour)?;
        let mut room = source.len();
        let mut program = || {
            let program = Program::new(&parsed, flavour)?;
            room += program.room();
            Ok::<_, String>(program)
        };
        let engine = if is_plain(&parsed.node, flavour) {
            let (regex, size) = plain(&parsed, flavour)?;
            let engine = if asks_for(&parsed.node, Assert::LastLineEnd) {
                Engine::Almost(regex, program()?)
            } else if asks_for(&parsed.node, Assert::LineStart) {
                Engine::Lines(regex, program()?)
            } else {
                Engine::Plain(regex)
            };
            room += size;
            engine
        } else {
            Engine::Stepped(program()?)
        };
        let syntax::Parsed { groups, warnings, .. } = parsed;
        Ok(Expression { source: source.to_string(), groups, engine, room, warnings })
    }

    /// Bytes it takes at most, for those who keep many.
    pub fn room(&self) -> usize {
        self.room
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// What is probably not meant as it is written.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The names of the groups, where they have any. The first is the whole.
    pub fn groups(&self) -> &[Option<String>] {
        &self.groups
    }

    fn engine(&self, text: &str) -> Result<&regex::Regex, &Program> {
        match &self.engine {
            Engine::Plain(regex) | Engine::Lines(regex, _) => Ok(regex),
            Engine::Almost(regex, program) => {
                let breaks = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];
                if text.ends_with(breaks) { Err(program) } else { Ok(regex) }
            }
            Engine::Stepped(program) => Err(program),
        }
    }

    pub fn is_match(&self, text: &str) -> Result<bool, TooManySteps> {
        match self.engine(text) {
            Ok(_) if self.at_last_line(text).is_some() => Ok(self.captures(text)?.is_some()),
            Ok(regex) => Ok(regex.is_match(text)),
            Err(program) => Ok(program.find(text, 0, &mut STEPS.clone())?.is_some()),
        }
    }

    /// Where the groups of the first match are.
    pub fn captures(&self, text: &str) -> Result<Option<Places>, TooManySteps> {
        self.find(text, 0, &mut STEPS.clone())
    }

    fn find(&self, text: &str, from: usize, steps: &mut u64) -> Result<Option<Places>, TooManySteps> {
        let regex = match self.engine(text) {
            Ok(regex) => regex,
            Err(program) => return program.find(text, from, steps),
        };
        let Some(found) = regex.captures_at(text, from) else { return Ok(None) };
        if let (Some(program), Some(whole)) = (self.at_last_line(text), found.get(0))
            && whole.end() == text.len()
        {
            // What the plain expression has not found before is not there.
            return program.find(text, whole.start(), steps);
        }
        let groups = 0..self.groups.len();
        let place = |group| found.get(group).map(|place| (place.start(), place.end()));
        Ok(Some(groups.map(place).collect()))
    }

    /// What decides about matches that end where this text does.
    fn at_last_line(&self, text: &str) -> Option<&Program> {
        match &self.engine {
            Engine::Lines(_, program) if text.ends_with('\n') => Some(program),
            _ => None,
        }
    }

    /// Calls something with each match, one after the other as Java finds
    /// them: an empty one may follow right behind another.
    fn each<E: From<TooManySteps>>(
        &self,
        text: &str,
        mut found: impl FnMut(&Places) -> Result<(), E>,
    ) -> Result<(), E> {
        let (mut from, mut steps) = (0, STEPS);
        let (mut count, mut since) = (0, None);
        while let Some(places) = self.find(text, from, &mut steps)? {
            let (start, end) = places[0].unwrap_or_default();
            found(&places)?;
            from = end;
            count += 1;
            if count % MANY == 0 && since.get_or_insert_with(Instant::now).elapsed() > LONGEST {
                return Err(TooManySteps.into());
            }
            if start == end {
                let Some(c) = text[end..].chars().next() else { break };
                from += c.len_utf8();
            }
        }
        Ok(())
    }

    /// Replaces every match, like `String.replaceAll` of Java. The text may
    /// not become longer than that.
    pub fn replace_all<'t>(
        &self,
        text: &'t str,
        with: &Replacement,
        longest: usize,
    ) -> Result<Cow<'t, str>, Failed> {
        if let Ok(regex) = self.engine(text)
            && !regex.is_match(text)
        {
            return Ok(Cow::Borrowed(text));
        }
        let (mut out, mut last) = (String::new(), 0);
        self.each(text, |places| {
            let (start, end) = places[0].unwrap_or_default();
            out.push_str(&text[last..start]);
            with.write(&self.groups, places, text, &mut out)?;
            last = end;
            if out.len() > longest { Err(Failed::TooLong) } else { Ok(()) }
        })?;
        if out.is_empty() && last == 0 {
            return Ok(Cow::Borrowed(text));
        }
        out.push_str(&text[last..]);
        Ok(Cow::Owned(out))
    }

    /// The parts between matches, like `String.split` of Java with a limit of
    /// 0, which drops empty ones at the end, or -1, which does not.
    pub fn split<'t>(&self, text: &'t str, keep_empty: bool) -> Result<Vec<&'t str>, TooManySteps> {
        self.split_most(text, usize::MAX, keep_empty)
    }

    /// The same, for no more than `most` parts.
    pub fn split_most<'t>(
        &self,
        text: &'t str,
        most: usize,
        keep_empty: bool,
    ) -> Result<Vec<&'t str>, TooManySteps> {
        let (mut parts, mut last) = (Vec::new(), 0);
        let mut matched = false;
        self.each(text, |places| {
            let (start, end) = places[0].unwrap_or_default();
            // Nothing comes before an empty match at the beginning.
            if parts.len() + 1 >= most || end == 0 {
                return Ok::<(), TooManySteps>(());
            }
            matched = true;
            parts.push(&text[last..start]);
            last = end;
            Ok(())
        })?;
        if !matched {
            return Ok(vec![text]);
        }
        parts.push(&text[last..]);
        while !keep_empty && parts.last().is_some_and(|part| part.is_empty()) {
            parts.pop();
        }
        Ok(parts)
    }
}

/// Why replacing came to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    TooManySteps,
    TooLong,
    /// The replacement names a group that there is not: `$3`
    NoGroup(usize),
    /// Anything else that is wrong with the replacement.
    Replacement(String),
}

impl From<TooManySteps> for Failed {
    fn from(_: TooManySteps) -> Failed {
        Failed::TooManySteps
    }
}

/// What matches are replaced by, with `$1` and `${name}` for its groups.
#[derive(Debug)]
pub struct Replacement(String);

impl Replacement {
    pub fn new(text: impl Into<String>) -> Replacement {
        Replacement(text.into())
    }

    fn write(
        &self,
        names: &[Option<String>],
        places: &Places,
        text: &str,
        out: &mut String,
    ) -> Result<(), Failed> {
        let wrong = |why: &str| Err(Failed::Replacement(why.to_string()));
        let mut rest = self.0.as_str();
        while let Some(at) = rest.find(['\\', '$']) {
            out.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            if rest[at..].starts_with('\\') {
                let Some(c) = after.chars().next() else {
                    return wrong("character to be escaped is missing");
                };
                out.push(c);
                rest = &after[c.len_utf8()..];
                continue;
            }
            let group = if let Some(named) = after.strip_prefix('{') {
                let length = named.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(named.len());
                let (name, after) = named.split_at(length);
                if name.is_empty() {
                    return wrong("named capturing group has 0 length name");
                }
                let Some(after) = after.strip_prefix('}') else {
                    return wrong("named capturing group is missing trailing '}'");
                };
                rest = after;
                match names.iter().position(|known| known.as_deref() == Some(name)) {
                    Some(group) => group,
                    None => return wrong(&format!("No group with name {{{name}}}")),
                }
            } else {
                let digit = |text: &str| text.chars().next().and_then(|c| c.to_digit(10));
                let Some(first) = digit(after) else {
                    let why = if after.is_empty() { "group index is missing" } else { "" };
                    return wrong(format!("Illegal group reference: {why}").trim_end_matches(": "));
                };
                let mut group = first as usize;
                rest = &after[1..];
                if group >= names.len() {
                    return Err(Failed::NoGroup(group));
                }
                // More digits belong to it as long as there is such a group.
                while let Some(digit) = digit(rest) {
                    let more = group * 10 + digit as usize;
                    if more >= names.len() {
                        break;
                    }
                    group = more;
                    rest = &rest[1..];
                }
                group
            };
            if let Some((start, end)) = places[group] {
                out.push_str(&text[start..end]);
            }
        }
        out.push_str(rest);
        Ok(())
    }
}

/// Whether the `regex` crate can do it.
fn is_plain(node: &Node, flavour: Flavour) -> bool {
    match node {
        Node::Back(_) | Node::Atomic(_) | Node::Look { .. } => false,
        Node::Repeat { greed: Greed::Possessive, .. } => false,
        // It has no word edges of ASCII that hold inside a character, and
        // knows only one line break.
        Node::Assert(Assert::NoWordEdge | Assert::LineStart | Assert::LineEnd) => flavour == Flavour::Ruby,
        Node::All(nodes) | Node::Any(nodes) => nodes.iter().all(|node| is_plain(node, flavour)),
        Node::Repeat { node, .. } | Node::Group(_, node) => is_plain(node, flavour),
        _ => true,
    }
}

fn asks_for(node: &Node, wanted: Assert) -> bool {
    match node {
        Node::Assert(assert) => *assert == wanted,
        Node::All(nodes) | Node::Any(nodes) => nodes.iter().any(|node| asks_for(node, wanted)),
        Node::Repeat { node, .. } | Node::Group(_, node) => asks_for(node, wanted),
        _ => false,
    }
}

fn plain(parsed: &Parsed, flavour: Flavour) -> Result<(regex::Regex, usize), String> {
    let mut out = String::new();
    write(&parsed.node, flavour, &mut out);
    for size in SIZES {
        match regex::RegexBuilder::new(&out).size_limit(size).nest_limit(400).build() {
            Ok(regex) => return Ok((regex, size)),
            Err(regex::Error::CompiledTooBig(_)) => {}
            Err(other) => return Err(other.to_string()),
        }
    }
    Err("the expression is too large".to_string())
}

/// Writes an expression the way the `regex` crate reads it.
fn write(node: &Node, flavour: Flavour, out: &mut String) {
    match node {
        Node::Empty => out.push_str("(?:)"),
        Node::Char(c) => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        Node::Class(class) => {
            if class.ranges().is_empty() {
                // Matches nothing.
                return out.push_str(r"[a&&b]");
            }
            out.push('[');
            for range in class.ranges() {
                out.push_str(&format!(r"\x{{{:X}}}-\x{{{:X}}}", range.start() as u32, range.end() as u32));
            }
            out.push(']');
        }
        Node::Assert(assert) => out.push_str(match assert {
            Assert::TextStart => r"\A",
            Assert::TextEnd | Assert::LastLineEnd => r"\z",
            Assert::LineStart => "(?m:^)",
            Assert::LineEnd => "(?m:$)",
            Assert::WordEdge if flavour == Flavour::Ruby => r"\b",
            Assert::WordEdge => r"(?-u:\b)",
            Assert::NoWordEdge => r"\B",
        }),
        Node::All(nodes) => nodes.iter().for_each(|node| match node {
            Node::Any(_) => {
                out.push_str("(?:");
                write(node, flavour, out);
                out.push(')');
            }
            _ => write(node, flavour, out),
        }),
        Node::Any(nodes) => {
            for (i, node) in nodes.iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                write(node, flavour, out);
            }
        }
        Node::Repeat { node, min, max, greed } => {
            out.push_str("(?:");
            write(node, flavour, out);
            out.push(')');
            match (min, max) {
                (0, None) => out.push('*'),
                (1, None) => out.push('+'),
                (0, Some(1)) => out.push('?'),
                (min, None) => out.push_str(&format!("{{{min},}}")),
                (min, Some(max)) => out.push_str(&format!("{{{min},{max}}}")),
            }
            if *greed == Greed::Lazy {
                out.push('?');
            }
        }
        Node::Group(_, node) => {
            out.push('(');
            write(node, flavour, out);
            out.push(')');
        }
        // Not plain.
        Node::Back(_) | Node::Atomic(_) | Node::Look { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn java(source: &str) -> Expression {
        Expression::new(source, Flavour::Java).unwrap_or_else(|why| panic!("{source}: {why}"))
    }

    fn replace(source: &str, with: &str, text: &str) -> Result<String, Failed> {
        java(source).replace_all(text, &Replacement::new(with), 1000).map(Cow::into_owned)
    }

    #[test]
    fn replaces_like_java() {
        for (source, with, text, result) in [
            ("", "-", "abc", "-a-b-c-"),
            ("b*", "-", "abc", "-a--c-"),
            ("$", "-", "abc\n", "abc-\n-"),
            ("(?m)^", "-", "a\nb", "-a\n-b"),
            (".", "-", "a\r\nb", "-\r\n-"),
            (r"\s+", "", "a b\u{a0}c", "ab\u{a0}c"),
            (r"[^\w]", "-", "é.a", "--a"),
            (r"\bé", "-", "é a", "é a"),
            (r"\Ba", "-", "a aa", "a a-"),
            ("(a)", "$12", "aba", "a2ba2"),
            ("(?<q>a)", r"[${q}]\$", "aba", "[a]$b[a]$"),
            (r"(?<=\d)(?=(\d{3})+$)", ",", "1234567", "1,234,567"),
            (r"(a)\1", "-", "aab", "-b"),
            (r"(?<!a+)b", "x", "bbab", "xxab"),
            ("a++b|(?>c+)d", "-", "aabccd", "--"),
            (r"[a-z&&[^b]]", "-", "abc", "-b-"),
            ("(?i)a|b", "-", "ABab", "----"),
            (r"\Qa.\Eb", "-", "a.baxb", "-axb"),
            (r"(?x) a b # both", "-", "ab", "-"),
            (r"\x41\u0042\0103", "-", "ABC", "-"),
        ] {
            assert_eq!(replace(source, with, text).as_deref(), Ok(result), "{source}");
        }
        assert_eq!(replace("a", "$1", "a"), Err(Failed::NoGroup(1)));
        assert_eq!(replace("a", "aaaaaaaaaa", &"a".repeat(200)), Err(Failed::TooLong));
    }

    #[test]
    fn splits_like_java() {
        let split = |source: &str, text: &str, keep| java(source).split(text, keep).unwrap().join("|");
        assert_eq!(split(",", "a,,b,,", false), "a||b");
        assert_eq!(split(",", "a,,b,,", true), "a||b||");
        assert_eq!(split("", "abc", false), "a|b|c");
        assert_eq!(split("(?=b)", "abab", false), "a|ba|b");
        assert_eq!(split(",", "", false), "");
        assert_eq!(java(",").split(",", false).unwrap().len(), 0);
        assert_eq!(java("=").split_most("a=b=c", 2, true).unwrap(), ["a", "b=c"]);
    }

    #[test]
    fn says_what_is_wrong() {
        for (source, why) in [
            ("(", "Unclosed group near index 1\n("),
            ("*", "Dangling meta character '*' near index 0\n*\n^"),
            ("a{", "Illegal repetition near index 2\na{"),
            ("[a", "Unclosed character class near index 1\n[a\n ^"),
            ("a)", "Unmatched closing ')' near index 0\na)\n^"),
            ("\\", "Unescaped trailing backslash near index 1\n\\"),
            ("a{2,1}", "Illegal repetition range near index 5\na{2,1}\n     ^"),
            (r"\p{Foo}", "Unknown character property name {Foo} near index 6\n\\p{Foo}\n      ^"),
            ("[b-a]", "Illegal character range near index 3\n[b-a]\n   ^"),
            (r"\k<z>", "named capturing group <z> does not exist near index 4\n\\k<z>\n    ^"),
            (r"(a)\2", "there is no group 2 to refer back to"),
        ] {
            assert_eq!(Expression::new(source, Flavour::Java).unwrap_err(), why, "{source}");
        }
        let deep = "(".repeat(5000) + &")".repeat(5000);
        assert!(Expression::new(&deep, Flavour::Java).is_err());
        assert!(Expression::new("(?=((a{1000}){1000}){1000})", Flavour::Java).is_err());
        assert!(Expression::new("(((a{1000}){1000}){1000})", Flavour::Java).is_err());
    }

    #[test]
    fn hopeless_searches_end() {
        let text = "a".repeat(5000) + "b";
        assert_eq!(java("(?=x|)(a+a+)+$").is_match(&text), Err(TooManySteps));
        assert_eq!(java("(a+a+)+$").is_match(&text), Ok(false));
    }

    /// Whatever is asked for, compiling it ends soon, and what it takes is
    /// known.
    #[test]
    fn compiling_is_bounded() {
        let began = Instant::now();
        let big = "a?".repeat(50_000);
        let many = |text: &str, times: usize| text.repeat(times);
        for source in [
            // Repetitions of nothing, which add nothing.
            "(?=(?:(?:(?:){10000}){10000}){10000})a".to_string(),
            "(?:(?:(?:(?=)){10000}){10000}){10000}".to_string(),
            // What is not even there, looked at again and again.
            format!("(?=(?:(?:{big}){{0}}+){{10000}})"),
            format!("(?=(?:(?<=(?:{big}){{0}})){{10000}})"),
            many(r"\p{L}", 40_000),
            format!("[{}]", many(r"\p{L}", 40_000)),
            many("(?<n>a)", 30_000),
            many("a", 300_000),
        ] {
            let start = &source[..source.len().min(40)];
            assert!(Expression::new(&source, Flavour::Ruby).is_err(), "{start}");
        }
        let distinct: String = (0..40_000).filter_map(|n| char::from_u32(0x2_0000 + 2 * n)).collect();
        assert!(java(&format!("[{distinct}]")).is_match("\u{20002}").unwrap());
        assert!(began.elapsed() < Duration::from_secs(30), "{:?}", began.elapsed());

        // Classes are kept once, however often they are repeated.
        let one = java(r"(?=\p{L})a").room();
        assert!(one > 4_000 && java(r"(?=\p{L}{1000})a").room() < one + 100_000);
        // Names of classes can be anything.
        assert!(Expression::new("[[:é:]]", Flavour::Ruby).is_err());
    }

    /// Both engines have to agree, whatever the expression.
    #[test]
    fn engines_agree() {
        let mut state = 7u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % below
        };
        let pieces = [
            "a", "b", ".", "[ab]", "[^a]", "é", r"\b", "(", ")", "|", "*", "+?", "{1,2}", "?", "^", "$",
            r"\w",
        ];
        let mut compared = 0;
        for _ in 0..5_000 {
            let source: String = (0..1 + random(8)).map(|_| pieces[random(pieces.len())]).collect();
            let text: String = (0..random(7)).map(|_| ["a", "b", "é", " ", "\n"][random(5)]).collect();
            for flavour in [Flavour::Java, Flavour::Ruby] {
                let Ok(parsed) = syntax::parse(&source, flavour) else { continue };
                let expression = Expression::new(&source, flavour).unwrap();
                if expression.engine(&text).is_err() {
                    continue;
                }
                let expected = expression.captures(&text).unwrap();
                assert_eq!(expression.is_match(&text), Ok(expected.is_some()), "{source} in {text:?}");
                let stepped = Program::new(&parsed, flavour).unwrap().find(&text, 0, &mut STEPS.clone());
                let whole = |places: &Places| places[0];
                assert_eq!(
                    stepped.unwrap().as_ref().map(whole),
                    expected.as_ref().map(whole),
                    "{source} in {text:?}"
                );
                compared += 1;
            }
        }
        assert!(compared > 1000, "{compared}");
    }

    #[test]
    fn no_line_begins_behind_the_last_line_break() {
        let ruby = |source: &str, text: &str| {
            let found = Expression::new(source, Flavour::Ruby).unwrap().captures(text).unwrap();
            found.and_then(|places| places[0])
        };
        assert_eq!(ruby("^$", "a\n"), None);
        assert_eq!(ruby("^$", "a\nb\n"), None);
        assert_eq!(ruby(r"^\s*$", "abc\n"), None);
        assert_eq!(ruby("^$", "a\n\n"), Some((2, 2)));
        assert_eq!(ruby("^$", ""), Some((0, 0)));
        assert_eq!(ruby("^b*|$", "a\n"), Some((0, 0)));
        assert_eq!(ruby(r"\n(^|c*)", "ab\n"), Some((2, 3)));
        assert_eq!(ruby(r"a\n^", "a\n"), None);
        // However long the text before it is.
        assert_eq!(ruby("^$", &("a".repeat(3_000_000) + "\n")), None);
    }

    #[test]
    fn flags_hold_for_the_rest_of_a_group_in_ruby() {
        let whole = |source: &str, flavour, text: &str| {
            let found = Expression::new(source, flavour).unwrap().captures(text).unwrap();
            found.and_then(|places| places[0]).map(|(from, to)| text[from..to].to_string())
        };
        for (source, text, in_ruby, in_java) in [
            ("^(?i)error|warn", "a WARN", None, Some("WARN")),
            ("^(?i)error|warn", "Error", Some("Error"), Some("Error")),
            ("^(?i)error|warn", "WARN", Some("WARN"), Some("WARN")),
            ("x(?:a(?i)b|c)d", "xaCd", Some("xaCd"), None),
            ("x(?:a(?i)b|c)d", "xaBD", None, None),
            ("a(?i)b|(?-i)c|d", "ad", Some("ad"), Some("d")),
            ("a(?i)b|(?-i)c|d", "aC", None, None),
        ] {
            assert_eq!(whole(source, Flavour::Ruby, text).as_deref(), in_ruby, "{source} in {text}");
            let java = whole(source, Flavour::Java, text);
            assert_eq!(java.as_deref(), in_java, "{source} in {text}");
        }
        assert!(Expression::new(&"(?i)".repeat(5000), Flavour::Ruby).is_err());
    }
}
