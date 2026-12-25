//! Reading the options of an aggregation, with the errors Elasticsearch has
//! for those that are wrong.

use std::cell::{Cell, RefCell};

use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_script::Asked;
use serde_json::{Map, Value};

/// The options of one aggregation, or of a part of it. Remembers what it was
/// asked for, so that whatever is left over is known to be unknown.
pub(crate) struct Options<'a> {
    kind: &'a str,
    map: &'a Map<String, Value>,
    known: RefCell<Vec<&'static str>>,
    /// Those that may be null, which is the same as leaving them out.
    nullable: RefCell<Vec<&'static str>>,
    /// Whether someone else looks at all of it.
    all_known: Cell<bool>,
}

pub(crate) fn refused(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

pub(crate) fn unparsable(reason: impl Into<String>) -> Error {
    Problem::bad("parsing_exception", reason).into()
}

pub(crate) fn not_yet(what: impl std::fmt::Display) -> Error {
    refused(format!("{what} is not supported yet"))
}

/// What a JSON parser calls the start of this value.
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

fn problem_of(error: Error) -> Problem {
    match error {
        Error::Problem(problem) => *problem,
        Error::InvalidRequest(reason) => Problem::bad("illegal_argument_exception", reason),
        other => Problem::bad("illegal_argument_exception", other.to_string()),
    }
}

/// The known name closest to one that is not, for "did you mean".
pub(crate) fn closest<'n>(name: &str, known: impl Iterator<Item = &'n str>) -> Option<&'n str> {
    let distance = |a: &str, b: &str| -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut diagonal = row[0];
            row[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let replaced = diagonal + usize::from(ca != *cb);
                diagonal = row[j + 1];
                row[j + 1] = replaced.min(row[j] + 1).min(diagonal + 1);
            }
        }
        row[b.len()]
    };
    if name.len() > 100 {
        return None;
    }
    known
        .map(|known| {
            let longer = known.chars().count().max(name.chars().count()).max(1);
            (1.0 - distance(name, known) as f64 / longer as f64, known)
        })
        .filter(|(similarity, _)| *similarity > 0.5)
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(a.1)))
        .map(|(_, known)| known)
}

impl<'a> Options<'a> {
    pub fn new(kind: &'a str, map: &'a Map<String, Value>) -> Self {
        Self {
            kind,
            map,
            known: RefCell::default(),
            nullable: RefCell::default(),
            all_known: Cell::new(false),
        }
    }

    /// The options in `value`, which has to be an object.
    pub fn of(kind: &'a str, value: &'a Value) -> Result<Self> {
        match value {
            Value::Object(map) => Ok(Self::new(kind, map)),
            other => Err(unparsable(format!("[{kind}] expected an object but found [{}]", token(other)))),
        }
    }

