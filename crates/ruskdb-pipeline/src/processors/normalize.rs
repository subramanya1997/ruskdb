//! Gives documents the shape that OpenTelemetry has for log records.

use super::{Made, Processor};
use crate::config::Options;
use crate::document::{Document, merge_into};
use crate::error::Result;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::{Map, Value, read_first};

const TIMESTAMP: &str = "@timestamp";

/// Fields that tell where a record comes from, rather than what happened.
const OF_RESOURCE: &[&str] = &[
    "agent.build.original",
    "agent.ephemeral_id",
    "agent.id",
    "agent.name",
    "agent.type",
    "agent.version",
    "cloud.account.id",
    "cloud.availability_zone",
    "cloud.provider",
    "cloud.region",
    "cloud.service.name",
    "container.id",
    "container.image.hash.all",
    "container.image.name",
    "container.image.tag",
    "container.name",
    "container.runtime",
    "device.id",
    "device.manufacturer",
    "device.model.identifier",
    "device.model.name",
    "faas.name",
    "faas.version",
    "host.architecture",
    "host.id",
    "host.ip",
    "host.mac",
    "host.name",
    "host.type",
    "process.args",
    "process.command_line",
    "process.executable",
    "process.pid",
    "service.environment",
    "service.name",
    "service.node.name",
    "service.version",
    "user_agent.original",
];

/// Fields that have another name there.
const RENAMED: [(&str, &str, &str); 3] =
    [("span", "id", "span_id"), ("trace", "id", "trace_id"), ("log", "level", "severity_text")];

#[derive(Debug)]
struct Normalize;

pub fn normalize(_: &mut Options, _: &mut Making) -> Made {
    Ok(Box::new(Normalize))
}

impl Processor for Normalize {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        if !is_shaped(document.source()) {
            document.rewrite(shape)?;
        }
        Ok(Flow::Next)
    }
}

/// Whether a document has the shape already.
fn is_shaped(source: &Map) -> bool {
    let is_map = |value: &Value| matches!(value, Value::Map(_));
    let fits = |holder: &Map, key: &str, fits: &dyn Fn(&Value) -> bool| {
        holder.get(key).is_none_or(|value| value.is_null() || fits(value))
    };
    let body = source.get("body").and_then(Value::as_map);
    source
        .get("resource")
        .and_then(Value::as_map)
        .is_some_and(|resource| fits(resource, "attributes", &is_map))
        && ["scope", "attributes", "body"].iter().all(|key| fits(source, key, &is_map))
        && body.is_none_or(|body| {
            fits(body, "text", &|text| text.as_str().is_some())
                && fits(body, "structured", &|data| data.as_str().is_none())
        })
}

/// The object that a message is, if it is one as JSON.
fn object_in(message: &str) -> Option<Map> {
    if !message.trim_ascii_start().starts_with('{') {
        return None;
    }
    match read_first(message, true) {
        Ok((Value::Map(object), "")) => Some(object),
        _ => None,
    }
}

fn shape(mut source: Map) -> Map {
    let mut body = Map::new();
    if let Some(object) = source.get("message").and_then(Value::as_str).and_then(object_in) {
        source.shift_remove("message");
        // With a time it is a whole record of its own.
        if object.contains_key(TIMESTAMP) {
            merge_into(&mut source, object);
        } else {
            body.insert("structured".into(), Value::Map(object));
        }
    }
    if let Some(message) = source.shift_remove("message") {
        body.insert("text".into(), message);
    }
    let mut shaped = Map::new();
    if let Some(time) = source.shift_remove(TIMESTAMP) {
        shaped.insert(TIMESTAMP.into(), time);
    }
    for (holder, key, name) in RENAMED {
        let inside = match source.get_mut(holder) {
            Some(Value::Map(members)) => members.shift_remove(key),
            _ => None,
        };
        if let Some(value) = inside.or_else(|| source.shift_remove(&format!("{holder}.{key}"))) {
            shaped.insert(name.into(), value);
        }
    }
    if !body.is_empty() {
        shaped.insert("body".into(), Value::Map(body));
    }
    let (mut attributes, mut of_resource) = (Map::new(), Map::new());
    flatten(source, "", &mut |name, value| {
        let to = if OF_RESOURCE.contains(&name.as_str()) { &mut of_resource } else { &mut attributes };
        to.insert(name, value);
    });
    shaped.insert("attributes".into(), Value::Map(attributes));
    let resource = Map::from([("attributes".to_string(), Value::Map(of_resource))]);
    shaped.insert("resource".into(), Value::Map(resource));
    shaped
}

/// Calls everything that is not an object by its path. What is empty is left
/// out.
fn flatten(map: Map, path: &str, add: &mut impl FnMut(String, Value)) {
    for (key, value) in map {
        let name = if path.is_empty() { key } else { format!("{path}.{key}") };
        match value {
            Value::Map(inner) => flatten(inner, &name, add),
            value => add(name, value),
        }
    }
}
