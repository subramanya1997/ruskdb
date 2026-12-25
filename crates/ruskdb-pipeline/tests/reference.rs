//! Compares processors with what an Elasticsearch 9.6 server answered.
//!
//! `data/processors.jsonl` has one JSON array per line: the configuration
//! of a pipeline, a document, and the document that the server made of it in
//! a simulation, with its index, or else the kind of the error. The inputs
//! were made up for this. Where the two are known to differ, the lines were
//! left out.
//!
//! `data/log-lines.jsonl` has the name of a grok pattern, the mode for the
//! names of fields, a line, and what the server found in it. The lines were
//! written for this after the formats of the programs.

use std::path::Path;
use std::sync::Arc;

use ruskdb_common::Problem;
use ruskdb_pipeline::{Document, Map, Pipeline, Pipelines, Run, Value, read, write_map};
use serde_json::json;

struct NoOthers;

impl Pipelines for NoOthers {
    fn find(&self, _id: &str) -> Result<Option<Arc<Pipeline>>, Problem> {
        Ok(None)
    }
}

fn outcome(config: &Map, source: Map) -> Result<serde_json::Value, String> {
    let kind = |why: Problem| why.kind.to_string();
    let scripts = Default::default();
    let pipeline = Pipeline::new("_simulate_pipeline", config, &scripts).map_err(kind)?;
    let mut document = Document::new("pl-x", Some("1"), source).map_err(kind)?;
    let run = Run::new(&NoOthers, &scripts).pipeline(&pipeline, &mut document);
    run.map_err(kind)?;
    let mut json = String::new();
    write_map(document.source(), &mut json);
    let source: serde_json::Value = serde_json::from_str(&json).unwrap();
    Ok(json!([document.meta_text("_index"), source]))
}

fn data(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

#[test]
fn processors_do_the_same() {
    let lines = data("processors.jsonl");
    let mut wrong = Vec::new();
    for line in lines.lines() {
        let Ok(Value::List(parts)) = read(line) else { panic!("{line}") };
        let [Value::Map(config), Value::Map(source), expected] = &parts[..] else { panic!("{line}") };
        let expected: serde_json::Value = serde_json::from_str(&expected.to_json()).unwrap();
        let ours = outcome(config, source.clone()).unwrap_or_else(serde_json::Value::from);
        if ours != expected {
            wrong.push(format!("{line}\n    {ours}"));
        }
    }
    assert!(lines.lines().count() > 400);
    let shown = wrong.iter().take(20).cloned().collect::<Vec<_>>().join("\n");
    assert!(wrong.is_empty(), "{} lines differ:\n{shown}", wrong.len());
}

#[test]
fn log_lines_are_taken_apart_the_same() {
    let lines = data("log-lines.jsonl");
    let mut wrong = Vec::new();
    for line in lines.lines() {
        let [name, mode, text, mut expected] = serde_json::from_str::<[serde_json::Value; 4]>(line).unwrap();
        expected["m"] = text.clone();
        let pattern = format!("%{{{}:whole}}", name.as_str().unwrap());
        let grok = json!({ "field": "m", "patterns": [pattern], "ecs_compatibility": mode });
        let config = json!({ "processors": [{ "grok": grok }] }).to_string();
        let (Ok(Value::Map(config)), Ok(Value::Map(source))) =
            (read(&config), read(&json!({ "m": text }).to_string()))
        else {
            panic!("{line}")
        };
        let ours = outcome(&config, source);
        if ours.as_ref().ok().map(|found| &found[1]) != Some(&expected) {
            wrong.push(format!("{line}\n    {ours:?}"));
        }
    }
    assert!(lines.lines().count() > 400);
    let shown = wrong.iter().take(20).cloned().collect::<Vec<_>>().join("\n");
    assert!(wrong.is_empty(), "{} lines differ:\n{shown}", wrong.len());
}
