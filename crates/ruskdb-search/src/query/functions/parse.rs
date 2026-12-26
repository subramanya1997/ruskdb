//! Reading `function_score`.

use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use serde_json::{Map, Value};
use tantivy::query::{AllQuery, Query};

use super::decay::Curve;
use super::{BoostMode, Function, FunctionScoreQuery, Modes, Part, ScoreMode};
use crate::query::Building;
use crate::query::constant::{everything_scored, narrowed};
use crate::query::options::{Options, illegal, token, unreadable};

const CLAUSE: &str = "failed to parse [function_score] query.";

impl ScoreMode {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_uppercase().as_str() {
            "FIRST" => Self::First,
            "MULTIPLY" => Self::Multiply,
            "SUM" => Self::Sum,
            "AVG" => Self::Avg,
            "MAX" => Self::Max,
            "MIN" => Self::Min,
            other => return Err(no_constant("FunctionScoreQuery.ScoreMode", other)),
        })
    }
}

impl BoostMode {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_uppercase().as_str() {
            "MULTIPLY" => Self::Multiply,
            "REPLACE" => Self::Replace,
            "SUM" => Self::Sum,
            "AVG" => Self::Avg,
            "MAX" => Self::Max,
            "MIN" => Self::Min,
            other => return Err(no_constant("CombineFunction", other)),
        })
    }
}

fn no_constant(of: &str, name: &str) -> ruskdb_common::Error {
    illegal(format!("No enum constant org.elasticsearch.common.lucene.search.function.{of}.{name}"))
}

/// What has said which functions there are.
struct Source<'a>(Option<&'a str>);

impl<'a> Source<'a> {
    fn is(&mut self, name: &'a str) -> Result<()> {
        let quoted =
            |name: &str| if name == "functions" { "[functions] array".into() } else { format!("[{name}]") };
        match self.0.replace(name) {
            None => Ok(()),
            Some(before) if before == "functions" || name == "functions" => Err(unreadable(format!(
                "{CLAUSE} [you can either define [functions] array or a single function, not both. already \
                 found {}, now encountering [{name}].]",
                quoted(before)
            ))),
            Some(before) => Err(unreadable(format!(
                "{CLAUSE} already found function [{before}], now encountering [{name}]. use [functions] array if \
                 you want to define several functions."
            ))),
        }
    }
}

