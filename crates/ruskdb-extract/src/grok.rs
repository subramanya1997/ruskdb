//! Grok: named regular expressions, put together from a dictionary, as in
//! `%{IP:client} %{WORD:verb}`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use crate::expression::Expression;
use crate::machine::TooManySteps;
use crate::syntax::Flavour;

/// What the fields of the larger patterns are called.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Naming {
    /// `clientip` and the like, as they have been since the beginning.
    #[default]
    Legacy,
    /// The names of the Elastic Common Schema: `source.address`
    Ecs,
}

type Dictionary = BTreeMap<&'static str, Cow<'static, str>>;

/// The patterns everybody can use, by their usual names. Their expressions
/// were written for RuskDB, for a matcher that takes linear time and so does
/// not look around. They may find a little more or less around their edges
/// than those of others. A name that begins with `_` is only for the
/// patterns themselves.
pub fn dictionary(naming: Naming) -> &'static Dictionary {
    fn read(naming: Naming, own: &'static str) -> Dictionary {
        const SHARED: [&str; 2] = [include_str!("patterns/common.txt"), include_str!("patterns/logs.txt")];
        let lines = SHARED.into_iter().chain([own]).flat_map(str::lines);
        let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
        let named = lines.filter_map(|line| line.split_once(' '));
        named.map(|(name, pattern)| (name, half(pattern, naming))).collect()
    }
    static LEGACY: LazyLock<Dictionary> =
        LazyLock::new(|| read(Naming::Legacy, include_str!("patterns/legacy.txt")));
    static ECS: LazyLock<Dictionary> = LazyLock::new(|| read(Naming::Ecs, include_str!("patterns/ecs.txt")));
    match naming {
        Naming::Legacy => &LEGACY,
        Naming::Ecs => &ECS,
    }
}

/// Of `%{SYNTAX:one|other}`, what one of the namings has.
fn half(pattern: &'static str, naming: Naming) -> Cow<'static, str> {
    if !pattern.contains("%{") {
        return Cow::Borrowed(pattern);
    }
    let mut out = String::with_capacity(pattern.len());
    let mut rest = pattern;
    while let Some((before, (inner, next))) =
        rest.split_once("%{").and_then(|(before, rest)| Some((before, rest.split_once('}')?)))
    {
        let (syntax, field) = match inner.split_once('|') {
            None => (inner, ""),
            Some((ecs, legacy)) => {
                let (syntax, ecs) = ecs.split_once(':').unwrap_or((ecs, ""));
                (syntax, if naming == Naming::Ecs { ecs } else { legacy })
            }
        };
        let colon = if field.is_empty() { "" } else { ":" };
        out.push_str(&format!("{before}%{{{syntax}{colon}{field}}}"));
        rest = next;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// What a captured text becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Int,
    Long,
    Float,
    Double,
    Boolean,
}

#[derive(Debug)]
struct Capture {
    /// The group of the expression that has it.
    group: usize,
    name: String,
    kind: Kind,
}

/// A text that was captured, under a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found<'a> {
    pub name: &'a str,
    pub text: &'a str,
    pub kind: Kind,
}

/// One or more patterns. The one that matches first in the text wins, and
/// if there are several, the first of them.
#[derive(Debug)]
pub struct Grok {
    expression: Expression,
    captures: Vec<Capture>,
    /// The groups around each pattern.
    patterns: Vec<usize>,
}

/// Patterns may be put together from this many characters at most.
const LONGEST: usize = 256 << 10;
/// Patterns that refer to each other. Cycles are found before.
const DEEP: usize = 100;
/// The name of the group around a pattern. No field can be called that.
const AROUND: &str = "\0";

impl Grok {
    /// Compiles patterns, which may use some of the caller's own.
    pub fn new(patterns: &[&str], own: &BTreeMap<String, String>, naming: Naming) -> Result<Grok, String> {
        let book = Book { own, known: dictionary(naming) };
        let mut fine = BTreeSet::new();
        for name in own.keys() {
            book.check(name, &mut Vec::new(), &mut fine)?;
        }
        let mut source = String::new();
        for (at, pattern) in patterns.iter().enumerate() {
            source.push_str(if at == 0 { "(?<" } else { "|(?<" });
            source.push_str(AROUND);
            source.push('>');
            book.expand(pattern, &mut source, 0)?;
            source.push(')');
        }
        let expression = Expression::new(&source, Flavour::Ruby)?;
        let (mut captures, mut around) = (Vec::new(), Vec::new());
        for (group, name) in expression.groups().iter().enumerate() {
            match name.as_deref() {
                None => {}
                Some(AROUND) => around.push(group),
                Some(name) => captures.push(capture(group, name)),
            }
        }
        Ok(Grok { expression, captures, patterns: around })
    }

    /// Bytes it takes at most.
    pub fn room(&self) -> usize {
        self.expression.room()
    }

    /// What is probably not meant as it is written.
    pub fn warnings(&self) -> &[String] {
        self.expression.warnings()
    }

    /// The names under which it captures something.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.captures.iter().map(|capture| capture.name.as_str())
    }

    pub fn is_match(&self, text: &str) -> Result<bool, TooManySteps> {
        self.expression.is_match(text)
    }

    /// Which pattern matches, and what it captures in the order of the
    /// pattern.
    pub fn extract<'a>(&'a self, text: &'a str) -> Result<Option<(usize, Vec<Found<'a>>)>, TooManySteps> {
        let Some(places) = self.expression.captures(text)? else { return Ok(None) };
        let found = self.captures.iter().filter_map(|capture| {
            let (from, to) = places[capture.group]?;
            Some(Found { name: &capture.name, text: &text[from..to], kind: capture.kind })
        });
        let pattern = self.patterns.iter().position(|group| places[*group].is_some());
        Ok(Some((pattern.unwrap_or(0), found.collect())))
    }
}

