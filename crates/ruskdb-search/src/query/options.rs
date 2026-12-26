//! Reading what is written inside a clause, strictly: an option that is not
//! known is an error, never ignored.

use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value};

/// The kind of the error a node of Elasticsearch wraps what goes wrong on
/// its shards in.
pub(crate) const ON_SHARDS: &str = "search_phase_execution_exception";

/// The clause cannot be understood.
pub(crate) fn unreadable(reason: impl Into<String>) -> Error {
    Problem::bad("parsing_exception", reason).into()
}

/// The clause is understood and asks for something that cannot be.
pub(crate) fn illegal(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

pub(crate) fn not_yet(what: impl std::fmt::Display) -> Error {
    illegal(format!("{what} is not supported yet"))
}

/// Whether an error is one of those.
pub(crate) fn is_not_yet(problem: &Problem) -> bool {
    problem.reason.ends_with("is not supported yet")
}

/// An error Elasticsearch only finds once it knows the index. The search
/// adds which index that is.
pub(crate) fn on_shard(problem: Problem) -> Error {
    Problem::new(problem.status, ON_SHARDS, "all shards failed").because(problem).into()
}

pub(crate) fn unfit(reason: impl Into<String>) -> Error {
    on_shard(Problem::bad("query_shard_exception", reason))
}

/// The query cannot be made for this index.
pub(crate) fn failed_to_create(why: impl std::fmt::Display) -> Error {
    uncreated(Problem::bad("illegal_argument_exception", why.to_string()))
}

/// What is said of a query within an aggregation or for highlighting that
/// cannot be made: only why.
pub(crate) fn only_why(error: Error) -> Error {
    match error {
        Error::Problem(shards) if shards.kind == ON_SHARDS => {
            let is_wrapped = |problem: &Problem| {
                problem.kind == "query_shard_exception" && problem.reason.starts_with(NOT_CREATED)
            };
            match shards.cause {
                Some(problem) if is_wrapped(&problem) && problem.cause.is_some() => {
                    on_shard(*problem.cause.expect("just checked"))
                }
                cause => Problem { cause, ..*shards }.into(),
            }
        }
        other => other,
    }
}

const NOT_CREATED: &str = "failed to create query: ";

/// The same because of an error that has a kind of its own.
pub(crate) fn uncreated(why: Problem) -> Error {
    let reason = format!("{NOT_CREATED}{}", why.reason);
    on_shard(Problem::bad("query_shard_exception", reason).because(why))
}

/// The same with what is wrong as the cause.
pub(crate) fn not_created(cause: Problem) -> Error {
    let reason = format!("{NOT_CREATED}{}", cause.reason);
    on_shard(Problem::bad("query_shard_exception", reason).because(cause))
}

pub(crate) fn not_a_number(text: &str) -> Error {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\"")).into()
}

/// How a parser names what it came across.
pub(crate) fn token(value: &Value) -> &'static str {
    match value {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

/// The options of a clause, or none of them for its short form.
#[derive(Clone, Copy)]
pub(crate) struct Options<'a> {
    pub clause: &'a str,
    map: Option<&'a Map<String, Value>>,
}

impl<'a> Options<'a> {
    pub fn of(clause: &'a str, map: &'a Map<String, Value>) -> Self {
        Self { clause, map: Some(map) }
    }

    pub fn none(clause: &'a str) -> Self {
        Self { clause, map: None }
    }

    /// The same options, for errors that name another clause.
    pub fn called(self, clause: &'a str) -> Self {
        Self { clause, ..self }
    }

    /// The body of a clause that is not about one field.
    pub fn body(clause: &'a str, body: &'a Value) -> Result<Self> {
        match body {
            Value::Object(map) => Ok(Self::of(clause, map)),
            _ => Err(unreadable(format!("[{clause}] query malformed, no start_object after query name"))),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'a String, &'a Value)> + use<'a> {
        self.map.into_iter().flatten()
    }

    /// Refuses any option but those named, `boost` and `_name`.
    pub fn only(&self, known: &[&str]) -> Result<()> {
        match self.iter().find(|(key, _)| !known.contains(&key.as_str()) && !is_common(key)) {
            Some((key, _)) => Err(unreadable(format!("[{}] query does not support [{key}]", self.clause))),
            None => Ok(()),
        }
    }

