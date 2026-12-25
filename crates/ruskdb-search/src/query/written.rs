//! Query strings that name runtime fields, of which tantivy's parser knows
//! nothing.

use ruskdb_common::Result;
use serde_json::{Map, Value};
use tantivy::query::{
    AllQuery, BooleanQuery, DisjunctionMaxQuery, EmptyQuery, Occur, Query, QueryParser, QueryParserError,
};
use tantivy::query_grammar::{Delimiter, UserInputAst, UserInputBound, UserInputLeaf, UserInputLiteral};

use super::Building;
use super::options::{Options, unfit};
use super::pattern::{Rewrite, boosted};
use super::regexp::Flags;

/// The field a part of a query string is about.
fn field_of(leaf: &UserInputLeaf) -> Option<&str> {
    match leaf {
        UserInputLeaf::Literal(literal) => literal.field_name.as_deref(),
        UserInputLeaf::Range { field, .. }
        | UserInputLeaf::Set { field, .. }
        | UserInputLeaf::Regex { field, .. } => field.as_deref(),
        UserInputLeaf::Exists { field } => Some(field),
        UserInputLeaf::All => None,
    }
}

/// What holds for the parts of a query string that do not say more.
pub(super) struct Unsaid<'a> {
    /// Knows everything about the fields that are stored, also which of them
    /// are searched by default.
    pub parser: &'a QueryParser,
    pub occur: Occur,
    /// The runtime fields searched by default.
    pub computed: Vec<&'a str>,
    /// Whether the default fields that a value does not suit are passed over.
    pub is_lenient: bool,
}

impl Building<'_> {
    pub(super) fn names_computed(&self, ast: &UserInputAst) -> bool {
        match ast {
            UserInputAst::Clause(clauses) => clauses.iter().any(|(_, ast)| self.names_computed(ast)),
            UserInputAst::Boost(ast, _) => self.names_computed(ast),
            UserInputAst::Leaf(leaf) => field_of(leaf).is_some_and(|name| self.computed(name).is_some()),
        }
    }

    /// The query for what was written. Whatever is about stored fields is
    /// left to the parser.
    pub(super) fn written(&self, ast: UserInputAst, unsaid: &Unsaid<'_>) -> Result<Box<dyn Query>> {
        match ast {
            UserInputAst::Clause(clauses) => self.deeper(|| {
                let clause = |(own, ast): (Option<Occur>, _)| {
                    Ok((own.unwrap_or(unsaid.occur), self.written(ast, unsaid)?))
                };
                let mut each = clauses.into_iter().map(clause).collect::<Result<Vec<_>>>()?;
                if each.iter().all(|(occur, _)| *occur == Occur::MustNot) {
                    each.push((Occur::Must, Box::new(AllQuery)));
                }
                let query: Box<dyn Query> = Box::new(BooleanQuery::new(each));
                Ok(query)
            }),
            UserInputAst::Boost(ast, boost) => {
                Ok(boosted(self.written(*ast, unsaid)?, boost.into_inner() as f32))
            }
            UserInputAst::Leaf(leaf) => match field_of(&leaf) {
                Some(name) if self.computed(name).is_some() => {
                    let name = name.to_string();
                    self.written_leaf(&name, *leaf)
                }
                Some(_) => Ok(self.stored_leaf(*leaf, unsaid)?.unwrap_or_else(|| Box::new(EmptyQuery))),
                None => self.anywhere(*leaf, unsaid),
            },
        }
    }

    /// Looks in all the default fields. The best one of them counts.
    fn anywhere(&self, leaf: UserInputLeaf, unsaid: &Unsaid<'_>) -> Result<Box<dyn Query>> {
        let everything = matches!(leaf, UserInputLeaf::All);
        let mut each: Vec<_> = self.stored_leaf(leaf.clone(), unsaid)?.into_iter().collect();
        for name in unsaid.computed.iter().filter(|_| !everything) {
            match self.written_leaf(name, leaf.clone()) {
                Err(_) if unsaid.is_lenient => {}
                query => each.push(query?),
            }
        }
        Ok(match each.len() {
            0 => Box::new(EmptyQuery),
            1 => each.remove(0),
            _ => Box::new(DisjunctionMaxQuery::new(each)),
        })
    }

    /// Nothing if it names no field and none is searched by default.
    fn stored_leaf(&self, leaf: UserInputLeaf, unsaid: &Unsaid<'_>) -> Result<Option<Box<dyn Query>>> {
        let leaf = UserInputAst::Leaf(Box::new(leaf));
        match unsaid.parser.build_query_from_user_input_ast(leaf) {
            Ok(query) => Ok(Some(query)),
            Err(QueryParserError::NoDefaultFieldDeclared) => Ok(None),
            Err(why) => Err(unfit(format!("Failed to parse query: {why}"))),
        }
    }

    fn written_leaf(&self, name: &str, leaf: UserInputLeaf) -> Result<Box<dyn Query>> {
        match leaf {
            UserInputLeaf::Literal(UserInputLiteral { phrase, delimiter, prefix, .. }) => {
                if prefix {
                    return self.starting(name, phrase, false, Rewrite::Constant);
                }
                if delimiter == Delimiter::None && phrase.contains(['*', '?']) {
                    return self.like(name, phrase, false, Rewrite::Constant);
                }
                self.exact(name, &phrase.into())
            }
            UserInputLeaf::Set { elements, .. } => {
                let values: Vec<Value> = elements.into_iter().map(Value::String).collect();
                self.any_of(name, &values)
            }
            UserInputLeaf::Regex { pattern, .. } => {
                let states = super::automaton::DEFAULT_STATES;
                self.regular(name, &pattern, Flags::ALL, false, states, Rewrite::Constant)
            }
            UserInputLeaf::Range { lower, upper, .. } => {
                let mut ends = Map::new();
                for (bound, [with, without]) in [(lower, ["gte", "gt"]), (upper, ["lte", "lt"])] {
                    let (end, value) = match bound {
                        UserInputBound::Inclusive(value) => (with, value),
                        UserInputBound::Exclusive(value) => (without, value),
                        UserInputBound::Unbounded => continue,
                    };
                    ends.insert(end.into(), value.into());
                }
                self.range_of(name, &Options::of("range", &ends))
            }
            UserInputLeaf::Exists { .. } | UserInputLeaf::All => self.exists(name),
        }
    }
}