    pub fn kind(&self) -> &'a str {
        self.kind
    }

    /// Everything there is, for what is not a list of options.
    pub fn all(&self) -> &'a Map<String, Value> {
        self.all_known.set(true);
        self.map
    }

    pub fn get(&self, key: &'static str) -> Option<&'a Value> {
        self.known.borrow_mut().push(key);
        self.map.get(key).filter(|value| !value.is_null())
    }

    /// The same for what may be null.
    pub fn get_nullable(&self, key: &'static str) -> Option<&'a Value> {
        self.nullable.borrow_mut().push(key);
        self.get(key)
    }

    pub fn has(&self, key: &'static str) -> bool {
        self.get(key).is_some()
    }

    fn wrong_type(&self, key: &str, value: &Value) -> Error {
        let reason = format!("[{}] {key} doesn't support values of type: {}", self.kind, token(value));
        Problem::bad("x_content_parse_exception", reason).into()
    }

    /// That `key` was refused for the reason given.
    pub fn failed(&self, key: &str, cause: Error) -> Error {
        let reason = format!("[{}] failed to parse field [{key}]", self.kind);
        Problem::bad("x_content_parse_exception", reason).because(problem_of(cause)).into()
    }

    /// That what is there does not go together.
    pub fn unfit(&self, cause: Error) -> Error {
        let reason = format!("Failed to build [{}] after last required field arrived", self.kind);
        Problem::bad("x_content_parse_exception", reason).because(problem_of(cause)).into()
    }

    pub fn text(&self, key: &'static str) -> Result<Option<&'a str>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(other) => Err(self.wrong_type(key, other)),
        }
    }

    pub fn flag(&self, key: &'static str) -> Result<Option<bool>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            Some(Value::String(text)) if text == "true" || text == "false" => Ok(Some(text == "true")),
            Some(Value::String(text)) => Err(self.failed(
                key,
                refused(format!("Failed to parse value [{text}] as only [true] or [false] are allowed.")),
            )),
            Some(other) => Err(self.wrong_type(key, other)),
        }
    }

    pub fn number(&self, key: &'static str) -> Result<Option<f64>> {
        let Some(value) = self.get(key) else { return Ok(None) };
        let number = match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse().ok(),
            other => return Err(self.wrong_type(key, other)),
        };
        match number {
            Some(number) => Ok(Some(number)),
            None => Err(self.failed(key, no_number(value))),
        }
    }

    pub fn whole(&self, key: &'static str) -> Result<Option<i64>> {
        let Some(value) = self.get(key) else { return Ok(None) };
        let number = match value {
            Value::Number(number) => {
                number.as_i64().or_else(|| number.as_f64().filter(|n| n.abs() < 9e18).map(|n| n as i64))
            }
            Value::String(text) => text.trim().parse().ok(),
            other => return Err(self.wrong_type(key, other)),
        };
        match number {
            Some(number) => Ok(Some(number)),
            None => Err(self.failed(key, no_number(value))),
        }
    }

    /// A whole number that is at least `least`, which `name` is told about.
    pub fn count(&self, name: &str, key: &'static str, least: i64) -> Result<Option<usize>> {
        let Some(number) = self.whole(key)? else { return Ok(None) };
        if number > i64::from(i32::MAX) {
            return Err(self.failed(
                key,
                refused(format!("Numeric value ({number}) out of range of int (-2147483648 - 2147483647)")),
            ));
        }
        if number < least {
            let bound = match least {
                1 => "greater than 0".into(),
                least => format!("greater than or equal to {least}"),
            };
            let reason = format!("[{key}] must be {bound}. Found [{number}] in [{name}]");
            return Err(self.failed(key, refused(reason)));
        }
        Ok(Some(number as usize))
    }

    pub fn array(&self, key: &'static str) -> Result<Option<&'a Vec<Value>>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Array(list)) => Ok(Some(list)),
            Some(other) => Err(self.wrong_type(key, other)),
        }
    }

    /// The same where a single one of what the list takes stands for a list
    /// of one.
    pub fn array_or_one(&self, key: &'static str, is_one: fn(&Value) -> bool) -> Result<Option<&'a [Value]>> {
        match self.get(key) {
            Some(one) if is_one(one) => Ok(Some(std::slice::from_ref(one))),
            _ => Ok(self.array(key)?.map(Vec::as_slice)),
        }
    }

    pub fn numbers(&self, key: &'static str) -> Result<Option<Vec<f64>>> {
        let Some(list) = self.array(key)? else { return Ok(None) };
        let numbers = list.iter().map(|value| match value {
            Value::Number(number) => number.as_f64().ok_or_else(|| self.failed(key, no_number(value))),
            Value::String(text) => text.parse().map_err(|_| self.failed(key, no_number(value))),
            other => Err(self.wrong_type(key, other)),
        });
        numbers.collect::<Result<Vec<_>>>().map(Some)
    }

    /// The options in the object under `key`.
    pub fn object(&self, key: &'static str) -> Result<Option<Options<'a>>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Object(map)) => Ok(Some(Options::new(key, map))),
            Some(other) => Err(self.wrong_type(key, other)),
        }
    }

    pub fn script(&self, key: &'static str) -> Result<Option<Asked>> {
        self.known.borrow_mut().push(key);
        let script = self.map.get(key).map(|script| Asked::read_field(self.kind, key, script));
        Ok(script.transpose()?)
    }

    /// The parameters of scripts.
    pub fn params(&self) -> Result<Option<&'a Value>> {
        match self.get("params") {
            Some(other) if !other.is_object() => Err(self.wrong_type("params", other)),
            params => Ok(params),
        }
    }

    /// Text that has to be there.
    pub fn required(&self, key: &'static str) -> Result<&'a str> {
        self.text(key)?.ok_or_else(|| self.lacks(key))
    }

    pub fn lacks(&self, key: &str) -> Error {
        refused(format!("Required [{key}]"))
    }

    /// Refuses whatever nobody asked for.
    pub fn done(self) -> Result<()> {
        if self.all_known.get() {
            return Ok(());
        }
        let nullable = self.nullable.borrow();
        for (key, value) in self.map {
            if value.is_null() && !nullable.contains(&key.as_str()) {
                return Err(self.wrong_type(key, value));
            }
        }
        let known = self.known.borrow();
        let Some(unknown) = self.map.keys().find(|key| !known.contains(&key.as_str())) else {
            return Ok(());
        };
        let hint = match closest(unknown, known.iter().copied()) {
            Some(meant) => format!(" did you mean [{meant}]?"),
            None => String::new(),
        };
        let reason = format!("[{}] unknown field [{unknown}]{hint}", self.kind);
        Err(Problem::bad("x_content_parse_exception", reason).into())
    }
}

/// The error for something that should be a number.
pub(crate) fn no_number(value: &Value) -> Error {
    let reason = format!("For input string: \"{}\"", java_text(value));
    Problem::bad("number_format_exception", reason).into()
}
