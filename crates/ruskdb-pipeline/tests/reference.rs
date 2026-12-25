//! Compares processors with what an Elasticsearch 9.6 server answered.
//!
//! `data/processors.jsonl` has one JSON array per line: the configuration
//! of a pipeline, a document, and the document that the server made of it in
//! a simulation, with its index, or else the kind of the error. The inputs
//! were made up for this. Where the two are known to differ, the lines were
//! left out.

use std::path::Path;
use std::sync::Arc;

use ruskdb_common::Problem;
use ruskdb_pipeline::{Document, Map, Pipeline, Pipelines, Run, Value, read, write_map};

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
    Ok(serde_json::json!([document.meta_text("_index"), source]))
}

#[test]
fn processors_do_the_same() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/processors.jsonl");
    let lines = std::fs::read_to_string(path).unwrap();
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
