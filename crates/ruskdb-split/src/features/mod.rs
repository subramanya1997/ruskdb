//! Fields of features: tokens with a weight each.
//!
//! Each such field is a text field of tantivy whose words are the tokens.
//! What tantivy keeps as the place of a word in its document is the weight
//! here, so merges, deletes and checksums need nothing of their own, and the
//! weights of a token lie together, packed in blocks like its documents
//! ([`Weighed`]). As in Elasticsearch a weight keeps eight binary digits
//! after the first.

mod weighed;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use ruskdb_analysis::MAX_WORD;
use ruskdb_common::{FeatureOptions, FieldMapping, Kind, Leaf, Problem, Result, java_text, token};
use serde_json::{Map, Value};
use tantivy::schema::{Field, IndexRecordOption, SchemaBuilder, TextFieldIndexing, TextOptions};
use tantivy::tokenizer::{PreTokenizedString, Token};

use crate::document::{refused, too_long, unreadable};

pub use weighed::{Weighed, WeightsFile};

/// The one token of a field that has a weight and no more.
pub const NO_NAME: &str = "";

/// A field that holds features.
#[derive(Debug, Clone)]
pub struct FeatureField {
    pub name: Arc<str>,
    pub options: FeatureOptions,
    pub field: Field,
    /// Whose values it holds: a sub-field has its parent's.
    pub source: String,
}

impl FeatureField {
    /// Adds the field to a schema, if it holds features.
    pub(crate) fn new(leaf: &Leaf<'_>, builder: &mut SchemaBuilder) -> Option<Self> {
        let options = FeatureOptions::of(leaf.field)?;
        let indexing = TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
            .set_fieldnorms(false);
        let words = TextOptions::default().set_indexing_options(indexing);
        let field = builder.add_text_field(&leaf.path, words);
        Some(Self { name: leaf.path.as_str().into(), options, field, source: leaf.source.clone() })
    }

    /// Refuses a value that a field with this mapping could not have.
    pub(crate) fn check(name: &str, mapping: &FieldMapping, id: &str, value: &Value) -> Result<()> {
        let Some(options) = FeatureOptions::of(mapping) else { return Ok(()) };
        let field = Self { name: name.into(), options, field: Field::from_field_id(0), source: name.into() };
        Found::default().take(&field, id, value)
    }

    /// A weight as it is kept, if it can be: where less is better, the other
    /// way round.
    fn held(&self, weight: f32, feature: &str) -> Result<f32, Problem> {
        let weight = if self.options.positive { weight } else { 1.0 / weight };
        let whose = || match self.options.kind {
            Kind::RankFeature => format!("feature {feature} on field _feature"),
            _ => format!("feature {feature} on field {}", self.name),
        };
        if !weight.is_finite() {
            return Err(illegal(format!(
                "featureValue must be finite, got: {} for {}",
                in_java(weight),
                whose()
            )));
        }
        if weight < f32::MIN_POSITIVE {
            return Err(illegal(format!(
                "featureValue must be a positive normal float, got: {} for {} which is less than the minimum \
                 positive normal float: 1.1754944E-38",
                in_java(weight),
                whose()
            )));
        }
        Ok(weight)
    }
}

/// The weight 1, around which most others are.
const ONE: i32 = 0x7F00;

/// A positive weight as a small number: the first half of its bits, counted
/// from those of 1 in both directions.
fn encode(weight: f32) -> u32 {
    let away = (weight.to_bits() >> 15) as i32 - ONE;
    ((away << 1) ^ (away >> 31)) as u32
}

fn decode(code: u32) -> f32 {
    let away = (code >> 1) as i32 ^ -((code & 1) as i32);
    f32::from_bits((away.wrapping_add(ONE) as u32) << 15)
}

/// The weight that is kept for one that is given.
pub fn kept_weight(weight: f32) -> f32 {
    f32::from_bits(weight.to_bits() >> 15 << 15)
}

/// A weight as the whole number that averages are taken of. They are in the
/// same order.
pub fn rank_of(weight: f32) -> u16 {
    (weight.to_bits() >> 15) as u16
}

pub fn weight_of_rank(rank: u16) -> f32 {
    f32::from_bits(u32::from(rank) << 15)
}

/// The features a document has in one field.
#[derive(Default)]
pub(crate) struct Found {
    weights: Vec<(String, f32)>,
    /// Where each token is, once there may be the same one twice.
    places: HashMap<String, usize>,
    objects: usize,
}

