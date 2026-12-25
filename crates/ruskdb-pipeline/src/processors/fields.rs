//! Processors that set, move and take away fields.

use ruskdb_script::Escape;

use super::{Made, Processor};
use crate::config::{Options, only_text, wrong};
use crate::document::Document;
use crate::error::{Result, illegal};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::{Field, Source, Text};
use crate::value::Value;

/// Where a value comes from: the configuration or another field.
#[derive(Debug)]
pub enum From {
    Value(Source),
    Field(Field),
}

impl From {
    /// Reads `value` and `copy_from`, of which one has to be there.
    pub fn new(options: &mut Options) -> Result<From> {
        let how = match options.text_if_any("media_type")?.as_deref() {
            None | Some("application/json") => Escape::Json,
            Some("text/plain") => Escape::Nothing,
            Some("application/x-www-form-urlencoded") => Escape::Url,
            Some(other) => {
                let why = format!("property does not contain a supported media type [{other}]");
                return Err(wrong("media_type", why));
            }
        };
        let copied = options.text_if_any("copy_from")?;
        match (copied, options.take("value")) {
            (Some(_), Some(_)) => {
                Err(wrong("copy_from", "cannot set both `copy_from` and `value` in the same processor"))
            }
            (Some(field), None) => Field::new(&field).map(From::Field),
            (None, Some(value)) => Source::new(&value, how).map(From::Value),
            (None, None) => Err(wrong("value", "required property is missing")),
        }
    }

    /// Whether it is the same for every document.
    pub fn is_fixed(&self) -> bool {
        matches!(self, From::Value(Source::Fixed(_)))
    }

    /// The value. A missing field is as good as null if that is allowed.
    pub fn get(&self, document: &Document, ignore_missing: bool) -> Result<Value> {
        match self {
            From::Value(source) => source.value(document),
            From::Field(field) => {
                let path = field.path(document)?;
                match document.get(&path) {
                    Err(_) if ignore_missing => Ok(Value::Null),
                    value => value.cloned(),
                }
            }
        }
    }
}

/// Whether a value says nothing.
pub fn is_empty(value: &Value) -> bool {
    value.is_null() || value.as_str() == Some("")
}

#[derive(Debug)]
struct Set {
    field: Field,
    value: From,
    overrides: bool,
    ignore_empty: bool,
}

pub fn set(options: &mut Options, _: &mut Making) -> Made {
    let field = options.field("field")?;
    let value = From::new(options)?;
    let overrides = options.flag("override", true)?;
    let ignore_empty = options.flag("ignore_empty_value", false)?;
    Ok(Box::new(Set { field, value, overrides, ignore_empty }))
}

