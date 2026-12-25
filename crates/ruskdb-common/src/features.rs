//! The options of fields that hold features: tokens with a weight each. A
//! `sparse_vector` and `rank_features` have many of them, a `rank_feature`
//! one that has no name.

use serde_json::{Map, Value, json};

use crate::mapping::{FieldMapping, java_text};
use crate::{Error, Kind, Problem, Result, token};

/// Which tokens of a query for a sparse vector say too little to be looked
/// for: those that many documents have, unless they weigh much in it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pruning {
    /// How many times more frequent than the average token one has to be.
    pub frequency: f32,
    /// The share of the best weight that saves it.
    pub weight: f32,
    /// To look for just those instead.
    pub only_pruned: bool,
}

impl Default for Pruning {
    fn default() -> Self {
        Self { frequency: 5.0, weight: 0.4, only_pruned: false }
    }
}

/// What a mapping says about a field of features.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeatureOptions {
    pub kind: Kind,
    /// Whether more of a feature is better.
    pub positive: bool,
    /// What `null` stands for.
    pub null_value: Option<f32>,
    /// What queries do that do not say it themselves.
    pub pruning: Option<Pruning>,
}

impl Kind {
    /// Whether its fields hold tokens with weights.
    pub fn has_features(self) -> bool {
        matches!(self, Kind::SparseVector | Kind::RankFeature | Kind::RankFeatures)
    }
}

impl FeatureOptions {
    pub fn of(field: &FieldMapping) -> Option<Self> {
        if !field.kind.has_features() {
            return None;
        }
        let index = field.options.get("index_options");
        let prunes = index.and_then(|index| index["prune"].as_bool()).unwrap_or(true);
        let pruning = index.and_then(|index| index["pruning_config"].as_object());
        let pruning = pruning.map_or(Ok(Pruning::default()), Pruning::read).unwrap_or_default();
        Some(Self {
            kind: field.kind,
            positive: field.flag("positive_score_impact", true),
            null_value: field.options.get("null_value").and_then(Value::as_f64).map(|value| value as f32),
            pruning: (prunes && field.kind == Kind::SparseVector).then_some(pruning),
        })
    }
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

fn malformed(reason: impl Into<String>) -> Problem {
    Problem::bad("x_content_parse_exception", reason)
}

impl Pruning {
    /// Reads what is written the same way in a mapping and in a query.
    pub fn read(options: &Map<String, Value>) -> Result<Self, Problem> {
        let mut pruning = Self::default();
        for (option, value) in options {
            let number = || match value {
                Value::Number(number) => Ok(number.as_f64().unwrap_or_default() as f32),
                Value::String(text) => {
                    let why =
                        || Problem::bad("number_format_exception", format!("For input string: \"{text}\""));
                    text.trim().parse().map_err(|_| why())
                }
                other => Err(malformed(format!(
                    "[pruning_config] {option} doesn't support values of type: {}",
                    token(other)
                ))),
            };
            match option.as_str() {
                "tokens_freq_ratio_threshold" => pruning.frequency = number()?,
                "tokens_weight_threshold" => pruning.weight = number()?,
                "only_score_pruned_tokens" => pruning.only_pruned = wanted("pruning_config", option, value)?,
                _ => return Err(malformed(format!("[pruning_config] unknown field [{option}]"))),
            }
        }
        let refused = if !(1.0..=100.0).contains(&pruning.frequency) {
            let given = pruning.frequency;
            format!("[tokens_freq_ratio_threshold] must be between [1] and [100], got {given:?}")
        } else if !(0.0..=1.0).contains(&pruning.weight) {
            "[tokens_weight_threshold] must be between 0 and 1".to_string()
        } else {
            return Ok(pruning);
        };
        let reason = "Failed to build [pruning_config] after last required field arrived";
        Err(malformed(reason).because(illegal(refused)))
    }