    /// An option that is there and not null.
    pub fn get(&self, key: &str) -> Option<&'a Value> {
        self.map?.get(key).filter(|value| !value.is_null())
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn unknown_token(&self, key: &str, value: &Value) -> Error {
        unreadable(format!("[{}] unknown token [{}] after [{key}]", self.clause, token(value)))
    }

    /// A scalar as text.
    pub fn text(&self, key: &str) -> Result<Option<String>> {
        match self.get(key) {
            None => Ok(None),
            Some(value @ (Value::Array(_) | Value::Object(_))) => Err(self.unknown_token(key, value)),
            Some(value) => scalar_text(value).map(Some),
        }
    }

    pub fn number(&self, key: &str) -> Result<Option<f64>> {
        let Some(value) = self.get(key) else { return Ok(None) };
        let number = match value {
            Value::Number(n) => n.as_f64(),
            Value::String(text) => match text.trim().parse::<f64>() {
                Ok(number) => Some(number),
                Err(_) => return Err(not_a_number(text)),
            },
            _ => return Err(self.unknown_token(key, value)),
        };
        number.filter(|n| n.is_finite()).map(Some).ok_or_else(|| not_a_number(&java_text(value)))
    }

    pub fn float(&self, key: &str) -> Result<Option<f32>> {
        Ok(self.number(key)?.map(|n| n as f32))
    }

    /// A whole number of 32 bits, as every count in the query DSL is.
    pub fn whole(&self, key: &str) -> Result<Option<i32>> {
        let Some(number) = self.number(key)? else { return Ok(None) };
        if number.abs() > f64::from(i32::MAX) {
            return Err(illegal(format!("Value [{number:.0}] is out of range for an int")));
        }
        Ok(Some(number as i32))
    }

    pub fn flag(&self, key: &str, default: bool) -> Result<bool> {
        match self.get(key) {
            None => Ok(default),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(Value::String(text)) if text == "true" => Ok(true),
            Some(Value::String(text)) if text == "false" => Ok(false),
            Some(Value::String(text)) => {
                Err(illegal(format!("Failed to parse value [{text}] as only [true] or [false] are allowed.")))
            }
            Some(other) => Err(self.unknown_token(key, other)),
        }
    }

    pub fn boost(&self) -> Result<f32> {
        let boost = self.float("boost")?.unwrap_or(1.0);
        if boost < 0.0 {
            return Err(illegal(format!(
                "negative [boost] are not allowed in [{}], use a value between 0 and 1 to deboost",
                self.clause
            )));
        }
        Ok(boost)
    }

    pub fn name(&self) -> Result<Option<String>> {
        self.text("_name")
    }
}

fn is_common(key: &str) -> bool {
    matches!(key, "boost" | "_name")
}

/// What a clause about one field says: the field, what is looked for in it,
/// and options.
pub(crate) type FieldClause<'a> = (&'a str, &'a Value, Options<'a>);

/// The one field a clause is about, with what is said about it.
pub(crate) fn one_field<'a>(clause: &str, body: &'a Value) -> Result<(&'a str, &'a Value)> {
    let Value::Object(fields) = body else {
        return Err(unreadable(format!("[{clause}] query malformed, no start_object after query name")));
    };
    let mut fields = fields.iter();
    match (fields.next(), fields.next()) {
        (Some((name, _)), None) if name.is_empty() => Err(illegal("field name is null or empty")),
        (Some((name, value)), None) => Ok((name, value)),
        (Some((first, _)), Some((second, _))) => Err(unreadable(format!(
            "[{clause}] query doesn't support multiple fields, found [{first}] and [{second}]"
        ))),
        (None, _) => Err(match clause {
            "match" => unreadable("No text specified for text query"),
            "match_phrase" | "match_phrase_prefix" | "match_bool_prefix" => {
                illegal(format!("[{clause}] requires fieldName"))
            }
            _ => illegal("field name is null or empty"),
        }),
    }
}

