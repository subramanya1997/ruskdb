//! Processors that make lists, add to them and put them in order.

use std::cmp::Ordering;

use ruskdb_common::Problem;
use ruskdb_extract::Expression;

use super::fields::{From, is_empty};
use super::text::took_too_long;
use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::{Document, not_castable};
use crate::error::{Result, class_cast, illegal, thrown};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Field;
use crate::value::Value;

#[derive(Debug)]
struct Append {
    field: Field,
    value: From,
    allow_duplicates: bool,
    ignore_empty: bool,
}

pub fn append(options: &mut Options, _: &mut Making) -> Made {
    let field = options.field("field")?;
    let value = From::new(options)?;
    let allow_duplicates = options.flag("allow_duplicates", true)?;
    let ignore_empty = options.flag("ignore_empty_values", false)?;
    Ok(Box::new(Append { field, value, allow_duplicates, ignore_empty }))
}

impl Processor for Append {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let path = self.field.path(document)?;
        let mut more = match self.value.get(document, self.ignore_empty)? {
            Value::List(items) => items,
            value => vec![value],
        };
        if self.ignore_empty {
            more.retain(|value| !is_empty(value));
            if more.is_empty() {
                return Ok(Flow::Next);
            }
        }
        document.append(&path, more, self.allow_duplicates)?;
        Ok(Flow::Next)
    }
}

/// What the processors here have in common: a field, and where to put what
/// they make of it.
#[derive(Debug)]
struct Between {
    field: Path,
    target: Path,
}

impl Between {
    fn new(options: &mut Options) -> Result<Between> {
        let field = options.text("field")?;
        let target = options.text_if_any("target_field")?;
        Ok(Between { target: Path::new(target.as_deref().unwrap_or(&field))?, field: Path::new(&field)? })
    }

    fn list<'d>(&self, document: &'d Document, verb: &str) -> Result<&'d Vec<Value>> {
        match document.get(&self.field)? {
            Value::List(items) => Ok(items),
            Value::Null => Err(illegal(format!("field [{}] is null, cannot {verb}.", self.field.text))),
            other => Err(not_castable(&self.field, other, "java.util.List")),
        }
    }
}

#[derive(Debug)]
struct Split {
    between: Between,
    separator: Result<Expression, String>,
    keep_empty: bool,
    ignore_missing: bool,
}

pub fn split(options: &mut Options, making: &mut Making) -> Made {
    let between = Between::new(options)?;
    let separator = making.expression(&options.text("separator")?)?;
    let keep_empty = options.flag("preserve_trailing", false)?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    Ok(Box::new(Split { between, separator, keep_empty, ignore_missing }))
}

impl Processor for Split {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let field = &self.between.field;
        let text = match document.get(field) {
            Ok(Value::Str(text)) => text,
            Ok(Value::Null) | Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Ok(Value::Null) => {
                return Err(illegal(format!("field [{}] is null, cannot split.", field.text)).into());
            }
            Ok(other) => return Err(not_castable(field, other, "java.lang.String").into()),
            Err(why) => return Err(why.into()),
        };
        let separator = self.separator.as_ref();
        let separator = separator.map_err(|why| Problem::bad("pattern_syntax_exception", why.clone()))?;
        let parts = separator.split(text, self.keep_empty).map_err(|_| took_too_long())?;
        let parts = parts.into_iter().map(Value::from).collect();
        document.set(&self.between.target, Value::List(parts))?;
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Join {
    between: Between,
    separator: String,
}

pub fn join(options: &mut Options, _: &mut Making) -> Made {
    let between = Between::new(options)?;
    Ok(Box::new(Join { between, separator: options.text("separator")? }))
}

impl Processor for Join {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let items = self.between.list(document, "join")?;
        let mut out = String::new();
        for (at, item) in items.iter().enumerate() {
            if item.is_null() {
                let reason = format!("there is a null in field [{}]", self.between.field.text);
                return Err(thrown("null_pointer_exception", reason).into());
            }
            if at > 0 {
                out.push_str(&self.separator);
            }
            if out.len() > crate::document::LARGEST {
                return Err(illegal("the text would become too long").into());
            }
            item.show_to(&mut out);
        }
        document.set(&self.between.target, out)?;
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Sort {
    between: Between,
    descending: bool,
}

pub fn sort(options: &mut Options, _: &mut Making) -> Made {
    let between = Between::new(options)?;
    let descending = match options.text_if_any("order")?.as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(other) => {
            let why = format!("Sort direction [{other}] not recognized. Valid values are: [asc, desc]");
            return Err(wrong("order", why));
        }
    };
    Ok(Box::new(Sort { between, descending }))
}

impl Processor for Sort {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let mut items = self.between.list(document, "sort")?.clone();
        if let Some(first) = items.first()
            && let Some(other) = items.iter().find(|item| !same_kind(first, item))
        {
            return Err(match (first, other) {
                (Value::Null, _) | (_, Value::Null) => {
                    let reason = format!("there is a null in field [{}]", self.between.field.text);
                    thrown("null_pointer_exception", reason)
                }
                (Value::Map(_) | Value::List(_), _) => class_cast(first.class(), "java.lang.Comparable"),
                _ => class_cast(other.class(), first.class()),
            }
            .into());
        }
        match self.descending {
            true => items.sort_by(|a, b| compare(b, a)),
            false => items.sort_by(compare),
        }
        document.set(&self.between.target, Value::List(items))?;
        Ok(Flow::Next)
    }
}

/// Whether Java can tell which of two values comes first.
fn same_kind(a: &Value, b: &Value) -> bool {
    !matches!(a, Value::Null | Value::Map(_) | Value::List(_))
        && std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Compares values of the same kind.
fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Long(a), Value::Long(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
        (Value::Double(a), Value::Double(b)) => a.total_cmp(b),
        (Value::Big(a), Value::Big(b)) => big(a).cmp(&big(b)),
        (Value::Str(a), Value::Str(b)) => a.encode_utf16().cmp(b.encode_utf16()),
        _ => Ordering::Equal,
    }
}

/// What the digits of whole numbers are ordered by.
fn big(digits: &str) -> (bool, i64, String) {
    match digits.strip_prefix('-') {
        // More digits are less, and so are larger ones.
        Some(digits) => {
            let turned = digits.bytes().map(|digit| char::from(b'0' + b'9' - digit)).collect();
            (false, -(digits.len() as i64), turned)
        }
        None => (true, digits.len() as i64, digits.to_string()),
    }
}
