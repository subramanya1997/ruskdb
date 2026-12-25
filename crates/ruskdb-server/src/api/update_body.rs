//! The body of an update, on its own or as a line of a bulk request.

use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_ingest::{Action, DocInput, Scripted, Update, Upsert};
use ruskdb_script::Asked;
use serde_json::Value;
use serde_json::value::RawValue;

use super::bulk::token;
use super::documents::Source;
use super::options::hint;

const PARSER: &str = "UpdateRequest";

const OPTIONS: &[&str] = &[
    "script",
    "scripted_upsert",
    "upsert",
    "doc",
    "doc_as_upsert",
    "detect_noop",
    "_source",
    "if_seq_no",
    "if_primary_term",
];

pub(super) struct UpdateBody {
    pub input: DocInput,
    /// What it leaves out that it must not, or has that it must not.
    pub problems: Vec<String>,
    /// How much to return of the document it leaves.
    pub source: Source,
    /// Options about the condition, which may be given here too.
    pub condition: Vec<(String, String)>,
}

fn malformed(reason: String) -> Problem {
    Problem::bad("x_content_parse_exception", reason)
}

fn parse(json: &str) -> Result<Value, Problem> {
    serde_json::from_str(json).map_err(|e| malformed(format!("malformed update: {e}")))
}

/// One of the members of the body.
struct Member<'a> {
    name: &'a str,
    json: &'a str,
}

impl Member<'_> {
    fn unfit(&self) -> Result<Problem> {
        let token = token(&parse(self.json)?);
        Ok(malformed(format!("[{PARSER}] {} doesn't support values of type: {token}", self.name)))
    }

    /// The document it holds, as it was written.
    fn document(&self) -> Result<String> {
        if self.json.starts_with('{') { Ok(self.json.to_string()) } else { Err(self.unfit()?.into()) }
    }

    fn flag(&self) -> Result<bool> {
        let text = match parse(self.json)? {
            Value::Bool(flag) => return Ok(flag),
            Value::String(text) => text,
            _ => return Err(self.unfit()?.into()),
        };
        text.parse().map_err(|_| {
            let reason = format!("Failed to parse value [{text}] as only [true] or [false] are allowed.");
            let cause = Problem::bad("illegal_argument_exception", reason);
            malformed(format!("[{PARSER}] failed to parse field [{}]", self.name)).because(cause).into()
        })
    }

    fn source(&self) -> Result<Source> {
        match parse(self.json)? {
            Value::Null | Value::Number(_) => Err(self.unfit()?.into()),
            wanted => Source::from_json(&wanted),
        }
    }

    fn number(&self) -> Result<String> {
        match parse(self.json)? {
            Value::Number(number) => Ok(number.to_string()),
            Value::String(text) => Ok(text),
            _ => Err(self.unfit()?.into()),
        }
    }
}

/// Parses the body of an update. It has the last word on how much of the
/// document to return; what was said elsewhere is `source`.
pub(super) fn parse_update(id: String, body: &str, source: Option<Source>) -> Result<UpdateBody> {
    let body = match body.trim_ascii() {
        "" => HashMap::new(),
        body => serde_json::from_str::<HashMap<String, &RawValue>>(body).or_else(|_| {
            let body = parse(body)?;
            Err(malformed(format!("[{PARSER}] Expected START_OBJECT but was: {}", token(&body))))
        })?,
    };
    let mut source = source.unwrap_or(Source::Nothing);
    let (mut doc, mut upsert, mut script) = (None, None, None);
    let (mut doc_as_upsert, mut scripted_upsert, mut detect_noop) = (false, false, true);
    let mut condition = Vec::new();
    for (name, value) in &body {
        let member = Member { name, json: value.get() };
        match name.as_str() {
            "doc" => doc = Some(member.document()?),
            "upsert" => upsert = Some(member.document()?),
            "doc_as_upsert" => doc_as_upsert = member.flag()?,
            "scripted_upsert" => scripted_upsert = member.flag()?,
            "detect_noop" => detect_noop = member.flag()?,
            "_source" => source = member.source()?,
            "script" => script = Some(Asked::read_field(PARSER, name, &parse(member.json)?)?),
            "if_seq_no" | "if_primary_term" => condition.push((name.clone(), member.number()?)),
            other => {
                let reason = format!("[{PARSER}] unknown field [{other}]{}", hint(other, OPTIONS));
                return Err(malformed(reason).into());
            }
        }
    }
    let problems = [
        (doc.is_none() && script.is_none(), "script or doc is missing"),
        (doc.is_some() && script.is_some(), "can't provide both script and doc"),
        (doc.is_none() && doc_as_upsert, "doc must be specified if doc_as_upsert is enabled"),
    ];
    let problems = problems.into_iter().filter(|(wrong, _)| *wrong).map(|(_, why)| why.to_string()).collect();
    let upsert = match upsert {
        _ if doc_as_upsert => Upsert::Changes,
        Some(document) => Upsert::Document(document),
        None => Upsert::No,
    };
    // The stored scripts are looked up later, if the script is one of them.
    let script = script.map(|script| Scripted { script, stored: Arc::default(), on_insert: scripted_upsert });
    let update =
        Update { script, upsert, detect_noop, return_source: source.is_wanted(), ..Update::default() };
    let (raw, action) = (doc.unwrap_or_default(), Action::Update(update.into()));
    let input = DocInput { id: Some(id), raw, action, ..Default::default() };
    Ok(UpdateBody { input, problems, source, condition })
}