/// Reads `NAME:field:type`, or the name of a group that was written out.
fn capture(group: usize, name: &str) -> Capture {
    let mut parts = name.split(':');
    let first = parts.next().unwrap_or_default();
    let (field, kind) = (parts.next().unwrap_or(first), parts.next());
    let kind = match kind {
        Some("int") => Kind::Int,
        Some("long") => Kind::Long,
        Some("float") => Kind::Float,
        Some("double") => Kind::Double,
        Some("boolean") => Kind::Boolean,
        _ => Kind::Text,
    };
    Capture { group, name: field.to_string(), kind }
}

/// A reference in a pattern.
struct Reference<'a> {
    /// The pattern it is for.
    name: &'a str,
    /// The field, with a type if there is one.
    field: Option<&'a str>,
}

/// Cuts off everything up to the next `%{NAME}` or `%{NAME:field:type}`.
/// What is not quite like that is part of the expression.
fn next_reference(pattern: &str) -> Option<(&str, Reference<'_>, &str)> {
    let mut from = 0;
    while let Some(at) = pattern[from..].find("%{") {
        let begin = from + at;
        let inner = &pattern[begin + 2..];
        let Some(end) = inner.find('}') else { break };
        // None of those before the last one can be right, as names have no
        // braces.
        if let Some(last) = inner[..end].rfind("%{") {
            from = begin + 2 + last;
            continue;
        }
        from = begin + 2 + end;
        let (name, field) = match inner[..end].split_once(':') {
            Some((name, field)) => (name, Some(field)),
            None => (&inner[..end], None),
        };
        let named = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        let known = |c: char| c.is_ascii_alphanumeric() || "@[]_:.-".contains(c);
        if named && field.is_none_or(|field| !field.is_empty() && field.chars().all(known)) {
            return Some((&pattern[..begin], Reference { name, field }, &inner[end + 1..]));
        }
    }
    None
}

struct Book<'a> {
    own: &'a BTreeMap<String, String>,
    known: &'static Dictionary,
}

