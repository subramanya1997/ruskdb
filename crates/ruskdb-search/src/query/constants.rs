//! Fields that have the same value in every document of an index. A clause
//! about one of them finds all documents or none.

use ruskdb_common::{Kind, MODE_FIELD, Result, glob};
use ruskdb_metastore::names::{may_match, single_name};
use ruskdb_split::ConstantField;
use serde_json::Value;
use tantivy::query::{AllQuery, EmptyQuery, Query};

use super::constant::ConstantQuery;
use super::wrapper::is_inside;
use super::{Building, QueryBuilder};

pub(crate) const INDEX_FIELD: &str = "_index";

/// Whether a query is about the name of the index, which may have others.
/// Says yes too often rather than not often enough.
pub(crate) fn asks_index_name(dsl: &Value) -> bool {
    let says = |text: &Value| text.as_str().is_some_and(|text| text.contains(INDEX_FIELD));
    match dsl {
        Value::Object(object) => object.iter().any(|(key, value)| match key.as_str() {
            INDEX_FIELD => true,
            "query" | "default_field" if value.is_string() => says(value),
            "fields" => says(value) || value.as_array().is_some_and(|names| names.iter().any(says)),
            _ => is_inside(key, value, asks_index_name) || asks_index_name(value),
        }),
        Value::Array(items) => items.iter().any(asks_index_name),
        _ => false,
    }
}

/// What a field has in every document.
pub(super) enum Constant<'a> {
    /// All the names of the index, and whether patterns pass over them. What
    /// is looked for may be anything that stands for an index in a request.
    Index { names: Vec<(&'a str, bool)>, now: u64 },
    /// Another that every index has. There are no words in it, so only
    /// patterns can be held against it.
    Known(&'a str),
    /// One of the mapping. It has no value until a document tells it.
    Mapped(Option<&'a str>),
}

impl Constant<'_> {
    pub fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    pub fn is_there(&self) -> bool {
        !matches!(self, Self::Mapped(None))
    }

    /// All documents if a value passes the `test`, each as good as the other.
    pub fn that(&self, mut test: impl FnMut(&str) -> bool) -> Box<dyn Query> {
        all_if(match self {
            Self::Index { names, .. } => names.iter().any(|(name, _)| test(name)),
            Self::Known(value) => test(value),
            Self::Mapped(value) => value.is_some_and(test),
        })
    }

    /// Whether a value is like `pattern`, in which `*` stands for anything
    /// whatever the clause.
    pub fn is_like(&self, pattern: &str, any_case: bool) -> Result<bool> {
        let lower = any_case.then(|| pattern.to_ascii_lowercase());
        let pattern = lower.as_deref().unwrap_or(pattern);
        let (names, now) = match self {
            // Those that every index has are in lower case.
            Self::Index { names, now } => (names, *now),
            Self::Known(value) => return Ok(glob(pattern, value)),
            Self::Mapped(value) => {
                return Ok(value.is_some_and(|value| match any_case {
                    true => glob(pattern, &value.to_ascii_lowercase()),
                    false => glob(pattern, value),
                }));
            }
        };
        let pattern = single_name(pattern, now)?;
        let is_exact = !pattern.contains('*');
        Ok(pattern == "*"
            || names.iter().any(|(name, is_hidden)| {
                glob(&pattern, name) && (is_exact || may_match(&pattern, name, *is_hidden))
            }))
    }

    pub fn like(&self, pattern: &str, any_case: bool) -> Result<Box<dyn Query>> {
        self.is_like(pattern, any_case).map(all_if)
    }

    pub fn starting(&self, text: &str, any_case: bool) -> Result<Box<dyn Query>> {
        self.like(&format!("{text}*"), any_case)
    }
}

/// All documents, or none.
pub(super) fn all_if(all: bool) -> Box<dyn Query> {
    if all { ConstantQuery::boxed(Box::new(AllQuery), 1.0) } else { Box::new(EmptyQuery) }
}

impl QueryBuilder {
    fn index_name(&self) -> &str {
        &self.fields.index
    }

    /// Whether a field is one of these.
    pub(crate) fn is_constant(&self, name: &str) -> bool {
        self.kind_of_constant(name).is_some()
    }

    /// The type of one of these.
    pub(super) fn kind_of_constant(&self, name: &str) -> Option<&'static str> {
        if self.mapper.constant(name).is_some() {
            return Some(Kind::ConstantKeyword.name());
        }
        [INDEX_FIELD, MODE_FIELD].into_iter().find(|known| *known == name)
    }
}

impl Building<'_> {
    pub(super) fn constant(&self, name: &str) -> Option<Constant<'_>> {
        let mapper = &self.index.mapper;
        if let Some(field) = mapper.constant(name) {
            return Some(Constant::Mapped(ConstantField::value(field)));
        }
        Some(match self.index.kind_of_constant(name)? {
            INDEX_FIELD => {
                let others = self.occasion.other_names.iter();
                let others = others.map(|(name, is_hidden)| (name.as_str(), *is_hidden));
                let own = (self.index.index_name(), self.index.settings.is_hidden);
                let now = u64::try_from(self.now / 1_000_000).unwrap_or(0);
                Constant::Index { names: others.chain([own]).collect(), now }
            }
            _ => Constant::Known(mapper.mode().name()),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn knows_when_the_name_of_the_index_matters() {
        for asks in [
            json!({ "bool": { "filter": [{ "term": { "_index": "a" } }] } }),
            json!({ "query_string": { "query": "_index:a OR b" } }),
            json!({ "multi_match": { "query": "a", "fields": ["t", "_index^2"] } }),
            json!({ "simple_query_string": { "query": "a", "fields": "_index" } }),
        ] {
            assert!(asks_index_name(&asks), "{asks}");
        }
        for not in
            [json!({ "terms": { "k": ["_index"] } }), json!({ "match": { "t": { "query": "index" } } })]
        {
            assert!(!asks_index_name(&not), "{not}");
        }
    }
}
