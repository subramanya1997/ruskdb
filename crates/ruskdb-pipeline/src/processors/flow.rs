//! Processors that decide what is done: others, a script, or nothing more.

use std::sync::Arc;

use ruskdb_script::{Asked, Context};

use super::{Made, Processor};
use crate::config::Options;
use crate::document::Document;
use crate::error::{Result, illegal, thrown};
use crate::path::Path;
use crate::pipeline::{Making, Step};
use crate::run::{Failed, Flow, Run};
use crate::template::Text;
use crate::value::{Map, Value};

/// Leaves a document out.
#[derive(Debug)]
struct Drop;

pub fn drop(_: &mut Options, _: &mut Making) -> Made {
    Ok(Box::new(Drop))
}

impl Processor for Drop {
    fn run(&self, _: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        Ok(Flow::Drop)
    }
}

/// Leaves the pipeline.
#[derive(Debug)]
struct Terminate;

pub fn terminate(_: &mut Options, _: &mut Making) -> Made {
    Ok(Box::new(Terminate))
}

impl Processor for Terminate {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        document.terminated = true;
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Fail(Text);

pub fn fail(options: &mut Options, _: &mut Making) -> Made {
    Ok(Box::new(Fail(options.template("message")?)))
}

impl Processor for Fail {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        Err(thrown("fail_processor_exception", self.0.render(document)?).into())
    }
}

#[derive(Debug)]
struct Script(Arc<Asked>);

pub fn script(options: &mut Options, making: &mut Making) -> Made {
    let asked = making.script(&Value::Map(options.rest()), Context::Ingest)?;
    Ok(Box::new(Script(Arc::new(asked))))
}

impl Processor for Script {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        run.script(&self.0, document)?;
        Ok(Flow::Next)
    }
}

/// Runs another pipeline.
#[derive(Debug)]
struct Call {
    name: Text,
    ignore_missing: bool,
}

pub fn pipeline(options: &mut Options, _: &mut Making) -> Made {
    let name = options.template("name")?;
    let ignore_missing = options.flag("ignore_missing_pipeline", false)?;
    Ok(Box::new(Call { name, ignore_missing }))
}

impl Processor for Call {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let name = self.name.render(document)?;
        let done = if run.may_run(&name)? { run.named(&name, document)? } else { None };
        let reason = || format!("Pipeline processor configured for non-existent pipeline [{name}]");
        match done {
            Some(flow) => Ok(flow),
            None if self.ignore_missing => {
                run.excuse(illegal(reason()), document)?;
                Ok(Flow::Next)
            }
            None if run.is_watched() => Err(illegal(reason()).into()),
            None => Err(thrown("illegal_state_exception", reason()).into()),
        }
    }

    fn calls(&self) -> Option<String> {
        Some(self.name.render(&Document::default()).unwrap_or_default())
    }
}

/// Runs a processor for every element of a list or member of an object,
/// which it finds as `_ingest._value`, and the key as `_ingest._key`.
#[derive(Debug)]
struct ForEach {
    field: Path,
    step: Step,
    ignore_missing: bool,
}

pub fn foreach(options: &mut Options, making: &mut Making) -> Made {
    let field = options.text("field")?;
    let step = options.needed("processor")?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let step = making.only_step("processor", step)?;
    Ok(Box::new(ForEach { field: Path::new(&field)?, step, ignore_missing }))
}

const VALUE: &str = "_value";
const KEY: &str = "_key";

impl ForEach {
    /// Runs the processor for one value and returns what became of it.
    fn one(&self, value: Value, document: &mut Document, run: &mut Run) -> Result<Value> {
        document.ingest.insert(VALUE.to_string(), value);
        // What went wrong went wrong here, to those who handle it.
        let flow = run.unseen(|run| run.step(&self.step, document)).map_err(|failed| failed.problem)?;
        if flow == Flow::Drop {
            let reason = "a document cannot be dropped for one of the values in it";
            return Err(thrown("null_pointer_exception", reason));
        }
        Ok(document.ingest.get_mut(VALUE).map(std::mem::take).unwrap_or_default())
    }

    fn all(&self, values: Value, document: &mut Document, run: &mut Run) -> Result<Value> {
        let mut size = 0;
        let mut charge = |value: &Value| {
            size += value.weight();
            match size > crate::document::LARGEST {
                true => Err(illegal("the values would take too much room")),
                false => Ok(()),
            }
        };
        match values {
            Value::List(items) => {
                let mut done = Vec::with_capacity(items.len());
                for item in items {
                    let item = self.one(item, document, run)?;
                    charge(&item)?;
                    done.push(item);
                }
                Ok(Value::List(done))
            }
            Value::Map(members) => {
                let before = document.ingest.get(KEY).cloned();
                let mut done = Map::new();
                for (key, value) in members {
                    document.ingest.insert(KEY.to_string(), Value::Str(key));
                    let value = self.one(value, document, run)?;
                    charge(&value)?;
                    // The processor may have given it another name.
                    let key = document.ingest.get(KEY).map(Value::show).unwrap_or_default();
                    done.insert(key, value);
                }
                document.ingest.insert(KEY.to_string(), before.unwrap_or_default());
                Ok(Value::Map(done))
            }
            other => Err(illegal(format!(
                "field [{}] of type [{}] cannot be cast to a list or map",
                self.field.text,
                other.class()
            ))),
        }
    }
}

impl Processor for ForEach {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let values = match document.get(&self.field) {
            Ok(Value::Null) | Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Ok(Value::Null) => {
                let reason = format!("field [{}] is null, cannot loop over its elements.", self.field.text);
                return Err(illegal(reason).into());
            }
            Ok(values) => values.clone(),
            Err(why) => return Err(why.into()),
        };
        let before = document.ingest.get(VALUE).cloned();
        let done = self.all(values, document, run);
        if done.is_ok() || before.is_some() {
            document.ingest.insert(VALUE.to_string(), before.unwrap_or_default());
        }
        document.set(&self.field, done?)?;
        Ok(Flow::Next)
    }
}
