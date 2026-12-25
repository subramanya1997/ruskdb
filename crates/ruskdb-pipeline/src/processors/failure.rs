//! `recover_failure_document`: makes the document again that a failure store
//! kept because it could not be written.

use super::{Made, Processor};
use crate::config::Options;
use crate::document::{Document, check_source};
use crate::error::{Result, class_cast, illegal, thrown};
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::{Map, Value};

#[derive(Debug)]
struct Recover;

pub fn recover(_: &mut Options, _: &mut Making) -> Made {
    Ok(Box::new(Recover))
}

/// Checks what the failure store wrote, and returns the metadata that the
/// document had, as far as they are known.
fn metadata(source: &Map) -> Result<Vec<(&'static str, String)>> {
    let missing = |field: &str| {
        illegal(format!("failure store document has unexpected structure, missing required [{field}] field"))
    };
    let document = source.get("document").ok_or_else(|| missing("document"))?;
    let document = document.as_map().filter(|document| document.contains_key("source"));
    let document = document.ok_or_else(|| missing("document.source"))?;
    if !source.contains_key("error") {
        return Err(missing("error"));
    }
    match &document["source"] {
        Value::Map(was) => check_source(was)?,
        Value::Null => return Err(thrown("null_pointer_exception", "[document.source] is null")),
        other => return Err(class_cast(other.class(), "java.util.Map")),
    }
    let mut meta = Vec::new();
    for (key, name) in [("index", "_index"), ("id", "_id"), ("routing", "_routing")] {
        match document.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Str(text)) => meta.push((name, text.clone())),
            Some(other) => return Err(class_cast(other.class(), "java.lang.String")),
        }
    }
    Ok(meta)
}

impl Processor for Recover {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let meta = metadata(document.source())?;
        let mut before = document.meta().clone();
        document.rewrite(|mut whole| {
            let was = match whole.get_mut("document") {
                Some(Value::Map(inner)) => inner.shift_remove("source"),
                _ => None,
            };
            before.extend(whole);
            match was {
                Some(Value::Map(was)) => was,
                _ => Map::new(),
            }
        })?;
        document.ingest.insert("pre_recovery".to_string(), Value::Map(before));
        for (name, value) in meta {
            document.set_meta(name, value.into())?;
        }
        Ok(Flow::Next)
    }
}
