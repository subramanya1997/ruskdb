//! The features of the documents of a page, and what they suggest.

use std::collections::BTreeMap;

use ruskdb_common::{Kind, Problem, Result};
use ruskdb_split::FeatureField;
use ruskdb_split::features::{kept_weight, read_weight};
use serde_json::{Map, Value};

use super::document::Part;
use crate::request::FieldAsked;
use crate::response::single;
use crate::service::QueryContext;

/// The error for whoever wants the values of such a field in columns.
pub(crate) fn no_column(name: &str, kind: Kind) -> String {
    match kind {
        Kind::Lookup | Kind::Completion => {
            format!("Fielddata is not supported on field [{name}] of type [{}]", kind.name())
        }
        kind => format!("[{}] fields do not support sorting, scripting or aggregating", kind.name()),
    }
}

/// Which of the fields that hold features or suggestions to return, and by
/// what names.
#[derive(Debug, Default)]
pub(super) struct FeaturePlan {
    features: BTreeMap<String, FeatureField>,
    /// The same for suggestions, with where these are in the source.
    suggestions: BTreeMap<String, String>,
}

impl FeaturePlan {
    pub fn resolve(asked: &[FieldAsked], ctx: &QueryContext) -> Result<Self> {
        let mut plan = Self::default();
        for asked in asked {
            let no_formats = |of: String| {
                let why = format!("Field {of} doesn't support formats.");
                let whole = format!("error fetching [{}]: {why}", asked.name);
                let cause = Problem::bad("illegal_argument_exception", why);
                Problem::bad("illegal_argument_exception", whole).because(cause)
            };
            for (name, field) in ctx.builder.mapper().features_called(&asked.name) {
                if asked.format.is_some() {
                    let of_type = match field.options.kind {
                        Kind::RankFeature => " of type [rank_feature]",
                        _ => "",
                    };
                    return Err(no_formats(format!("[{}]{of_type}", field.name)).into());
                }
                plan.features.entry(name.to_string()).or_insert_with(|| field.clone());
            }
            for (name, field) in ctx.builder.mapper().completions_called(&asked.name) {
                if asked.format.is_some() {
                    return Err(no_formats(format!("[{}] of type [completion]", field.name)).into());
                }
                plan.suggestions.insert(name.to_string(), field.source.clone());
            }
        }
        Ok(plan)
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty() && self.suggestions.is_empty()
    }

    pub fn read(&self, part: Part<'_>, ctx: &QueryContext, found: &mut Map<String, Value>) {
        let values = |source: &str| -> Vec<&Value> {
            let sources = std::iter::once(source).chain(ctx.copied_to(source));
            sources.flat_map(|source| part.values(source)).collect()
        };
        for (name, source) in &self.suggestions {
            let given = values(source).into_iter().filter(|value| !value.is_null());
            let given: Vec<Value> = given.cloned().collect();
            if !given.is_empty() {
                found.insert(name.clone(), given.into());
            }
        }
        for (name, field) in &self.features {
            let mut given = match field.options.kind {
                Kind::SparseVector => part.apart(&field.name),
                _ => Vec::new(),
            };
            if given.is_empty() {
                given = values(&field.source);
            }
            let values = shown(field, given);
            if !values.is_empty() {
                found.insert(name.clone(), values.into());
            }
        }
    }
}

fn shown(field: &FeatureField, given: Vec<&Value>) -> Vec<Value> {
    match field.options.kind {
        Kind::RankFeature => {
            let number = |value: &Value| match value {
                Value::Null => field.options.null_value,
                value => read_weight(value).ok(),
            };
            given.into_iter().filter_map(number).map(single).collect()
        }
        Kind::SparseVector => as_kept(&given).into_iter().collect(),
        _ => given.into_iter().cloned().collect(),
    }
}

/// A sparse vector the way the index has it: one object, whose weights have
/// lost what there is no room for.
pub(super) fn as_kept(given: &[&Value]) -> Option<Value> {
    let mut objects = given.iter().filter_map(|value| value.as_object()).peekable();
    objects.peek()?;
    let mut all: Map<String, Value> = Map::new();
    for (token, weight) in objects.flatten() {
        let Some(weight) = read_weight(weight).ok().map(kept_weight) else { continue };
        let known = all.get(token).and_then(Value::as_f64);
        if known.is_none_or(|known| known < f64::from(weight)) {
            all.insert(token.clone(), single(weight));
        }
    }
    Some(all.into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_sparse_vector_is_shown_with_the_best_of_its_weights() {
        let (one, two) = (json!({ "a": 1.3, "b": 2 }), json!({ "a": "3", "b": 1, "c": null }));
        assert_eq!(as_kept(&[&one]), Some(json!({ "a": single(1.296875), "b": 2.0 })));
        assert_eq!(as_kept(&[&one, &two]), Some(json!({ "a": 3.0, "b": 2.0 })));
        assert_eq!(as_kept(&[&json!({})]), Some(json!({})));
        assert_eq!(as_kept(&[]), None);
    }
}
