//! The features of the documents of a page.

use ruskdb_common::{Kind, Result, glob};
use ruskdb_split::FeatureField;
use ruskdb_split::features::{kept_weight, read_weight};
use serde_json::{Map, Value};

use super::document::Held;
use crate::query::illegal;
use crate::request::FieldAsked;
use crate::response::single;
use crate::service::QueryContext;

/// The error for whoever wants the values of such a field in columns.
pub(crate) fn no_column(kind: Kind) -> String {
    format!("[{}] fields do not support sorting, scripting or aggregating", kind.name())
}

/// Which of the fields that hold features to return.
#[derive(Debug, Default)]
pub(super) struct FeaturePlan(Vec<FeatureField>);

impl FeaturePlan {
    pub fn resolve(asked: &[FieldAsked], ctx: &QueryContext) -> Result<Self> {
        let mut plan: Vec<FeatureField> = Vec::new();
        for asked in asked {
            let fields = ctx.builder.mapper().feature_fields().iter();
            for field in fields.filter(|field| glob(&asked.name, &field.name)) {
                if asked.format.is_some() {
                    let kind = field.options.kind.name();
                    return Err(illegal(format!(
                        "error fetching [{}]: Field [{}] of type [{kind}] doesn't support formats.",
                        asked.name, field.name
                    )));
                }
                if !plan.iter().any(|known| known.name == field.name) {
                    plan.push(field.clone());
                }
            }
        }
        Ok(Self(plan))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn read(&self, held: &Held<'_>, ctx: &QueryContext, found: &mut Map<String, Value>) {
        for field in &self.0 {
            let sources = std::iter::once(field.source.as_str()).chain(ctx.copied_to(&field.name));
            let given = sources.flat_map(|source| held.source.values(source)).collect();
            let values = shown(field, given);
            if !values.is_empty() {
                found.insert(field.name.to_string(), values.into());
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
        let (one, two) = (json!({ "a": 1.1, "b": 2 }), json!({ "a": "3", "b": 1, "c": null }));
        assert_eq!(as_kept(&[&one]), Some(json!({ "a": 1.0976562, "b": 2.0 })));
        assert_eq!(as_kept(&[&one, &two]), Some(json!({ "a": 3.0, "b": 2.0 })));
        assert_eq!(as_kept(&[&json!({})]), Some(json!({})));
        assert_eq!(as_kept(&[]), None);
    }
}