/// A number the way Java writes it, for those that are refused.
fn in_java(number: f32) -> String {
    if number.is_nan() {
        return "NaN".into();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if number == 0.0 || (1e-3..1e7).contains(&number.abs()) {
        return format!("{number:?}");
    }
    let text = format!("{number:e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let point = if digits.contains('.') { "" } else { ".0" };
    format!("{digits}{point}E{exponent}")
}

fn illegal(reason: String) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// A number, or one written as text.
pub fn read_weight(value: &Value) -> Result<f32, Problem> {
    let not_a_number = |why: String| Problem::bad("number_format_exception", why);
    match value {
        Value::Number(number) => Ok(number.as_f64().unwrap_or_default() as f32),
        Value::String(text) if text.trim().is_empty() => Err(not_a_number("empty String".into())),
        Value::String(text) => {
            text.trim().parse().map_err(|_| not_a_number(format!("For input string: \"{text}\"")))
        }
        other => {
            let given = match other {
                Value::Bool(true) => "VALUE_TRUE",
                Value::Bool(false) => "VALUE_FALSE",
                other => token(other),
            };
            let reason = format!("Current token ({given}) not numeric, can not use numeric value accessors");
            Err(Problem::bad("x_content_parse_exception", reason))
        }
    }
}

impl Found {
    /// Takes a value that the document `id` has in `field`, which is not a
    /// list.
    pub fn take(&mut self, field: &FeatureField, id: &str, value: &Value) -> Result<()> {
        match field.options.kind {
            Kind::RankFeature => self.take_number(field, id, value),
            _ => self.take_object(field, value),
        }
    }

    fn take_number(&mut self, field: &FeatureField, id: &str, value: &Value) -> Result<()> {
        let name = &*field.name;
        let failed = |why: Problem| {
            let reason = format!(
                "failed to parse field [{name}] of type [rank_feature] in document with id '{id}'. Preview of \
                 field's value: '{}'",
                java_text(value)
            );
            Problem::bad("document_parsing_exception", reason).because(why)
        };
        let weight = match (value, field.options.null_value) {
            (Value::Null, None) => return Ok(()),
            (Value::Null, Some(instead)) => instead,
            _ => read_weight(value).map_err(failed)?,
        };
        let weight = field.held(weight, name).map_err(failed)?;
        if !self.weights.is_empty() {
            let why = format!(
                "[rank_feature] fields do not support indexing multiple values for the same field [{name}] in the \
                 same document"
            );
            return Err(unreadable(name, Kind::RankFeature, id, value, why));
        }
        self.weights.push((NO_NAME.into(), weight));
        Ok(())
    }

    fn take_object(&mut self, field: &FeatureField, value: &Value) -> Result<()> {
        let (name, kind) = (&*field.name, field.options.kind.name());
        let failed = |why: Problem| {
            Problem::bad("document_parsing_exception", format!("failed to parse: {}", why.reason))
                .because(why)
        };
        let unfit = |why: String| refused(format!("failed to parse: {why}"), why);
        let Value::Object(object) = value else {
            let found = token(value);
            return Err(unfit(format!(
                "[{kind}] fields must be json objects, expected a START_OBJECT but got: {found}"
            )));
        };
        self.objects += 1;
        if self.objects == 2 {
            let known = self.weights.iter().enumerate();
            self.places = known.map(|(place, (token, _))| (token.clone(), place)).collect();
        }
        for (feature, value) in object {
            if field.options.kind == Kind::RankFeatures && feature.contains('.') {
                return Err(unfit(format!(
                    "[rank_features] fields do not support dots in feature names but found [{feature}]"
                )));
            }
            let weight = match value {
                Value::Null => continue,
                Value::Number(_) | Value::String(_) => read_weight(value).map_err(failed)?,
                other => {
                    return Err(unfit(format!(
                        "[{kind}] fields take hashes that map a feature to a strictly positive float, but got \
                         unexpected token {}",
                        token(other)
                    )));
                }
            };
            if feature.len() > MAX_WORD {
                return Err(unfit(too_long(name, feature)));
            }
            let weight = field.held(weight, feature).map_err(failed)?;
            if self.objects > 1 {
                match self.places.entry(feature.clone()) {
                    Entry::Occupied(_) if field.options.kind == Kind::RankFeatures => {
                        return Err(unfit(format!(
                            "[rank_features] fields do not support indexing multiple values for the same rank \
                             feature [{name}.{feature}] in the same document"
                        )));
                    }
                    Entry::Occupied(known) => {
                        let known = &mut self.weights[*known.get()].1;
                        *known = known.max(weight);
                        continue;
                    }
                    Entry::Vacant(free) => drop(free.insert(self.weights.len())),
                }
            }
            self.weights.push((feature.clone(), weight));
        }
        Ok(())
    }

    /// Whether the document has the field at all, with or without features.
    pub fn is_there(&self) -> bool {
        self.objects > 0 || !self.weights.is_empty()
    }

    /// The features with their weights as they are kept, if the document has
    /// the field.
    pub fn as_object(&self) -> Option<Map<String, Value>> {
        let kept = |(token, weight): &(String, f32)| (token.clone(), f64::from(kept_weight(*weight)).into());
        self.is_there().then(|| self.weights.iter().map(kept).collect())
    }

    /// What tantivy is given. It has to be a single value, as what comes
    /// before a value counts for the places in it.
    pub fn into_text(self) -> Option<PreTokenizedString> {
        if self.weights.is_empty() {
            return None;
        }
        let tokens = self.weights.into_iter().map(|(text, weight)| Token {
            text,
            position: encode(weight) as usize,
            position_length: 0,
            ..Token::default()
        });
        Some(PreTokenizedString { text: String::new(), tokens: tokens.collect() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_keep_eight_digits_after_the_first() {
        let mut weight = f32::MIN_POSITIVE;
        while weight.is_finite() {
            let kept = kept_weight(weight);
            assert_eq!(decode(encode(weight)), kept, "{weight}");
            assert_eq!(weight_of_rank(rank_of(weight)), kept);
            assert!(kept <= weight && (weight - kept) / weight < 1.0 / 256.0, "{weight}");
            weight *= 1.0009;
        }
        assert_eq!(decode(encode(f32::MAX)), kept_weight(f32::MAX));
        assert_eq!((encode(1.0), kept_weight(1.0), kept_weight(2.5)), (0, 1.0, 2.5));
        // Those that are usual take twelve bits.
        assert!((0.01f32..4.0).contains(&1.0) && encode(0.01).max(encode(3.99)) < 1 << 12);
    }
}