    fn to_json(self) -> Value {
        let decimal = |number: f32| number.to_string().parse::<f64>().unwrap_or_default();
        let mut written = json!({
            "tokens_freq_ratio_threshold": decimal(self.frequency),
            "tokens_weight_threshold": decimal(self.weight),
        });
        if self.only_pruned {
            written["only_score_pruned_tokens"] = true.into();
        }
        written
    }
}

/// An option of the object `within` that is on or off.
fn wanted(within: &str, option: &str, value: &Value) -> Result<bool, Problem> {
    match value {
        Value::Bool(wanted) => Ok(*wanted),
        Value::String(text) if text == "true" => Ok(true),
        Value::String(text) if text == "false" => Ok(false),
        other => {
            Err(malformed(format!("[{within}] {option} doesn't support values of type: {}", token(other))))
        }
    }
}

/// Checks the options of a field of features, and drops those that say what
/// holds anyway.
pub(crate) fn settle(field: &mut FieldMapping) -> Result<()> {
    let options = &mut field.options;
    if options.get("positive_score_impact") == Some(&true.into()) {
        options.remove("positive_score_impact");
    }
    if options.get("store") == Some(&true.into()) {
        options.remove("store");
    }
    if let Some(value) = options.remove("null_value").filter(|value| !value.is_null()) {
        let text = java_text(&value);
        let number: f32 = text.trim().parse().map_err(|_| {
            let why = format!("For input string: \"{text}\"");
            Error::from(mapping_problem(why.clone()).because(Problem::bad("number_format_exception", why)))
        })?;
        if !number.is_normal() || number < 0.0 {
            let why = format!(
                "[null_value] must be a positive normal float for field of type [{}], got {number:?} which is \
                 less than the minimum positive normal float: 1.1754944E-38",
                field.kind.name()
            );
            return Err(mapping_problem(why.clone()).because(illegal(why)).into());
        }
        options.insert("null_value".into(), number.to_string().parse::<f64>().unwrap_or_default().into());
    }
    if let Some(given) = options.remove("index_options").filter(|given| !given.is_null())
        && let Some(settled) = read_index(&given)?
    {
        options.insert("index_options".into(), settled);
    }
    Ok(())
}

fn mapping_problem(reason: String) -> Problem {
    Problem::bad("mapper_parsing_exception", reason)
}

/// The settled `index_options` of a sparse vector; `None` if they say no more
/// than what holds without them.
fn read_index(given: &Value) -> Result<Option<Value>> {
    let refused = |problem: Problem| Error::from(mapping_problem(problem.reason.clone()).because(problem));
    let Value::Object(given) = given else {
        let reason = "index_options should be a map but was of another type";
        return Err(refused(Problem::bad("parse_exception", reason)));
    };
    let mut settled = Map::new();
    let mut pruning = None;
    for (option, value) in given {
        match (option.as_str(), value) {
            ("prune", value) => {
                let prune = wanted("index_options", option, value).map_err(refused)?;
                settled.insert(option.clone(), prune.into());
            }
            ("pruning_config", Value::Object(options)) => {
                let read = Pruning::read(options).map_err(|why| {
                    refused(malformed("[index_options] failed to parse field [pruning_config]").because(why))
                });
                pruning = Some(read?);
            }
            ("pruning_config", other) => {
                let given = token(other);
                let why = format!("[index_options] pruning_config doesn't support values of type: {given}");
                return Err(refused(malformed(why)));
            }
            _ => return Err(refused(malformed(format!("[index_options] unknown field [{option}]")))),
        }
    }
    let Some(pruning) = pruning else { return Ok(Some(settled.into())) };
    if settled.get("prune") != Some(&true.into()) {
        let why = "[index_options] field [pruning_config] should only be set if [prune] is set to true";
        let reason = "Failed to build [index_options] after last required field arrived";
        return Err(refused(malformed(reason).because(illegal(why))));
    }
    if pruning == Pruning::default() {
        return Ok(None);
    }
    settled.insert("pruning_config".into(), pruning.to_json());
    Ok(Some(settled.into()))
}

/// How an option that may not change reads in an error.
pub(crate) fn said(option: &str, value: Option<&Value>) -> String {
    match (option, value) {
        (_, Some(value)) => java_text(value),
        ("positive_score_impact", None) => "true".into(),
        _ => "null".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Dynamic;

    fn settled(mapping: Value) -> Result<Value> {
        FieldMapping::defined("v", mapping).map(|field| serde_json::to_value(field).unwrap())
    }

    #[test]
    fn only_options_that_change_something_are_kept() {
        for (given, kept) in [
            (json!({ "type": "sparse_vector", "store": "true" }), json!({ "type": "sparse_vector" })),
            (
                json!({ "type": "sparse_vector", "index_options": { "prune": true, "pruning_config": {} } }),
                json!({ "type": "sparse_vector" }),
            ),
            (
                json!({ "type": "sparse_vector", "index_options": { "prune": "false" } }),
                json!({ "type": "sparse_vector", "index_options": { "prune": false } }),
            ),
            (
                json!({ "type": "sparse_vector", "index_options": {
                    "prune": true, "pruning_config": { "tokens_freq_ratio_threshold": 7 },
                } }),
                json!({ "type": "sparse_vector", "index_options": {
                    "prune": true,
                    "pruning_config": { "tokens_freq_ratio_threshold": 7.0, "tokens_weight_threshold": 0.4 },
                } }),
            ),
            (
                json!({ "type": "rank_feature", "positive_score_impact": true, "null_value": "2" }),
                json!({ "type": "rank_feature", "null_value": 2.0 }),
            ),
        ] {
            assert_eq!(settled(given).unwrap(), kept);
        }
    }

    #[test]
    fn options_that_make_no_sense_are_refused() {
        for (given, why) in [
            (json!({ "type": "sparse_vector", "index": false }), "unknown parameter [index]"),
            (json!({ "type": "rank_features", "null_value": 1 }), "unknown parameter [null_value]"),
            (json!({ "type": "rank_feature", "null_value": 0 }), "positive normal float"),
            (json!({ "type": "rank_feature", "null_value": "x" }), "For input string: \"x\""),
            (json!({ "type": "rank_feature", "boost": 2 }), "Unknown parameter [boost] on mapper [v]"),
            (json!({ "type": "sparse_vector", "index_options": [] }), "should be a map"),
            (json!({ "type": "sparse_vector", "index_options": { "x": 1 } }), "unknown field [x]"),
            (
                json!({ "type": "sparse_vector", "index_options": { "pruning_config": {} } }),
                "only be set if [prune] is set to true",
            ),
            (
                json!({ "type": "sparse_vector", "index_options": {
                    "prune": true, "pruning_config": { "tokens_weight_threshold": 1.1 },
                } }),
                "must be between 0 and 1",
            ),
        ] {
            let error = format!("{:?}", settled(given.clone()).unwrap_err());
            let plain = error.replace('\\', "");
            assert!(plain.contains(why), "{given}: {error}");
        }
    }

    #[test]
    fn what_is_pruned_may_change_and_what_a_weight_means_may_not() {
        let field = |mapping| FieldMapping::defined("v", mapping).unwrap();
        let sparse = field(json!({ "type": "sparse_vector" }));
        let changed = field(json!({ "type": "sparse_vector", "index_options": { "prune": false } }));
        let mut merged = sparse.clone();
        merged.merge(&changed, "v", Dynamic::True).unwrap();
        assert_eq!(merged, changed);
        assert_eq!(FeatureOptions::of(&merged).unwrap().pruning, None);
        assert_eq!(FeatureOptions::of(&sparse).unwrap().pruning, Some(Pruning::default()));

        let mut feature = field(json!({ "type": "rank_feature" }));
        let worse = field(json!({ "type": "rank_feature", "positive_score_impact": false }));
        let error = feature.merge(&worse, "v", Dynamic::True).unwrap_err().to_string();
        assert!(error.contains("[positive_score_impact] from [true] to [false]"), "{error}");
        let filled = field(json!({ "type": "rank_feature", "null_value": 3 }));
        let error = feature.merge(&filled, "v", Dynamic::True).unwrap_err().to_string();
        assert!(error.contains("[null_value] from [null] to [3.0]"), "{error}");
    }
}
