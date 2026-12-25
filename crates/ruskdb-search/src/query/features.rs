//! Clauses about fields of features: tokens with a weight each.

use std::sync::Arc;

use ruskdb_common::{Error, Kind, Problem, Pruning, Result, java_text};
use ruskdb_split::FeatureField;
use ruskdb_split::features::NO_NAME;
use serde_json::{Map, Value};
use tantivy::Term;
use tantivy::query::{EmptyQuery, Query};

use super::options::{Options, illegal, not_created, not_yet, token, unreadable};
use super::vectors::Clauses;
use super::{Building, QueryBuilder};
use crate::aggs::java_double;
use crate::features::{Ask, Feature, FeatureQuery, Function, Tally};
use crate::knn::refused;
use crate::request::parse::x_content;

const SPARSE: &str = "sparse_vector";
const WEIGHTED: &str = "weighted_tokens";

/// Tokens with what they count.
type Tokens = Vec<(String, f32)>;

fn wrong_kind(what: &str, option: &str, value: &Value) -> String {
    format!("[{what}] {option} doesn't support values of type: {}", token(value))
}

/// The same error twice, as what cannot be parsed is told here.
fn malformed(reason: String) -> Error {
    let cause = Problem::bad("x_content_parse_exception", reason.clone());
    Problem::bad("parsing_exception", reason).because(cause).into()
}

/// An error that comes up once all options are read.
fn not_built(what: &str, why: String) -> Problem {
    let reason = format!("Failed to build [{what}] after last required field arrived");
    Problem::bad("x_content_parse_exception", reason).because(Problem::bad("illegal_argument_exception", why))
}

fn sparse_not_built(why: String) -> Error {
    let cause = not_built(SPARSE, why);
    Problem::bad("parsing_exception", cause.reason.clone()).because(cause).into()
}

fn java_float(number: f32) -> String {
    java_double(number.to_string().parse().unwrap_or(f64::from(number)))
}

impl QueryBuilder {
    /// The features that a clause on this field could find: those of the
    /// field itself, or one of an object of features.
    fn feature<'a>(&'a self, name: &'a str) -> Result<(&'a FeatureField, &'a str)> {
        let kind = match self.mapper().feature_field(name) {
            Some(field) if field.options.kind == Kind::RankFeature => return Ok((field, NO_NAME)),
            Some(field) => field.options.kind.name(),
            None => {
                let within = name.rsplit_once('.');
                let within = within.and_then(|(of, token)| Some((self.mapper().feature_field(of)?, token)));
                match within {
                    Some(found) if found.0.options.kind == Kind::RankFeatures => return Ok(found),
                    _ if self.mapper().vector(name).is_some() => Kind::DenseVector.name(),
                    _ => {
                        self.field(name)?;
                        self.kind_name(name)
                    }
                }
            }
        };
        Err(refused(format!(
            "[rank_feature] query only works on [rank_feature] fields and features of [rank_features] fields, not \
             [{kind}]"
        )))
    }
}

/// How a query for a sparse vector is put.
struct SparseClause {
    field: String,
    tokens: Tokens,
    /// What it says itself about leaving out tokens.
    prune: Option<bool>,
    pruning: Option<Pruning>,
}