/// `{"field": "short form"}` or `{"field": {"<key>": value, ...options}}`,
/// where only the options named are known.
pub(crate) fn field_clause<'a>(
    clause: &'a str,
    body: &'a Value,
    key: &str,
    known: &[&str],
) -> Result<FieldClause<'a>> {
    let (name, value) = one_field(clause, body)?;
    let (value, options) = match value {
        Value::Object(map) => {
            let options = Options::of(clause, map);
            let allowed: Vec<&str> = known.iter().copied().chain([key]).collect();
            options.only(&allowed)?;
            (map.get(key), options)
        }
        value => (Some(value), Options::none(clause)),
    };
    let nothing = match clause {
        "match" => unreadable("No text specified for text query"),
        "match_phrase" | "match_phrase_prefix" | "match_bool_prefix" => {
            illegal(format!("[{clause}] requires query value"))
        }
        "fuzzy" => illegal("query value cannot be null"),
        _ => illegal("value cannot be null"),
    };
    match value {
        None => Err(nothing),
        Some(value @ (Value::Array(_) | Value::Object(_))) => Err(match (clause, value) {
            ("term", _) => unreadable("[term] query does not support array of values"),
            _ => unreadable(format!("[{clause}] unknown token [{}] after [{key}]", token(value))),
        }),
        Some(Value::Null) => Err(match clause {
            "match" => unreadable("[match] unknown token [VALUE_NULL] after [query]"),
            _ => nothing,
        }),
        Some(value) => Ok((name, value, options)),
    }
}

pub(crate) fn scalar_text(value: &Value) -> Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(unreadable(format!("Expected text but found {}", token(other)))),
    }
}

/// How many edits a word may be away from an indexed one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fuzziness {
    Exact,
    Fixed(u8),
    /// Shorter words than the first must match exactly, those shorter than
    /// the second may have one edit, all others two.
    Auto(usize, usize),
}

impl Fuzziness {
    pub const AUTO: Self = Self::Auto(3, 6);

    pub fn parse(value: Option<&Value>) -> Result<Self> {
        let Some(value) = value.filter(|value| !value.is_null()) else { return Ok(Self::Exact) };
        let text = scalar_text(value)?;
        let distance = |edits: f64| match edits {
            0.0 => Ok(Self::Fixed(0)),
            1.0 => Ok(Self::Fixed(1)),
            2.0 => Ok(Self::Fixed(2)),
            _ => Err(illegal(format!("Valid edit distances are [0, 1, 2] but was [{text}]"))),
        };
        let upper = text.trim().to_ascii_uppercase();
        if upper == "AUTO" {
            return Ok(Self::AUTO);
        }
        if let Some(limits) = upper.strip_prefix("AUTO:") {
            let limits: Option<Vec<usize>> = limits.split(',').map(|n| n.trim().parse().ok()).collect();
            return match limits.as_deref() {
                Some([low, high]) if low <= high => Ok(Self::Auto(*low, *high)),
                _ => Err(illegal(format!("failed to find low and high distance values in [{text}]"))),
            };
        }
        match upper.parse::<f64>() {
            Ok(edits) => distance(edits.trunc()),
            Err(_) => {
                Err(Problem::bad("illegal_argument_exception", format!("fuzziness cannot be [{text}]."))
                    .because(Problem::bad(
                        "number_format_exception",
                        format!("For input string: \"{upper}\""),
                    ))
                    .into())
            }
        }
    }

    /// Edits allowed for one word. Nothing is near one without letters.
    pub fn edits(self, word: &str) -> u8 {
        match self {
            _ if word.is_empty() => 0,
            Self::Exact => 0,
            Self::Fixed(edits) => edits,
            Self::Auto(low, high) => match word.chars().count() {
                length if length < low => 0,
                length if length < high => 1,
                _ => 2,
            },
        }
    }
}

/// `minimum_should_match`: how many optional clauses have to match.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Minimum(Vec<(Option<usize>, Amount)>);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Amount {
    /// So many, or with a minus all but so many.
    Count(i64),
    /// The same of every hundred.
    Percent(i64),
}

impl Amount {
    fn parse(text: &str) -> Result<Self> {
        let number = |digits: &str| {
            digits
                .trim()
                .parse::<i32>()
                .map(i64::from)
                .map_err(|_| failed_to_create(format!("For input string: \"{}\"", digits.trim())))
        };
        match text.trim().strip_suffix('%') {
            Some(percent) => number(percent).map(Self::Percent),
            None => number(text).map(Self::Count),
        }
    }