impl Book<'_> {
    fn find(&self, name: &str) -> Option<&str> {
        self.own.get(name).map(String::as_str).or_else(|| self.known.get(name).map(|pattern| &**pattern))
    }

    /// Fails if a pattern leads back to itself, or to one there is not.
    fn check<'b>(
        &'b self,
        name: &'b str,
        path: &mut Vec<&'b str>,
        fine: &mut BTreeSet<&'b str>,
    ) -> Result<(), String> {
        if fine.contains(name) {
            return Ok(());
        }
        if path.contains(&name) {
            path.push(name);
            let from = path.iter().position(|seen| *seen == name).unwrap_or(0);
            return Err(format!("circular reference detected: {}", path[from..].join("->")));
        }
        if path.len() > DEEP {
            return Err("patterns refer to each other too deeply".to_string());
        }
        let Some(mut rest) = self.find(name) else {
            let from = path.last().copied().unwrap_or_default();
            return Err(format!("pattern [{from}] is referencing a non-existent pattern [{name}]"));
        };
        path.push(name);
        while let Some((_, reference, next)) = next_reference(rest) {
            self.check(reference.name, path, fine)?;
            rest = next;
        }
        path.pop();
        fine.insert(name);
        Ok(())
    }

    fn expand(&self, pattern: &str, out: &mut String, depth: usize) -> Result<(), String> {
        if depth > DEEP {
            return Err("patterns refer to each other too deeply".to_string());
        }
        let mut rest = pattern;
        while let Some((before, reference, next)) = next_reference(rest) {
            out.push_str(before);
            let Reference { name, field } = reference;
            let Some(meaning) = self.find(name) else {
                return Err(format!("Unable to find pattern [{name}] in Grok's pattern dictionary"));
            };
            match field {
                Some(field) => out.push_str(&format!("(?<{name}:{field}>")),
                None => out.push_str("(?:"),
            }
            self.expand(meaning, out, depth + 1)?;
            out.push(')');
            if out.len() > LONGEST {
                return Err("the pattern is too long".to_string());
            }
            rest = next;
        }
        out.push_str(rest);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grok(patterns: &[&str], own: &[(&str, &str)]) -> Result<Grok, String> {
        let own = own.iter().map(|(name, pattern)| (name.to_string(), pattern.to_string())).collect();
        Grok::new(patterns, &own, Naming::Legacy)
    }

    fn show(pattern: &str, text: &str) -> String {
        let grok = grok(&[pattern], &[]).unwrap();
        let Some((_, found)) = grok.extract(text).unwrap() else { return "-".to_string() };
        found.iter().map(|found| format!("{}={}", found.name, found.text)).collect::<Vec<_>>().join(";")
    }

    #[test]
    fn all_names_can_be_used() {
        for naming in [Naming::Legacy, Naming::Ecs] {
            for name in dictionary(naming).keys() {
                let made = Grok::new(&[&format!("%{{{name}:x}}")], &BTreeMap::new(), naming);
                assert!(made.is_ok(), "{name}: {}", made.unwrap_err());
            }
        }
    }

    #[test]
    fn groups_are_counted_within_the_pattern() {
        for (pattern, text, expected) in [
            (r"^(a|b)\1$", "bb", ""),
            (r"^(a|b)\1$", "ba", "-"),
            (r"^(a)(b)\2\k<1>$", "abba", ""),
            (r"^%{WORD:w} (?:x)$", "q x", "w=q"),
            (r"^(?<x>o)\k<x>$", "oo", "x=o"),
            // Optional, not just as few as possible.
            (r"^b(?<x>a{2}?)$", "b", "x="),
            (r"^(?<x>a{1,2}?)", "aa", "x=a"),
            (r"^(?<x>\u0061)$", "u0061", "x=u0061"),
        ] {
            assert_eq!(show(pattern, text), expected, "{pattern}");
        }
    }

    #[test]
    fn what_is_wrong_is_told_in_the_words_of_ruby() {
        for (pattern, expected) in [
            ("(?<7up>.)", "invalid group name <7up>"),
            ("(?<open", "invalid group name <open>"),
            ("(?<>.)", "group name is empty"),
            ("[ab", "premature end of char-class"),
            ("[]", "empty char-class"),
            ("[[:no:]]", "invalid POSIX bracket type"),
            ("[9-0]", "empty range in char class"),
            ("ab)", "unmatched close parenthesis"),
            ("(ab", "end pattern with unmatched parenthesis"),
            ("+b", "target of repeat operator is not specified"),
            ("b{4,2}", "upper is smaller than lower in repeat range"),
            (r"\p{Nope}", "invalid character property name <Nope>"),
            (r"\k<no>", "undefined name <no> reference"),
            (r"(b)\2", "invalid backref number/name"),
            (r"%{WORD:w}(b)\1", "numbered backref/call is not allowed. (use name)"),
            (r"a\Kb", r"\K is not supported"),
            (r"(?<x>b)\g<x>", r"\g is not supported"),
        ] {
            assert_eq!(grok(&[pattern], &[]).unwrap_err(), expected, "{pattern}");
        }
    }

    #[test]
    fn patterns_that_look_wrong_are_warned_of() {
        let warnings = |pattern: &str| grok(&[pattern], &[]).unwrap().warnings().join("; ");
        assert_eq!(warnings(r"\w\-\_[\]\w]\Q\u"), "");
        assert_eq!(warnings(r"\y[\A]"), r"Unknown escape \y is ignored; Unknown escape \A is ignored");
        assert_eq!(warnings("b]"), "regular expression has ']' without escape");
        for naming in [Naming::Legacy, Naming::Ecs] {
            for name in dictionary(naming).keys() {
                let made = Grok::new(&[&format!("%{{{name}}}")], &BTreeMap::new(), naming).unwrap();
                assert!(made.warnings().is_empty(), "{name}: {:?}", made.warnings());
            }
        }
    }

    #[test]
    fn references_are_found_soon() {
        let many = "%{".repeat(500_000);
        let began = std::time::Instant::now();
        assert!(next_reference(&(many.clone() + "}")).is_none());
        let found = next_reference("%{a%{%{A:b} %{B}").unwrap();
        assert_eq!((found.0, found.1.name, found.1.field, found.2), ("%{a%{", "A", Some("b"), " %{B}"));
        assert_eq!(next_reference("%{a b}%{}%{B}").unwrap().0, "%{a b}%{}");
        assert!(grok(&[&(many + "}")], &[]).is_err());
        assert!(began.elapsed().as_secs() < 10);
    }

    #[test]
    fn captures_by_name() {
        assert_eq!(show("%{IP:ip} %{WORD:w}", "from 10.0.0.1 hey"), "ip=10.0.0.1;w=hey");
        assert_eq!(show("%{WORD:a} %{WORD:a}", "x y"), "a=x;a=y");
        assert_eq!(show("(?<a>[a-z]+) (?<b>\\d+)", "abc 55"), "a=abc;b=55");
        assert_eq!(show("^%{WORD:a}$", "x y"), "-");
        assert_eq!(show("%{NUMBER:a", "%{NUMBER:a"), "");
        for ip in ["::1", "fe80::1:2", "1:2:3:4:5:6:7:8", "::ffff:1.2.3.4", "255.0.0.9"] {
            assert_eq!(show("^%{IP:ip}$", ip), format!("ip={ip}"));
        }
    }

    #[test]
    fn the_leftmost_pattern_wins() {
        let both = grok(&["%{NUMBER:n:int}", "%{WORD:w}"], &[]).unwrap();
        let (which, found) = both.extract("one 2").unwrap().unwrap();
        assert_eq!((which, found[0].name), (1, "w"));
        let (which, found) = both.extract("2 one").unwrap().unwrap();
        assert_eq!((which, found[0].kind), (0, Kind::Int));
    }

    #[test]
    fn patterns_of_ones_own() {
        let own = grok(&["<%{NUMBER:a}>"], &[("NUMBER", "foo")]).unwrap();
        assert!(own.is_match("<foo>").unwrap());
        let why = |patterns: &[&str], own: &[(&str, &str)]| grok(patterns, own).unwrap_err();
        assert_eq!(why(&["%{NO:a}"], &[]), "Unable to find pattern [NO] in Grok's pattern dictionary");
        let cycle = [("A", "%{B}"), ("B", "x%{A}")];
        assert_eq!(why(&["x"], &cycle), "circular reference detected: A->B->A");
        assert_eq!(why(&["x"], &[("A", "%{C}")]), "pattern [A] is referencing a non-existent pattern [C]");
        // Each stands for two of the next.
        let names: Vec<String> = (0..40).map(|i| format!("P{i}")).collect();
        let twice: Vec<String> = (1..40).map(|i| format!("%{{P{i}}}%{{P{i}}}")).collect();
        let mut doubling: Vec<(&str, &str)> =
            names.iter().zip(&twice).map(|(name, pattern)| (name.as_str(), pattern.as_str())).collect();
        doubling.push(("P39", "x"));
        assert_eq!(why(&["%{P0}"], &doubling), "the pattern is too long");
    }

    #[test]
    fn messages_are_kept_to_their_end() {
        for text in
            ["web", "web by ann(uid=0)", "web(uid=33) by ann(uid=0)", "web, twice", "EX\\web by (uid=0)"]
        {
            let message = format!("pam_unix(sudo:session): session opened for user {text}");
            let line = format!("Feb 11 23:17:45 gw-2 sudo[901]: {message}");
            for naming in [Naming::Legacy, Naming::Ecs] {
                let grok = Grok::new(&["%{SYSLOGPAMSESSION}"], &BTreeMap::new(), naming).unwrap();
                let (_, found) = grok.extract(&line).unwrap().unwrap();
                let kept = found.iter().find(|found| found.name == "message").unwrap();
                assert_eq!(kept.text, message);
            }
        }
    }

    #[test]
    fn a_line_of_a_web_server() {
        let line =
            r#"192.0.2.7 - ann [05/Feb/2024:08:09:10 +0100] "PUT /b?c=1 HTTP/1.1" 201 77 "-" "tool 1""#;
        assert_eq!(
            show("%{COMBINEDAPACHELOG}", line),
            "clientip=192.0.2.7;ident=-;auth=ann;timestamp=05/Feb/2024:08:09:10 +0100;verb=PUT;request=/b?c=1;\
             httpversion=1.1;response=201;bytes=77;referrer=\"-\";agent=\"tool 1\""
        );
    }
}
