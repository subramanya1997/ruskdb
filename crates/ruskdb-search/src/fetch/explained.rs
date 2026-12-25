//! How the score of a hit came about, in Elasticsearch's shape.

use ruskdb_common::{Error, Result};
use serde_json::{Value, json};
use tantivy::DocId;
use tantivy::query::Explanation;
use tantivy::schema::Schema;

use crate::describe::with_names;
use crate::response::single;

/// `doc` is the place of the document in its segment.
pub(crate) fn explained(explanation: &Explanation, schema: &Schema, doc: DocId) -> Result<Value> {
    // Its parts cannot be reached but by writing it.
    let text = serde_json::to_string(explanation).map_err(Error::internal)?;
    let node = serde_json::from_str(&text).map_err(Error::internal)?;
    Ok(Shaping { schema, doc }.shape(&node))
}

struct Shaping<'a> {
    schema: &'a Schema,
    doc: DocId,
}

fn description(node: &Value) -> &str {
    node["description"].as_str().unwrap_or_default()
}

fn details(node: &Value) -> &[Value] {
    node["details"].as_array().map_or(&[], Vec::as_slice)
}

/// The part that says how often words occur, if a score is made of nothing
/// else, and what it is multiplied with.
fn words(node: &Value, boost: f32) -> Option<(&Value, f32)> {
    match (description(node), details(node)) {
        ("Phrase Scorer", [only]) => words(only, boost),
        (text, [only]) => {
            let factor = text.strip_prefix("Boost x")?.strip_suffix(" of ...")?;
            words(only, boost * factor.parse::<f32>().ok()?)
        }
        (_, [factor, _, _]) if matches!(description(factor), "(K1+1)" | "k1 + 1") => {
            let factor = factor["value"].as_f64()? as f32;
            Some((node, boost * factor))
        }
        _ => None,
    }
}

/// How the scores of several clauses became one: added, or the best of them
/// with a share of the others or without.
fn combined(node: &Value) -> &'static str {
    let of = |node: &Value| node["value"].as_f64().unwrap_or_default();
    let (score, parts) = (of(node), details(node).iter().map(of));
    let is_it = |number: f64| (number - score).abs() <= score.abs() * 1e-5;
    match (is_it(parts.clone().sum()), is_it(parts.fold(0.0, f64::max))) {
        (true, _) => "sum of:",
        (_, true) => "max of:",
        _ => "max plus a share of the others of:",
    }
}

impl Shaping<'_> {
    fn shape(&self, node: &Value) -> Value {
        if let Some((words, boost)) = words(node, 1.0) {
            return self.of_words(&node["value"], words, boost);
        }
        let mut text = match description(node) {
            "AllQuery" => "*:*".to_string(),
            "BooleanClause. sum of ..." => combined(node).to_string(),
            text => with_names(text, self.schema),
        };
        for context in self.contexts(node) {
            text.push_str(&format!(" [{context}]"));
        }
        let details: Vec<Value> = details(node).iter().map(|node| self.shape(node)).collect();
        json!({ "value": node["value"], "description": text, "details": details })
    }

    fn contexts(&self, node: &Value) -> Vec<String> {
        let contexts = node["context"].as_array().into_iter().flatten().filter_map(Value::as_str);
        contexts.map(|context| with_names(context, self.schema)).collect()
    }

    fn of_words(&self, score: &Value, node: &Value, boost: f32) -> Value {
        let doc = self.doc;
        let contexts = self.contexts(node);
        let what = match contexts.iter().find_map(|context| context.strip_prefix("Term=")) {
            Some(term) => format!("weight({term} in {doc}) [PerFieldSimilarity], result of:"),
            None => format!("weight(of several words in {doc}) [PerFieldSimilarity], result of:"),
        };
        let (idf, tf) = (&details(node)[1], &details(node)[2]);
        let part = |node: &Value| json!({ "value": node["value"], "description": usual(description(node)), "details": [] });
        let whole = |node: &Value| {
            let mut out = part(node);
            out["details"] = details(node).iter().map(part).collect();
            out
        };
        let often = details(tf).first().and_then(|freq| freq["value"].as_f64()).unwrap_or_default() as f32;
        let boost = json!({ "value": single(boost), "description": "boost", "details": [] });
        let made = json!({
            "value": score,
            "description": format!("score(freq={often:?}), computed as boost * idf * tf from:"),
            "details": [boost, whole(idf), whole(tf)],
        });
        json!({ "value": score, "description": what, "details": [made] })
    }
}

/// The words that clients know for a part of such a score.
fn usual(text: &str) -> String {
    match text {
        "n, number of docs containing this term" => "n, number of documents containing term".into(),
        "N, total number of docs" => "N, total number of documents with field".into(),
        text if text.starts_with("idf, computed as") && !text.ends_with(':') => format!("{text} from:"),
        text if text.starts_with("freq / (") => format!("tf, computed as {text} from:"),
        text => text.into(),
    }
}