    fn of(self, clauses: usize) -> i64 {
        let clauses = clauses as i64;
        // Shares are cut off towards zero, those to leave out as well.
        let (given, amount) = match self {
            Self::Count(n) => (n, n),
            Self::Percent(percent) => (percent, clauses * percent / 100),
        };
        if given < 0 { clauses + amount } else { amount }
    }
}

impl Minimum {
    pub fn parse(value: Option<&Value>) -> Result<Option<Self>> {
        let Some(value) = value.filter(|value| !value.is_null()) else { return Ok(None) };
        let text = scalar_text(value)?;
        if !text.contains('<') {
            return Ok(Some(Self(vec![(None, Amount::parse(&text)?)])));
        }
        // `3<90% 9<-3`: from more than so many clauses on, so many of them.
        let step = |step: &str| -> Result<(Option<usize>, Amount)> {
            let (above, amount) = step.split_once('<').unwrap_or((step, ""));
            let above = above.trim().parse::<u32>();
            let above =
                above.map_err(|_| failed_to_create(format!("For input string: \"{}\"", text.trim())))?;
            Ok((Some(above as usize), Amount::parse(amount)?))
        };
        let steps = text.replace(" <", "<").replace("< ", "<");
        steps.split_whitespace().map(step).collect::<Result<_>>().map(|steps| Some(Self(steps)))
    }

    /// How many of `clauses` it asks for. More than there are is allowed
    /// and matches nothing.
    pub fn required(&self, clauses: usize) -> usize {
        // Up to the first limit, all of them.
        let mut required = clauses as i64;
        for (above, amount) in &self.0 {
            match above {
                Some(above) if clauses <= *above => break,
                _ => required = amount.of(clauses),
            }
        }
        usize::try_from(required).unwrap_or(0)
    }
}

/// `operator` and `default_operator`: whether all words are needed.
pub(crate) fn conjunction(options: &Options<'_>, key: &str) -> Result<bool> {
    match options.text(key)?.map(|text| text.to_ascii_uppercase()).as_deref() {
        None | Some("OR") => Ok(false),
        Some("AND") => Ok(true),
        Some(other) => Err(illegal(format!("[{key}] must be [and] or [or], got [{other}]"))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn minimum_should_match_in_all_its_forms() {
        let required =
            |value: Value, clauses| Minimum::parse(Some(&value)).unwrap().unwrap().required(clauses);
        for (value, clauses, expected) in [
            (json!(2), 5, 2),
            (json!("2"), 5, 2),
            (json!(9), 5, 9),
            (json!(-2), 5, 3),
            (json!(-9), 5, 0),
            (json!("75%"), 5, 3),
            (json!("-25%"), 5, 4),
            // A quarter of three is none to leave out.
            (json!("-25%"), 3, 3),
            (json!("-0%"), 3, 0),
            (json!("2<-25% 9<-3"), 3, 3),
            (json!(" 50% "), 3, 1),
            (json!("3<90%"), 3, 3),
            (json!("3<90%"), 10, 9),
            (json!("2<-25% 9<-3"), 2, 2),
            (json!("2<-25% 9<-3"), 9, 7),
            (json!("2<-25% 9<-3"), 10, 7),
            (json!("2 < 1"), 3, 1),
        ] {
            assert_eq!(required(value.clone(), clauses), expected, "{value} of {clauses}");
        }
        for wrong in [json!("abc"), json!("%"), json!("3<"), json!("a<3"), json!("99999999999")] {
            assert!(Minimum::parse(Some(&wrong)).is_err(), "{wrong}");
        }
    }

    #[test]
    fn fuzziness() {
        let edits = |value: Value, word| Fuzziness::parse(Some(&value)).unwrap().edits(word);
        for (value, word, expected) in [
            (json!("AUTO"), "ab", 0),
            (json!("auto"), "abc", 1),
            (json!("AUTO"), "abcdef", 2),
            (json!("AUTO:4,7"), "abc", 0),
            (json!("AUTO:4,7"), "abcdef", 1),
            (json!(1), "a", 1),
            (json!("2"), "a", 2),
            (json!(1.0), "a", 1),
        ] {
            assert_eq!(edits(value.clone(), word), expected, "{value} for {word}");
        }
        for wrong in [json!(3), json!(-1), json!("some"), json!("AUTO:7,4"), json!("AUTO:1"), json!([1])] {
            assert!(Fuzziness::parse(Some(&wrong)).is_err(), "{wrong}");
        }
    }
}
