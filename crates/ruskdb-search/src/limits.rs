//! Bounds on what a single query may cost to understand, before any data is
//! read. Without them a request of a few hundred bytes can end the process:
//! a query string nested deeper than the stack. Patterns are bounded where
//! they are compiled.

use ruskdb_common::{Error, Result};
use serde_json::Value;
use tantivy::query_grammar::{Occur, UserInputAst, UserInputLeaf, parse_query};

/// Groups within groups in a query string.
const MAX_GROUP_DEPTH: usize = 64;
/// Groups in a query string, nested or not. Elasticsearch stops at as many
/// clauses. Parsing groups inside each other takes quadratic time.
const MAX_GROUPS: usize = 1024;
/// Enough stack to parse `MAX_GROUPS` groups inside each other.
const PARSER_STACK_BYTES: usize = 32 << 20;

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
        return parse(text).map(settled);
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
                if depth(&parsed) > MAX_GROUP_DEPTH { Err(too_deep()) } else { Ok(settled(parsed)) }
            })
            .map_err(Error::internal)?
            .join()
            .map_err(|_| Error::internal("query_string parser failed"))?
    })
}

/// Leaves out of a clause what its parts leave out, as `a AND NOT b` is meant:
/// tantivy asks for a match of `NOT b` alone, and that has none. Where nothing
/// else is asked for, it is left out of everything.
fn settled(ast: UserInputAst) -> UserInputAst {
    out_of_all(merged(ast))
}

fn out_of_all(ast: UserInputAst) -> UserInputAst {
    let left_out = |(occur, _): &(Option<Occur>, UserInputAst)| *occur == Some(Occur::MustNot);
    match ast {
        UserInputAst::Clause(mut clauses) if !clauses.is_empty() && clauses.iter().all(left_out) => {
            let all = UserInputAst::Leaf(Box::new(UserInputLeaf::All));
            clauses.push((Some(Occur::Must), UserInputAst::Boost(Box::new(all), 0.0.into())));
            UserInputAst::Clause(clauses)
        }
        other => other,
    }
}

fn merged(ast: UserInputAst) -> UserInputAst {
    let clauses = match ast {
        UserInputAst::Clause(clauses) => clauses,
        UserInputAst::Boost(ast, by) => return UserInputAst::Boost(Box::new(settled(*ast)), by),
        UserInputAst::Leaf(leaf) => return UserInputAst::Leaf(Box::new(having(*leaf))),
    };
    let part = |(occur, ast): (Option<Occur>, UserInputAst)| match merged(ast) {
        UserInputAst::Clause(mut inner)
            if occur != Some(Occur::MustNot) && inner.len() == 1 && inner[0].0 == Some(Occur::MustNot) =>
        {
            inner.remove(0)
        }
        ast => (occur, out_of_all(ast)),
    };
    UserInputAst::Clause(clauses.into_iter().map(part).collect())
}

/// Elasticsearch has two ways to ask for all that have a field. The parser
/// knows `field:*`, and takes the field for a word in `_exists_:field`.
fn having(leaf: UserInputLeaf) -> UserInputLeaf {
    match leaf {
        UserInputLeaf::Literal(name) if name.field_name.as_deref() == Some("_exists_") => {
            UserInputLeaf::Exists { field: name.phrase }
        }
        other => other,
    }
}

fn depth(ast: &UserInputAst) -> usize {
    match ast {
        UserInputAst::Clause(clauses) => 1 + clauses.iter().map(|(_, ast)| depth(ast)).max().unwrap_or(0),
        UserInputAst::Boost(ast, _) => 1 + depth(ast),
        UserInputAst::Leaf(_) => 1,
    }
}

/// The fields whose values a query string compares with something, or if
/// `any`, also those that only have to be there.
pub(crate) fn fields_named<'a>(ast: &'a UserInputAst, any: bool, out: &mut Vec<&'a str>) {
    match ast {
        UserInputAst::Clause(clauses) => clauses.iter().for_each(|(_, ast)| fields_named(ast, any, out)),
        UserInputAst::Boost(ast, _) => fields_named(ast, any, out),
        UserInputAst::Leaf(leaf) => match &**leaf {
            UserInputLeaf::Literal(literal) => out.extend(literal.field_name.as_deref()),
            UserInputLeaf::Range { field, .. }
            | UserInputLeaf::Set { field, .. }
            | UserInputLeaf::Regex { field, .. } => out.extend(field.as_deref()),
            UserInputLeaf::Exists { field } if any => out.push(field),
            UserInputLeaf::All | UserInputLeaf::Exists { .. } => {}
        },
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
                || key.contains("script")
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
