//! `reroute`: sends a document to another index, or to another data stream
//! named `<type>-<dataset>-<namespace>`.

use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::{Document, not_castable};
use crate::error::{Result, illegal};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Field;
use crate::value::{Map, Value};

/// The parts of the name of a data stream, and the fields that hold them.
const PARTS: [(&str, &str); 3] = [
    ("type", "data_stream.type"),
    ("dataset", "data_stream.dataset"),
    ("namespace", "data_stream.namespace"),
];
const EVENT_DATASET: &str = "event.dataset";

/// UTF-16 units that a part of the name can have.
const LONGEST: usize = 100;

/// A candidate for a part of the name.
#[derive(Debug)]
enum Choice {
    Text(String),
    Field { name: String, path: Field },
}

#[derive(Debug)]
enum Reroute {
    Index(String),
    /// The first candidate with a value, for each of `PARTS`.
    Stream([Vec<Choice>; 3]),
}

pub fn reroute(options: &mut Options, _: &mut Making) -> Made {
    let destination = options.text_if_any("destination")?;
    let mut choices = |at: usize| -> Result<Vec<Choice>> {
        let (option, field) = PARTS[at];
        let given = match options.take(option) {
            Some(Value::Str(text)) => vec![text],
            Some(other) => {
                options.put(option, other);
                options.texts(option)?.unwrap_or_default()
            }
            None => Vec::new(),
        };
        if destination.is_some() && !given.is_empty() {
            let why = "can only be set if type, dataset, and namespace are not set";
            return Err(wrong("destination", why));
        }
        match given.is_empty() {
            true => Ok(vec![Choice::field(field)]),
            false => given.into_iter().map(|text| Choice::new(option, text)).collect(),
        }
    };
    let stream = Reroute::Stream([choices(0)?, choices(1)?, choices(2)?]);
    Ok(Box::new(destination.map_or(stream, Reroute::Index)))
}

/// Makes a text fit to be the given part of the name.
fn fitting(part: &str, text: &str) -> String {
    let mut room = LONGEST;
    let units = text.chars().take_while(|c| {
        let fits = c.len_utf16() <= room;
        room = room.saturating_sub(c.len_utf16());
        fits
    });
    let fit = |c: char| match c {
        '-' if part == "namespace" => c,
        '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':' | '-' => '_',
        c => c,
    };
    units.map(fit).collect::<String>().to_lowercase()
}

impl Choice {
    fn new(option: &str, text: String) -> Result<Choice> {
        if text.contains("{{") || text.contains("}}") {
            let inner = |open: &str, close: &str| {
                let inner = text.strip_prefix(open)?.strip_suffix(close)?;
                (!inner.contains(['{', '}'])).then_some(inner)
            };
            let name = inner("{{{", "}}}").or_else(|| inner("{{", "}}"));
            let name =
                name.ok_or_else(|| wrong(option, format!("'{text}' is not a valid field reference")))?;
            return Ok(Choice::field(name.trim()));
        }
        if fitting(option, &text) != text {
            return Err(wrong(option, format!("'{text}' contains disallowed characters")));
        }
        Ok(Choice::Text(text))
    }

    fn field(name: &str) -> Choice {
        Choice::Field { name: name.to_string(), path: Field::plain(name) }
    }

    fn value(&self, part: &str, document: &Document) -> Result<Option<String>> {
        let (name, path) = match self {
            Choice::Text(text) => return Ok(Some(text.clone())),
            Choice::Field { name, path } => (name, path.path(document)?),
        };
        // Its dots may be part of the key.
        match document.find(&path).or_else(|| document.source().get(name)) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Str(text)) => Ok(Some(fitting(part, text))),
            Some(other) => Err(not_castable(&path, other, "java.lang.String")),
        }
    }
}

/// Writes a field, whether or not its dots are part of its key.
fn write(document: &mut Document, name: &str, value: &str) -> Result<()> {
    match document.source().contains_key(name) {
        true => document.add(Map::from([(name.to_string(), value.into())]), false),
        false => document.set(&Path::new(name)?, value),
    }
}

impl Processor for Reroute {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let choices = match self {
            Reroute::Index(name) => {
                document.reroute(name)?;
                return Ok(Flow::Next);
            }
            Reroute::Stream(choices) => choices,
        };
        let index = document.meta_text("_index").unwrap_or_default().to_string();
        let mut now = index.splitn(3, '-');
        let (Some(kind), Some(dataset), Some(namespace)) = (now.next(), now.next(), now.next()) else {
            let reason = format!(
                "invalid data stream name: [{index}]; must follow naming scheme <type>-<dataset>-<namespace>"
            );
            return Err(illegal(reason).into());
        };
        let mut parts = [kind, dataset, namespace].map(str::to_string);
        for ((choices, (part, _)), value) in choices.iter().zip(PARTS).zip(&mut parts) {
            for choice in choices {
                if let Some(found) = choice.value(part, document)? {
                    *value = found;
                    break;
                }
            }
        }
        document.reroute(&parts.join("-"))?;
        for ((_, field), value) in PARTS.iter().zip(&parts) {
            write(document, field, value)?;
        }
        let is_there = document.source().contains_key(EVENT_DATASET);
        if is_there || document.has(&Path::new(EVENT_DATASET)?) {
            write(document, EVENT_DATASET, &parts[1])?;
        }
        Ok(Flow::Next)
    }
}