impl Processor for Set {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let path = self.field.path(document)?;
        if !self.overrides && document.find(&path).is_some() {
            return Ok(Flow::Next);
        }
        let value = self.value.get(document, self.ignore_empty)?;
        // What is written there as it is was meant, also if it is nothing.
        if !(self.ignore_empty && !self.value.is_fixed() && is_empty(&value)) {
            document.set(&path, value)?;
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
enum Remove {
    These { fields: Vec<Field>, ignore_missing: bool },
    AllBut(Vec<Text>),
}

pub fn remove(options: &mut Options, _: &mut Making) -> Made {
    let mut read = |name: &str| -> Result<Vec<String>> {
        match options.take(name) {
            None => Ok(Vec::new()),
            Some(Value::List(names)) => names.into_iter().map(only_text).collect(),
            Some(name) => Ok(vec![only_text(name)?]),
        }
    };
    let (fields, kept) = (read("field")?, read("keep")?);
    let ignore_missing = options.flag("ignore_missing", false)?;
    Ok(Box::new(match (fields.is_empty(), kept.is_empty()) {
        (true, true) => return Err(wrong("keep", "or [field] must be specified")),
        (false, false) => {
            return Err(wrong("keep", "and [field] cannot both be used in the same processor"));
        }
        (false, true) => {
            let fields = fields.iter().map(|name| Field::new(name)).collect::<Result<_>>()?;
            Remove::These { fields, ignore_missing }
        }
        (true, false) => {
            Remove::AllBut(kept.iter().map(|name| Text::new(name, Escape::Json)).collect::<Result<_>>()?)
        }
    }))
}

impl Processor for Remove {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        match self {
            Remove::AllBut(names) => {
                let names = names.iter().map(|name| name.render(document)).collect::<Result<Vec<_>>>()?;
                document.keep(&names);
            }
            Remove::These { fields, ignore_missing } => {
                for field in fields {
                    run.check()?;
                    let path = field.path(document)?;
                    if !ignore_missing || document.has(&path) {
                        document.remove(&path)?;
                    }
                }
            }
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Rename {
    field: Field,
    target: Field,
    ignore_missing: bool,
    overrides: bool,
}

pub fn rename(options: &mut Options, _: &mut Making) -> Made {
    let field = options.field("field")?;
    let target = options.field("target_field")?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let overrides = options.flag("override", false)?;
    Ok(Box::new(Rename { field, target, ignore_missing, overrides }))
}

impl Processor for Rename {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let path = self.field.path_if_any(document)?;
        let there = path.as_ref().map_or(Ok(false), |path| document.has_in_range(path))?;
        let Some(path) = path.as_ref().filter(|_| there) else {
            let name = path.map(|path| path.text.clone()).unwrap_or_default();
            return match self.ignore_missing {
                true => Ok(Flow::Next),
                false => Err(illegal(format!("field [{name}] doesn't exist")).into()),
            };
        };
        let target = self.target.path(document)?;
        if !self.overrides && document.has_in_range(&target)? {
            return Err(illegal(format!("field [{}] already exists", target.text)).into());
        }
        let value = document.remove(path)?;
        if let Err(why) = document.set(&target, value.clone()) {
            // The field goes back to where it was.
            document.set(path, value)?;
            return Err(why.into());
        }
        Ok(Flow::Next)
    }
}

/// Makes objects of a key with dots.
#[derive(Debug)]
struct DotExpander {
    /// None for all keys.
    field: Option<String>,
    /// The object that has the key, if it is not the document itself.
    inside: Option<Path>,
    overrides: bool,
}

pub fn dot_expander(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let why = match field.as_str() {
        "*" => None,
        field if !field.contains('.') => Some("field does not contain a dot and is not a wildcard"),
        field if field.starts_with('.') || field.ends_with('.') => {
            Some("Field can't start or end with a dot")
        }
        field if field.contains("..") => Some("No space between dots"),
        _ => None,
    };
    if let Some(why) = why {
        return Err(wrong("field", why));
    }
    let inside = options.text_if_any("path")?.map(|path| Path::new(&path)).transpose()?;
    let overrides = options.flag("override", false)?;
    Ok(Box::new(DotExpander { field: Some(field).filter(|field| field != "*"), inside, overrides }))
}

impl DotExpander {
    fn expand(&self, key: &str, document: &mut Document) -> Result<()> {
        let path = match &self.inside {
            None => Path::new(key)?,
            Some(inside) => Path::new(&format!("{}.{key}", inside.text))?,
        };
        if !document.members(self.inside.as_ref())?.contains_key(key) {
            return Ok(());
        }
        let below = self.inside.as_ref().map_or(0, Path::len);
        for end in below + 1..path.len() {
            match document.get(&path.until(end)) {
                Ok(Value::Map(_)) => {}
                Err(_) => break,
                Ok(_) => {
                    let parent = path.joined(below, end - 1);
                    return Err(illegal(format!(
                        "cannot expand [{key}], because [{parent}] is not an object field, but a value field"
                    )));
                }
            }
        }
        let value = document.take_member(self.inside.as_ref(), key)?;
        match document.has(&path) && !self.overrides {
            true => {
                let more = if let Value::List(items) = value { items } else { vec![value] };
                document.append(&path, more, true)
            }
            false => document.set(&path, value),
        }
    }
}

impl Processor for DotExpander {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let keys: Vec<String> = match &self.field {
            Some(field) => vec![field.clone()],
            None => document.members(self.inside.as_ref())?.keys().cloned().collect(),
        };
        let is_dotted = |key: &String| {
            key.contains('.') && !key.starts_with('.') && !key.ends_with('.') && !key.contains("..")
        };
        for key in keys.iter().filter(|key| is_dotted(key)) {
            run.check()?;
            self.expand(key, document)?;
        }
        Ok(Flow::Next)
    }
}