impl SparseClause {
    fn read(options: &Options<'_>) -> Result<Self> {
        let mut pruning = None;
        for (option, value) in options.iter() {
            let fits = match option.as_str() {
                "field" | "inference_id" | "query" => value.is_string(),
                "query_vector" | "pruning_config" => value.is_object(),
                "prune" => matches!(value, Value::Bool(_) | Value::String(_)),
                "boost" | "_name" => !value.is_null(),
                _ => return Err(malformed(format!("[{SPARSE}] unknown field [{option}]"))),
            };
            if !fits {
                return Err(malformed(wrong_kind(SPARSE, option, value)));
            }
            if let ("pruning_config", Value::Object(config)) = (option.as_str(), value) {
                let read = Pruning::read(config).map_err(|cause| {
                    let reason = format!("[{SPARSE}] failed to parse field [pruning_config]");
                    let cause = Problem::bad("x_content_parse_exception", reason.clone()).because(cause);
                    Problem::bad("parsing_exception", reason).because(cause)
                });
                pruning = Some(read?);
            }
        }
        let Some(field) = options.text("field")? else {
            let why = Problem::bad("illegal_argument_exception", "Required [field]");
            return Err(Problem::bad("parsing_exception", "Required [field]").because(why).into());
        };
        let (model, text) = (options.has("inference_id"), options.has("query"));
        let tokens = match (options.get("query_vector"), model, text) {
            (Some(Value::Object(tokens)), false, false) => {
                let weight = |(token, value): (&String, &Value)| match value {
                    Value::Number(number) => Ok((token.clone(), number.as_f64().unwrap_or_default() as f32)),
                    other => Err(sparse_not_built(format!(
                        "weight must be a number, was [{}]",
                        if other.is_null() { "null".into() } else { java_text(other) }
                    ))),
                };
                tokens.iter().map(weight).collect::<Result<_>>()?
            }
            (None, false, true) => {
                return Err(illegal("inference_id required to perform vector search on query string"));
            }
            (None, true, true) => return Err(not_yet(format!("[{SPARSE}] with an [inference_id]"))),
            _ => {
                return Err(sparse_not_built(format!(
                    "[{SPARSE}] requires one of [query_vector] or [inference_id] for sparse_vector fields"
                )));
            }
        };
        Ok(Self {
            field,
            tokens,
            prune: options.get("prune").map(|_| options.flag("prune", true)).transpose()?,
            pruning,
        })
    }
}

/// Tokens in an object or in several.
fn read_tokens(value: &Value, tokens: &mut Tokens) -> Result<()> {
    match value {
        Value::Null => Ok(()),
        Value::Array(items) => items.iter().try_for_each(|item| match item {
            Value::Object(_) => read_tokens(item, tokens),
            other => Err(unreadable(wrong_kind(WEIGHTED, "tokens", other))),
        }),
        Value::Object(object) => {
            let options = Options::of(WEIGHTED, object);
            object.keys().try_for_each(|token| {
                let weight = options.float(token)?;
                let weight = weight.ok_or_else(|| unreadable(wrong_kind(WEIGHTED, token, &Value::Null)))?;
                tokens.push((token.clone(), weight));
                Ok(())
            })
        }
        other => Err(unreadable(wrong_kind(WEIGHTED, "tokens", other))),
    }
}

/// The function a `rank_feature` clause names. `None` if it names none.
fn read_function(options: &Options<'_>) -> Result<Option<Function>> {
    const WHAT: &str = "feature";
    let mut found = None;
    for (option, value) in options.iter() {
        let known: &[&str] = match option.as_str() {
            "log" => &["scaling_factor"],
            "saturation" => &["pivot"],
            "sigmoid" => &["pivot", "exponent"],
            "linear" => &[],
            "field" if value.is_string() => continue,
            "boost" | "_name" if !value.is_null() => continue,
            "field" | "boost" | "_name" => return Err(x_content(wrong_kind(WHAT, option, value))),
            _ => return Err(x_content(format!("[{WHAT}] unknown field [{option}]"))),
        };
        let Value::Object(numbers) = value else { return Err(x_content(wrong_kind(WHAT, option, value))) };
        let in_option = |cause: Error| match cause {
            Error::Problem(cause) => {
                let reason = format!("[{WHAT}] failed to parse field [{option}]");
                Problem::bad("x_content_parse_exception", reason).because(*cause).into()
            }
            other => other,
        };
        let function = || -> Result<Function> {
            let numbers = Options::of(option, numbers);
            if let Some((unknown, _)) = numbers.iter().find(|(number, _)| !known.contains(&number.as_str())) {
                return Err(x_content(format!("[{option}] unknown field [{unknown}]")));
            }
            let (pivot, scaling) = (numbers.float("pivot")?, numbers.float("scaling_factor")?);
            let exponent = numbers.float("exponent")?;
            Ok(match (option.as_str(), scaling, pivot, exponent) {
                ("log", Some(scaling), ..) => Function::Log(scaling),
                ("saturation", ..) => Function::Saturation(pivot),
                ("sigmoid", _, Some(pivot), Some(exponent)) => Function::Sigmoid { pivot, exponent },
                ("linear", ..) => Function::Linear,
                _ => {
                    let missing = known.iter().filter(|number| !numbers.has(number)).copied();
                    let missing = missing.collect::<Vec<_>>().join(", ");
                    return Err(illegal(format!("Required [{missing}]")));
                }
            })
        };
        if found.replace(function().map_err(in_option)?).is_some() {
            let why = "Can only specify one of [log], [saturation], [sigmoid] and [linear]";
            return Err(not_built(WHAT, why.into()).into());
        }
    }
    Ok(found)
}

