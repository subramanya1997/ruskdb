//! Bounds on what a single query may cost to understand, before any data is
//! read. Without them a request of a few hundred bytes can hold a core for a
//! minute (a regular expression with nested counts) or end the process (a
//! query string nested deeper than the stack).

use std::cell::Cell;

use regex_syntax::hir::{Class, Hir, HirKind};
use regex_syntax::utf8::Utf8Sequences;
use ruskdb_common::{Error, Result};
use serde_json::Value;
use tantivy::query_grammar::{UserInputAst, parse_query};

/// Longest regular expression, as in Elasticsearch.
const MAX_REGEXP_CHARS: usize = 1000;

/// Size of all patterns of a query once their repetitions are written out,
/// in instructions. At this size building the state machine takes about a
/// second; `\w+`, whose class spans all of Unicode, comes to 10,760.
const MAX_PATTERN_SIZE: u64 = 12_000;

/// Groups within groups in a query string.
const MAX_GROUP_DEPTH: usize = 64;
/// Groups in a query string, nested or not. Elasticsearch stops at as many
/// clauses. Parsing groups inside each other takes quadratic time.
const MAX_GROUPS: usize = 1024;
/// Enough stack to parse `MAX_GROUPS` groups inside each other.
const PARSER_STACK_BYTES: usize = 32 << 20;

/// What the patterns of one query may still cost.
pub(crate) struct Budget {
    patterns: Cell<u64>,
}

impl Budget {
    pub fn new() -> Self {
        Self { patterns: Cell::new(MAX_PATTERN_SIZE) }
    }

    /// Accounts for a regular expression, written by the user or made from
    /// a wildcard.
    pub fn spend_on(&self, pattern: &str) -> Result<()> {
        // What does not parse is reported by whoever compiles it.
        let Ok(parsed) = regex_syntax::Parser::new().parse(pattern) else { return Ok(()) };
        match self.patterns.get().checked_sub(size(&parsed)) {
            Some(left) => {
                self.patterns.set(left);
                Ok(())
            }
            None => Err(Error::invalid(format!(
                "pattern too complex: with repetitions written out, the patterns of a query may take up \
                 to {MAX_PATTERN_SIZE} steps; use smaller counts, or classes such as [0-9] for \\d"
            ))),
        }
    }
}

pub(crate) fn check_regexp_length(pattern: &str) -> Result<()> {
    match pattern.chars().count() {
        0..=MAX_REGEXP_CHARS => Ok(()),
        length => Err(Error::invalid(format!(
            "[regexp] of {length} characters exceeds the maximum of {MAX_REGEXP_CHARS}"
        ))),
    }
}

/// Instructions the compiler makes of an expression.
fn size(hir: &Hir) -> u64 {
    let sum = |parts: &[Hir], extra: u64| {
        parts.iter().fold(0u64, |sum, part| sum.saturating_add(size(part)).saturating_add(extra))
    };
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => 1,
        HirKind::Literal(literal) => literal.0.len() as u64,
        HirKind::Class(Class::Unicode(class)) => {
            let sequences = |r: &regex_syntax::hir::ClassUnicodeRange| Utf8Sequences::new(r.start(), r.end());
            class.ranges().iter().flat_map(sequences).map(|s| s.len() as u64 + 2).sum()
        }
        HirKind::Class(Class::Bytes(class)) => class.ranges().len() as u64,
        HirKind::Capture(capture) => size(&capture.sub),
        HirKind::Concat(parts) => sum(parts, 0),
        HirKind::Alternation(parts) => sum(parts, 2),
        HirKind::Repetition(repetition) => {
            let times = repetition.max.unwrap_or(repetition.min.saturating_add(1)).max(1);
            size(&repetition.sub).saturating_add(2).saturating_mul(u64::from(times))
        }
    }
}

/// Parses a query string whose nesting is within bounds. What comes back can
/// safely be walked recursively.
pub(crate) fn parse_query_string(text: &str) -> Result<UserInputAst> {
    let parse = |text: &str| {
        parse_query(text).map_err(|_| {
            Error::invalid(format!("failed to parse query_string [{}]: syntax error", shown(text)))
        })
    };
    let too_deep =
        || Error::invalid(format!("[query_string] is nested more than {MAX_GROUP_DEPTH} levels deep"));
    // Everything that makes the parser recurse. An upper bound of the depth:
    // some may stand side by side, or be quoted.
    let groups = text.matches('(').count() + text.matches("NOT").count();
    if groups <= MAX_GROUP_DEPTH {
        return parse(text);
    }
    if groups > MAX_GROUPS {
        return Err(Error::invalid(format!("[query_string] has more than {MAX_GROUPS} groups")));
    }
    // Finding out takes parsing it, with room for the worst.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("ruskdb-parse".into())
            .stack_size(PARSER_STACK_BYTES)
            .spawn_scoped(scope, || {
                let parsed = parse(text)?;
                if depth(&parsed) > MAX_GROUP_DEPTH { Err(too_deep()) } else { Ok(parsed) }
            })
            .map_err(Error::internal)?
            .join()
            .map_err(|_| Error::internal("query_string parser failed"))?
    })
}

