//! Fields that have the same value in every document of an index. A clause
//! about one of them finds all documents or none.

use ruskdb_common::{Kind, MODE_FIELD, glob};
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
    /// A field that every index has, with all it goes by. There are no words
    /// in it, so only patterns can be held against it.
    Known(Vec<&'a str>),
    /// One of the mapping. It has no value until a document tells it.
    Mapped(Option<&'a str>),
}

impl Constant<'_> {
    pub fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    pub fn is_there(&self) -> bool {
        !self.values().is_empty()
    }

    fn values(&self) -> &[&str] {
        match self {
            Self::Known(values) => values,
            Self::Mapped(value) => value.as_slice(),
        }
    }

    /// All documents if a value passes the `test`, each as good as the other.
    pub fn that(&self, mut test: impl FnMut(&str) -> bool) -> Box<dyn Query> {
        match self.values().iter().any(|value| test(value)) {
            true => ConstantQuery::boxed(Box::new(AllQuery), 1.0),
            false => Box::new(EmptyQuery),
        }
    }

    /// The same if a value is like `pattern`, in which `*` stands for
    /// anything whatever the clause.
    pub fn like(&self, pattern: &str, any_case: bool) -> Box<dyn Query> {
        match any_case {
            true => {
                let pattern = pattern.to_ascii_lowercase();
                self.that(|value| glob(&pattern, &value.to_ascii_lowercase()))
            }
            false => self.that(|value| glob(pattern, value)),
        }
    }
}

impl QueryBuilder {
    fn index_name(&self) -> &str {
        &self.fields.index
    }

    /// Whether a field is one of these.
    pub(super) fn is_constant(&self, name: &str) -> bool {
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
        match self.index.kind_of_constant(name)? {
            INDEX_FIELD => {
                let others = self.occasion.other_names.iter().map(String::as_str);
                Some(Constant::Known(others.chain([self.index.index_name()]).collect()))
            }
            _ => Some(Constant::Known(vec![mapper.mode().name()])),
        }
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
