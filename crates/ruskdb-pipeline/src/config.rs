//! Reads the options of processors and pipelines, and says what is wrong
//! with them the way Elasticsearch does.

use ruskdb_common::{Detail, Problem};
use ruskdb_script::Escape;

use crate::error::{Result, thrown};
use crate::template::{Field, Text};
use crate::value::{Map, Value};

/// Something wrong with a property.
#[cold]
pub fn wrong(property: &str, why: impl std::fmt::Display) -> Problem {
    Problem::bad("parse_exception", format!("[{property}] {why}")).with("property_name", property)
}

/// What Elasticsearch reports if a constructor of Java refuses something.
#[cold]
pub fn wrapped(class: &str, cause: Problem) -> Problem {
    thrown("exception", format!("{class}: {}", cause.reason)).because(cause)
}

#[cold]
pub fn wrapped_illegal(cause: Problem) -> Problem {
    wrapped("java.lang.IllegalArgumentException", cause)
}

/// Says which processor an error is about. That stands right behind the name
/// of the property.
#[cold]
pub fn about(mut problem: Problem, kind: &str, tag: Option<&str>) -> Problem {
    problem.details.retain(|(name, _)| name != "processor_type" && name != "processor_tag");
    let mut at = problem.details.iter().take_while(|(name, _)| name == "property_name").count();
    for (name, value) in [("processor_type", Some(kind)), ("processor_tag", tag)] {
        if let Some(value) = value {
            problem.details.insert(at, (name.to_string(), Detail::Value(value.into())));
            at += 1;
        }
    }
    problem
}

/// The options that nobody has asked for yet.
#[derive(Debug)]
pub struct Options(Map);

impl Options {
    pub fn new(options: Map) -> Self {
        // Null is as good as nothing.
        Self(options.into_iter().filter(|(_, value)| !value.is_null()).collect())
    }

    pub fn take(&mut self, name: &str) -> Option<Value> {
        self.0.shift_remove(name)
    }

    pub fn put(&mut self, name: &str, value: impl Into<Value>) {
        self.0.insert(name.to_string(), value.into());
    }

    pub fn needed(&mut self, name: &str) -> Result<Value> {
        self.take(name).ok_or_else(|| wrong(name, "required property is missing"))
    }

    pub fn text(&mut self, name: &str) -> Result<String> {
        self.needed(name).and_then(|value| as_text(name, value))
    }

    pub fn text_if_any(&mut self, name: &str) -> Result<Option<String>> {
        self.take(name).map(|value| as_text(name, value)).transpose()
    }

    pub fn flag(&mut self, name: &str, default: bool) -> Result<bool> {
        match self.take(name) {
            None => Ok(default),
            Some(Value::Bool(truth)) => Ok(truth),
            Some(other) => Err(not_a("boolean", name, &other)),
        }
    }

    pub fn int(&mut self, name: &str) -> Result<Option<i32>> {
        let Some(value) = self.take(name) else { return Ok(None) };
        let text = value.show();
        match text.parse() {
            Ok(number) => Ok(Some(number)),
            Err(_) => Err(wrong(name, format!("property cannot be converted to an int [{text}]"))),
        }
    }

    pub fn list(&mut self, name: &str) -> Result<Option<Vec<Value>>> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::List(items)) => Ok(Some(items)),
            Some(other) => Err(not_a("list", name, &other)),
        }
    }

    /// A list of texts. Something else in it is an error of the server, to
    /// go by its status.
    pub fn texts(&mut self, name: &str) -> Result<Option<Vec<String>>> {
        let items = self.list(name)?;
        items.map(|items| items.into_iter().map(only_text).collect()).transpose()
    }

    pub fn map(&mut self, name: &str) -> Result<Option<Map>> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::Map(map)) => Ok(Some(map)),
            Some(other) => Err(not_a("map", name, &other)),
        }
    }

    /// The name of a field with templates in it.
    pub fn field(&mut self, name: &str) -> Result<Field> {
        let text = self.text(name)?;
        Field::new(&text).map_err(|why| on_property(why, name))
    }

    /// A text with templates in it.
    pub fn template(&mut self, name: &str) -> Result<Text> {
        let text = self.text(name)?;
        Text::new(&text, Escape::Json).map_err(|why| on_property(why, name))
    }

    pub fn template_if_any(&mut self, name: &str) -> Result<Option<Text>> {
        let text = self.text_if_any(name)?;
        let read = |text: String| Text::new(&text, Escape::Json).map_err(|why| on_property(why, name));
        text.map(read).transpose()
    }

    /// What is left is not an option.
    pub fn finish(&self, what: impl std::fmt::Display) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = self.0.keys().map(String::as_str).collect();
        let names = names.join(", ");
        Err(Problem::bad(
            "parse_exception",
            format!("{what} doesn't support one or more provided configuration parameters [{names}]"),
        ))
    }

    /// All of it, for a processor that has a parser of its own.
    pub fn rest(&mut self) -> Map {
        std::mem::take(&mut self.0)
    }
}

fn on_property(mut problem: Problem, name: &str) -> Problem {
    problem.details.insert(0, ("property_name".to_string(), Detail::Value(name.into())));
    problem
}

fn as_text(name: &str, value: Value) -> Result<String> {
    match value {
        Value::Str(text) => Ok(text),
        other => Err(not_a("string", name, &other)),
    }
}

#[cold]
pub fn not_a(what: &str, name: &str, value: &Value) -> Problem {
    wrong(name, format!("property isn't a {what}, but of type [{}]", value.class()))
}

/// The items of a list that has to be of texts.
pub fn only_text(value: Value) -> Result<String> {
    match value {
        Value::Str(text) => Ok(text),
        other => {
            let cause = crate::error::class_cast(other.class(), "java.lang.String");
            Err(wrapped("java.lang.ClassCastException", cause))
        }
    }
}