impl Building<'_> {
    pub(in crate::query) fn function_score(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("function_score", body)?;
        let (mut source, mut parts, mut named) = (Source(None), Vec::new(), Vec::new());
        for (key, value) in options.iter() {
            match (key.as_str(), value) {
                (_, Value::Null) | ("query", Value::Object(_)) => {}
                ("functions", Value::Array(entries)) => {
                    source.is(key)?;
                    for entry in entries {
                        parts.push(self.part(entry)?);
                        named.push(self.name_of_filter(entry));
                    }
                }
                (_, Value::Array(_)) => {
                    return Err(unreadable(format!("{CLAUSE} array [{key}] is not supported")));
                }
                ("weight", _) => {
                    source.is(key)?;
                    parts = vec![Part { filter: None, function: Function::One, weight: weight(&options)? }];
                }
                ("score_mode" | "boost_mode" | "max_boost" | "min_score" | "boost" | "_name", _) => {}
                (_, Value::Object(body)) => {
                    source.is(key)?;
                    let function = self.function(key, body)?;
                    parts = vec![Part { filter: None, function, weight: None }];
                }
                _ => return Err(unknown(key)),
            }
        }
        let is_alone = matches!(&parts[..], [Part { filter: None, .. }]);
        let score = options.text("score_mode")?;
        let score = score.map_or(Ok(ScoreMode::Multiply), |name| ScoreMode::parse(&name))?;
        let boost = options.text("boost_mode")?;
        let modes = Modes {
            score: (!is_alone).then_some(score),
            boost: boost.map_or(Ok(BoostMode::Multiply), |name| BoostMode::parse(&name))?,
            max_boost: options.float("max_boost")?.unwrap_or(f32::MAX),
            min_score: options.float("min_score")?,
        };
        let query = self.inner(&options, "query")?.unwrap_or_else(|| Box::new(AllQuery));
        let query: Arc<dyn Query> = everything_scored(query).into();
        for (part, place) in parts.iter().zip(named) {
            if let Some(place) = place {
                self.named.borrow_mut()[place].1 = self.by_itself(part, &query);
            }
        }
        if modes.min_score.is_some() {
            // Counting goes by scores too, and has to come to the same ones.
            self.splits().need();
        }
        let (together, mishap) = (self.splits().clone(), self.occasion.mishap.clone());
        self.finish(&options, Box::new(FunctionScoreQuery { query, parts, modes, together, mishap }))
    }

    /// Where the name of the filter of an entry was put, just now.
    fn name_of_filter(&self, entry: &Value) -> Option<usize> {
        let clause = entry["filter"].as_object()?.values().next()?;
        let on_field = || clause.as_object()?.values().find_map(|body| body.get("_name"));
        let name = clause.get("_name").or_else(on_field)?;
        let named = self.named.borrow();
        let last = named.len().checked_sub(1)?;
        (Some(&*named[last].0) == name.as_str()).then_some(last)
    }

    /// What finds the documents that a function goes for, and has its factor
    /// for the score: what the name of its filter stands for.
    fn by_itself(&self, part: &Part, query: &Arc<dyn Query>) -> Box<dyn Query> {
        let query = match part.function {
            Function::Script(_) => query.clone(),
            _ => Arc::new(AllQuery),
        };
        let modes = Modes { score: None, boost: BoostMode::Replace, max_boost: f32::MAX, min_score: None };
        let (together, mishap) = (self.splits().clone(), self.occasion.mishap.clone());
        let parts = vec![Part { filter: None, ..part.clone() }];
        let factor = Box::new(FunctionScoreQuery { query, parts, modes, together, mishap });
        match &part.filter {
            Some(filter) => narrowed(factor, filter.box_clone()),
            None => factor,
        }
    }

    /// One entry of `functions`.
    fn part(&self, entry: &Value) -> Result<Part> {
        self.count(1)?;
        let Value::Object(map) = entry else {
            return Err(unreadable(format!(
                "failed to parse [function_score] functions. expected an object but got a [{}]",
                token(entry)
            )));
        };
        let options = Options::of("function_score", map);
        let mut found: Option<(&str, Function)> = None;
        for (key, value) in map {
            match (key.as_str(), value) {
                (_, Value::Null) | ("filter", Value::Object(_)) | ("weight" | "_name", _) => {}
                (_, Value::Object(body)) => {
                    if let Some((before, _)) = found {
                        return Err(unreadable(format!(
                            "failed to parse function_score functions. already found [{before}], now encountering \
                             [{key}]."
                        )));
                    }
                    found = Some((key, self.function(key, body)?));
                }
                _ => return Err(unknown(key)),
            }
        }
        let weight = weight(&options)?;
        let function = match (found, weight) {
            (Some((_, function)), _) => function,
            (None, Some(_)) => Function::One,
            (None, None) => {
                let why = "an entry in functions list is missing a function.";
                return Err(unreadable(format!("{CLAUSE} {why}")));
            }
        };
        let filter = self.hidden(|| self.inner(&options, "filter"))?;
        let own = options.get("filter").and_then(own_name);
        self.name_after_function(options.name()?, own, filter.as_deref(), &function, weight);
        let filter = filter.filter(|filter| !filter.is::<AllQuery>());
        Ok(Part { filter: filter.map(Arc::from), function, weight })
    }

    /// Has a filter that has just been read reported with what its function
    /// gives instead of a score of its own, under the name of the function or
    /// else the filter's `own`.
    fn name_after_function(
        &self,
        name: Option<String>,
        own: Option<&str>,
        filter: Option<&dyn Query>,
        function: &Function,
        weight: Option<f32>,
    ) {
        let mut named = self.named.borrow_mut();
        let is_own = |(last, _): &mut (String, Box<dyn Query>)| Some(last.as_str()) == own;
        let by_itself = named.pop_if(is_own).map(|(own, _)| own);
        let Some(name) = name.or(by_itself) else { return };
        let query = Box::new(FunctionScoreQuery {
            query: filter
                .map_or_else(|| Box::new(AllQuery) as Box<dyn Query>, |filter| filter.box_clone())
                .into(),
            parts: vec![Part { filter: None, function: function.clone(), weight }],
            modes: Modes { score: None, boost: BoostMode::Replace, max_boost: f32::MAX, min_score: None },
            together: self.splits().clone(),
            mishap: self.occasion.mishap.clone(),
        });
        named.push((name, query));
    }

    fn function(&self, name: &str, body: &Map<String, Value>) -> Result<Function> {
        let options = Options::of(name, body);
        Ok(match name {
            "gauss" => Function::Decay(self.decay(Curve::Gauss, body)?),
            "exp" => Function::Decay(self.decay(Curve::Exp, body)?),
            "linear" => Function::Decay(self.decay(Curve::Linear, body)?),
            "field_value_factor" => Function::Factor(self.field_value_factor(&options)?),
            "random_score" => Function::Random(self.random_score(&options)?),
            "script_score" => {
                if let Some((key, _)) = options.iter().find(|(key, _)| *key != "script") {
                    return Err(unreadable(format!("script_score query does not support [{key}]")));
                }
                let script = options.get("script");
                let script = script.ok_or_else(|| unreadable("script_score requires 'script' field"))?;
                Function::Script(self.score_script(name, script)?)
            }
            _ => return Err(unknown(name)),
        })
    }
}

/// The name of a clause itself, not of those in it.
fn own_name(clause: &Value) -> Option<&str> {
    let body = clause.as_object()?.values().next()?.as_object()?;
    let of_field = || body.values().next()?.get("_name");
    body.get("_name").or_else(of_field)?.as_str()
}

fn weight(options: &Options<'_>) -> Result<Option<f32>> {
    let weight = options.float("weight")?;
    if weight.is_some_and(|weight| weight < 0.0) {
        return Err(Problem::bad(
            "illegal_argument_exception",
            "[weight] cannot be negative for a filtering function",
        )
        .into());
    }
    Ok(weight)
}

fn unknown(key: &str) -> ruskdb_common::Error {
    unreadable(format!("{CLAUSE} field [{key}] is not supported"))
}