/// Refuses what would give scores that are no scores.
fn check_function(function: Function, positive: bool) -> Result<()> {
    let above = |what: &str, number: f32| match number.is_finite() && number > 0.0 {
        true => Ok(()),
        false => Err(refused(format!("{what} must be > 0, got: {}", java_float(number)))),
    };
    match function {
        Function::Log(_) if !positive => Err(refused(
            "Cannot use the [log] function with a field that has a negative score impact as it would trigger \
             negative scores",
        )),
        Function::Log(scaling) if !(scaling.is_finite() && scaling >= 1.0) => {
            Err(refused(format!("scalingFactor must be >= 1, got: {}", java_float(scaling))))
        }
        Function::Saturation(Some(pivot)) => above("pivot", pivot),
        Function::Sigmoid { pivot, exponent } => {
            above("pivot", pivot)?;
            above("exp", exponent)
        }
        _ => Ok(()),
    }
}

impl Building<'_> {
    /// What the index says; `None` where nobody has asked it, and the query
    /// is not going to be run.
    fn tally(&self, ask: Ask, instead: &str) -> Result<Option<&Tally>> {
        let not_here = || not_yet(format!("{instead} here"));
        match &self.occasion.nearest {
            Clauses::Refused => Err(not_here()),
            Clauses::Unasked => Ok(None),
            Clauses::Listed(listed) => {
                listed.lock().tallies.push(ask);
                Ok(None)
            }
            Clauses::Known(known) => known.tally(&ask).map(Some).ok_or_else(not_here),
        }
    }

    /// Documents with any of the tokens, by the sum of what they weigh there
    /// times what they count.
    fn with_tokens(
        &self,
        field: &FeatureField,
        mut tokens: Tokens,
        pruning: Option<Pruning>,
    ) -> Result<Box<dyn Query>> {
        if let Some((_, weight)) = tokens.iter().find(|(_, weight)| !(weight.is_finite() && *weight >= 0.0)) {
            return Err(refused(format!("boost must be a positive float, got {}", java_float(*weight))));
        }
        self.count(tokens.len())?;
        if let Some(pruning) = pruning.filter(|_| !tokens.is_empty()) {
            let words = tokens.iter().map(|(token, _)| token.clone()).collect();
            let ask = Ask::Frequencies { field: field.name.clone(), tokens: words };
            if let Some(tally) = self.tally(ask, "leaving out frequent tokens (see [prune])")? {
                let weights: Vec<f32> = tokens.iter().map(|(_, weight)| *weight).collect();
                let mut kept = tally.kept(&pruning, &weights).into_iter();
                tokens.retain(|_| kept.next().unwrap_or(false));
            }
        }
        if tokens.is_empty() {
            return Ok(Box::new(EmptyQuery));
        }
        let features = tokens.into_iter().map(|(token, factor)| Feature {
            term: Term::from_field_text(field.field, &token),
            factor,
            function: Function::Linear,
        });
        Ok(Box::new(FeatureQuery::of_tokens(&field.name, features.collect(), &self.occasion.mishap)))
    }

    /// Documents that have `token` in a field of features, if this is one.
    pub(super) fn token(&self, name: &str, token: String) -> Result<Option<Box<dyn Query>>> {
        let Some(field) = self.index.mapper().feature_field(name) else { return Ok(None) };
        self.with_tokens(field, vec![(token, 1.0)], None).map(Some)
    }

    pub(super) fn sparse_vector(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body(SPARSE, body)?;
        let clause = SparseClause::read(&options)?;
        let name = &clause.field;
        let query = self.lenient_field(name, || {
            let field = self.index.mapper().feature_field(name);
            let Some(field) = field.filter(|field| field.options.kind == Kind::SparseVector) else {
                let kind = self.index.kind_name(name);
                return Err(refused(format!("field [{name}] must be type [{SPARSE}] but is type [{kind}]")));
            };
            let own = clause.pruning.or(field.options.pruning).unwrap_or_default();
            let prunes = clause.prune.unwrap_or(field.options.pruning.is_some());
            self.with_tokens(field, clause.tokens, prunes.then_some(own))
        })?;
        self.finish(&options, query)
    }

    pub(super) fn weighted_tokens(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, inside): (&String, &Map<String, Value>) =
            match body.as_object().map(|map| map.iter().next()) {
                Some(Some((name, Value::Object(inside)))) => (name, inside),
                Some(None) => return Err(unreadable("No fieldname specified for query")),
                _ => return Err(illegal("invalid query")),
            };
        let options = Options::of(WEIGHTED, inside);
        let mut tokens = Tokens::new();
        let mut pruning = None;
        for (option, value) in options.iter() {
            match (option.as_str(), value) {
                ("tokens", value) => read_tokens(value, &mut tokens)?,
                ("pruning_config", Value::Object(config)) => pruning = Some(Pruning::read(config)?),
                ("pruning_config", other) => return Err(unreadable(wrong_kind(WEIGHTED, option, other))),
                ("boost" | "_name", _) => {}
                _ => return Err(unreadable(format!("unknown field [{option}]"))),
            }
        }
        if tokens.is_empty() {
            return Err(illegal(format!("[{WEIGHTED}] requires at least one token")));
        }
        let query = self.lenient_field(name, || {
            let field = self.index.mapper().feature_field(name);
            let Some(field) = field.filter(|field| field.options.kind != Kind::RankFeature) else {
                let why = format!(
                    "[{}] is not an appropriate field type for this query. Allowed field types are \
                     [rank_features, sparse_vector].",
                    self.index.kind_name(name)
                );
                return Err(not_created(Problem::bad("parse_exception", why)));
            };
            self.with_tokens(field, tokens, pruning)
        })?;
        self.finish(&options, query)
    }

    pub(super) fn rank_feature(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("rank_feature", body)?;
        let function = read_function(&options)?.unwrap_or(Function::Saturation(None));
        let name = options.text("field")?.ok_or_else(|| illegal("Required [field]"))?;
        let (field, token) = match self.index.feature(&name) {
            Err(Error::Problem(problem)) if problem.kind == super::UNMAPPED => {
                return self.finish(&options, Box::new(EmptyQuery));
            }
            found => found?,
        };
        let is_whole = field.options.kind == Kind::RankFeature;
        check_function(function, field.options.positive || !is_whole)?;
        let function = match function {
            Function::Saturation(None) => {
                let ask = Ask::Weights { field: field.name.clone(), token: token.into() };
                match self.tally(ask, "[rank_feature] without a [pivot]")? {
                    None => function,
                    Some(tally) => match tally.usual() {
                        Some(pivot) => Function::Saturation(Some(pivot)),
                        // No document has it.
                        None => return self.finish(&options, Box::new(EmptyQuery)),
                    },
                }
            }
            function => function,
        };
        let feature = Feature { term: Term::from_field_text(field.field, token), factor: 1.0, function };
        let shown: &Arc<str> = &field.name;
        let query = match is_whole {
            true => FeatureQuery::of_field(shown, feature, &self.occasion.mishap),
            false => FeatureQuery::of_tokens(shown, vec![feature], &self.occasion.mishap),
        };
        self.finish(&options, Box::new(query))
    }
}
