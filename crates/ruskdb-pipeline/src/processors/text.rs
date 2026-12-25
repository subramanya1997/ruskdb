//! Processors that turn texts into others.

use ruskdb_common::Problem;
use ruskdb_extract::{Expression, Failed as Refused, Html, Replacement, decode_form, parse_bytes};

use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::{Document, LARGEST, not_castable};
use crate::error::{Result, illegal, thrown};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Field;
use crate::value::Value;

/// Replaces a text, or every text in a list.
#[derive(Debug)]
struct Rewrite {
    field: Field,
    target: Option<Field>,
    ignore_missing: bool,
    how: How,
}

#[derive(Debug)]
enum How {
    Bytes,
    Lowercase,
    Uppercase,
    Trim,
    WithoutHtml,
    UrlDecoded,
    Replaced(Box<Expression>, Replacement),
}

fn rewrite(options: &mut Options, how: How) -> Made {
    let field = Field::plain(&options.text("field")?);
    let target = options.text_if_any("target_field")?.map(|target| Field::plain(&target));
    let ignore_missing = options.flag("ignore_missing", false)?;
    Ok(Box::new(Rewrite { field, target, ignore_missing, how }))
}

pub fn bytes(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::Bytes)
}

pub fn lowercase(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::Lowercase)
}

pub fn uppercase(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::Uppercase)
}

pub fn trim(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::Trim)
}

pub fn html_strip(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::WithoutHtml)
}

pub fn urldecode(options: &mut Options, _: &mut Making) -> Made {
    rewrite(options, How::UrlDecoded)
}

pub fn gsub(options: &mut Options, making: &mut Making) -> Made {
    let pattern = options.text("pattern")?;
    let replacement = options.text("replacement")?;
    let expression = making
        .expression(&pattern)?
        .map_err(|why| wrong("pattern", format!("Invalid regex pattern. {why}")))?;
    rewrite(options, How::Replaced(Box::new(expression), Replacement::new(replacement)))
}

/// `String.trim`: without spaces and control characters around it.
pub fn trimmed(text: &str) -> &str {
    text.trim_matches(|c| c <= ' ')
}

/// What to say if an expression ran for too long.
pub fn took_too_long() -> Problem {
    illegal("the expression takes too many steps on this text")
}

impl How {
    fn apply(&self, text: &str) -> Result<Value> {
        Ok(Value::Str(match self {
            How::Bytes => return parse_bytes(text).map(Value::Long),
            How::Lowercase => text.to_lowercase(),
            How::Uppercase => text.to_uppercase(),
            How::Trim => trimmed(text).to_string(),
            // What has no tags is no HTML, whatever entities it has.
            How::WithoutHtml if text.contains('<') && text.contains('>') => Html::strip(text),
            How::WithoutHtml => text.to_string(),
            How::UrlDecoded => decode_form(text)?,
            How::Replaced(expression, with) => {
                let replaced = expression.replace_all(text, with, LARGEST);
                replaced.map_err(|why| match why {
                    Refused::TooManySteps => took_too_long(),
                    Refused::TooLong => illegal("the text would become too long"),
                    Refused::NoGroup(group) => {
                        thrown("index_out_of_bounds_exception", format!("No group {group}"))
                    }
                    Refused::Replacement(why) => illegal(why),
                })?
            }
            .into_owned(),
        }))
    }

    fn apply_to(&self, path: &Path, value: &Value, run: &mut Run) -> Result<Value> {
        let items = match value {
            Value::Str(text) => return self.apply(text),
            Value::List(items) => items,
            other => return Err(not_castable(path, other, "java.lang.String")),
        };
        let each = |item: &Value| match item {
            Value::Str(text) => {
                run.check()?;
                self.apply(text)
            }
            Value::Null => {
                let reason = format!("there is a null in list field [{}]", path.text);
                Err(thrown("null_pointer_exception", reason))
            }
            other => Err(illegal(format!(
                "value [{}] of type [{}] in list field [{}] cannot be cast to [java.lang.String]",
                other.show(),
                other.class(),
                path.text
            ))),
        };
        items.iter().map(each).collect::<Result<_>>().map(Value::List)
    }
}

impl Processor for Rewrite {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let path = self.field.path(document)?;
        let value = match document.get(&path) {
            Ok(Value::Null) if self.ignore_missing => return Ok(Flow::Next),
            Ok(Value::Null) => {
                return Err(illegal(format!("field [{}] is null, cannot process it.", path.text)).into());
            }
            Ok(value) => value,
            Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Err(why) => return Err(why.into()),
        };
        let value = self.how.apply_to(&path, value, run)?;
        match &self.target {
            Some(target) => document.set(&*target.path(document)?, value)?,
            None => document.set(&path, value)?,
        }
        Ok(Flow::Next)
    }
}