fn depth(ast: &UserInputAst) -> usize {
    match ast {
        UserInputAst::Clause(clauses) => 1 + clauses.iter().map(|(_, ast)| depth(ast)).max().unwrap_or(0),
        UserInputAst::Boost(ast, _) => 1 + depth(ast),
        UserInputAst::Leaf(_) => 1,
    }
}

/// The start of a text, for an error message.
fn shown(text: &str) -> String {
    const SHOWN: usize = 200;
    match text.char_indices().nth(SHOWN) {
        None => text.to_string(),
        Some((end, _)) => format!("{}...", &text[..end]),
    }
}

/// Whether building the query may take long enough to hold up other
/// requests if done between them.
pub(crate) fn takes_a_while(dsl: &Value) -> bool {
    const LONG_TEXT: usize = 10_000;
    match dsl {
        Value::Object(object) => object.iter().any(|(key, value)| {
            matches!(key.as_str(), "regexp" | "wildcard" | "prefix" | "query_string" | "simple_query_string")
                || takes_a_while(value)
        }),
        Value::Array(items) => items.iter().any(takes_a_while),
        Value::String(text) => text.len() > LONG_TEXT,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn ordinary_patterns_are_within_budget() {
        for pattern in [
            ".*",
            "[a-z]+[0-9]{2,8}",
            r"\w+",
            r"\d{3}-\d{4}",
            ".*foo.*bar.*",
            "(red|green|blue)-[0-9]+",
            "x{1,1000}",
            &"word|".repeat(150),
        ] {
            assert!(Budget::new().spend_on(pattern).is_ok(), "{pattern}");
        }
    }

    #[test]
    fn repetitions_multiply() {
        for pattern in
            ["((a{1,50}){1,50}){1,50}", "(a?){100000}", r"\w{1,20}", "((((a{99}){99}){99}){99}){99}"]
        {
            let error = Budget::new().spend_on(pattern).unwrap_err();
            assert!(error.to_string().contains("too complex"), "{pattern}: {error}");
        }
        // The budget is for the query, not for each pattern.
        let budget = Budget::new();
        budget.spend_on("a{1,2500}").unwrap();
        assert!(budget.spend_on("a{1,2500}").is_err());
    }

    /// Compiling follows every optional step to the next, one stack frame
    /// each. The longest chain within budget must fit the 2 MB stack of a
    /// thread. Tried at an eighth of the size of both, as time grows with
    /// the square.
    #[test]
    fn whatever_the_budget_allows_fits_the_stack() {
        assert!(Budget::new().spend_on("(a?){2399}b").is_ok());
        assert!(Budget::new().spend_on("(a?){2400}b").is_err());
        let compile = || {
            let field = tantivy::schema::Field::from_field_id(0);
            tantivy::query::RegexQuery::from_pattern("(a?){300}b", field).unwrap();
        };
        std::thread::Builder::new().stack_size((2 << 20) / 8).spawn(compile).unwrap().join().unwrap();
    }

    #[test]
    fn deep_query_strings_are_refused_and_wide_ones_are_not() {
        let nested = |n: usize| format!("{}a{}", "(b ".repeat(n), ")".repeat(n));
        assert!(parse_query_string(&nested(40)).is_ok());
        assert!(parse_query_string(&nested(300)).unwrap_err().to_string().contains("nested more than"));
        for deep in [
            nested(1000),
            format!("{}a{}", "(b OR ".repeat(1000), ")".repeat(1000)),
            format!("{}a", "NOT ".repeat(1000)),
            format!("{}a{}", "+(b -(".repeat(500), ")".repeat(1000)),
            format!("{}a{}", "f:(b ".repeat(1000), ")".repeat(1000)),
            // Closed only as far as a careless count can tell.
            r#"(b ")" "#.repeat(1000),
        ] {
            assert!(parse_query_string(&deep).is_err(), "{}", shown(&deep));
        }
        assert!(parse_query_string(&"(".repeat(200_000)).is_err());
        let wide = vec![r#"(title:"a (b" AND NOT c)"#; 300].join(" OR ");
        assert!(parse_query_string(&wide).is_ok());
    }

    /// The parser tries alternatives; none may double the work per level.
    #[test]
    fn parsing_time_does_not_explode_with_depth() {
        let started = Instant::now();
        for open in ["(", "(a ", "(a AND ", "+(", "-(a ", "f:(", "f:(a ", "NOT (", "(a)^2 (", "(\"a\" "] {
            for close in ["", ")", ")^2", ") "] {
                let _ = parse_query_string(&format!("{}a{}", open.repeat(60), close.repeat(60)));
                let _ = parse_query_string(&format!("{}a{}", open.repeat(60), close.repeat(30)));
            }
        }
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn heavy_clauses_are_found_wherever_they_are() {
        assert!(!takes_a_while(&json!({ "bool": { "must": [{ "match": { "a": "b" } }] } })));
        assert!(takes_a_while(&json!({ "bool": { "must": [{ "regexp": { "a": "b" } }] } })));
        assert!(takes_a_while(&json!({ "match": { "a": "b ".repeat(10_000) } })));
    }
}
