//! Putting several mappings on top of each other.

use std::collections::BTreeMap;

use ruskdb_common::{FieldMapping, Kind, Mapping};
use serde_json::{Map, Value};

/// Lays `new` over `old`. Unlike in an index that has documents, a field
/// takes the place of one of the same name, whatever that was. Objects are
/// combined.
pub fn overlay(old: &mut Mapping, new: Mapping) {
    overlay_fields(&mut old.properties, new.properties);
    for (option, value) in new.options {
        match (option.as_str(), old.options.get_mut(&option), value) {
            ("_meta", Some(old), value) => overlay_values(old, value),
            ("runtime", Some(Value::Object(old)), Value::Object(new)) => {
                for (name, field) in new {
                    match field {
                        Value::Null => old.remove(&name),
                        field => old.insert(name, field),
                    };
                }
            }
            ("dynamic_templates", Some(Value::Array(old)), Value::Array(new)) => {
                for template in new {
                    match old.iter_mut().find(|known| name_of(known) == name_of(&template)) {
                        Some(known) => *known = template,
                        None => old.push(template),
                    }
                }
            }
            (_, _, value) => {
                old.options.insert(option, value);
            }
        }
    }
}

fn overlay_fields(old: &mut BTreeMap<String, FieldMapping>, new: BTreeMap<String, FieldMapping>) {
    let is_object = |field: &FieldMapping| matches!(field.kind, Kind::Object | Kind::Nested);
    for (name, field) in new {
        match old.get_mut(&name) {
            Some(known) if is_object(known) && is_object(&field) => {
                // An object that is only mentioned stays nested.
                if field.kind == Kind::Nested {
                    known.kind = Kind::Nested;
                }
                known.options.extend(field.options);
                overlay_fields(&mut known.properties, field.properties);
            }
            _ => {
                old.insert(name, field);
            }
        }
    }
}

/// Adds the entries of `new` to `old`, in objects that both have too.
pub fn overlay_values(old: &mut Value, new: Value) {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            for (name, value) in new {
                match old.get_mut(&name) {
                    Some(known) => overlay_values(known, value),
                    None => {
                        old.insert(name, value);
                    }
                }
            }
        }
        (old, new) => *old = new,
    }
}

/// The name of an entry of a list like `[{"name": {...}}, ...]`.
fn name_of(entry: &Value) -> Option<&String> {
    match entry.as_object() {
        Some(entry) if entry.len() == 1 => entry.keys().next(),
        _ => None,
    }
}

/// How legacy templates go together: `defaults` only fills in what `content`
/// does not say, down to the options of a single field. Lists of named
/// entries are combined by name, the entries of `content` first; other lists
/// hold what is in either.
pub fn fill_in(content: &mut Map<String, Value>, defaults: &Map<String, Value>) {
    for (name, default) in defaults {
        match (content.get_mut(name), default) {
            (None, default) => {
                content.insert(name.clone(), default.clone());
            }
            (Some(Value::Object(content)), Value::Object(defaults)) => fill_in(content, defaults),
            (Some(Value::Array(content)), Value::Array(defaults)) => fill_in_list(content, defaults),
            _ => {}
        }
    }
}

fn fill_in_list(content: &mut Vec<Value>, defaults: &[Value]) {
    if !content.iter().chain(defaults).all(|entry| name_of(entry).is_some()) {
        let more: Vec<Value> = content.iter().filter(|value| !defaults.contains(value)).cloned().collect();
        *content = defaults.to_vec();
        content.extend(more);
        return;
    }
    for default in defaults {
        match content.iter_mut().find(|entry| name_of(entry) == name_of(default)) {
            Some(Value::Object(entry)) => {
                if let Value::Object(default) = default {
                    fill_in(entry, default);
                }
            }
            _ => content.push(default.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn later_mappings_lie_over_earlier_ones() {
        let read = |value: Value| Mapping::from_request(&value).unwrap();
        let mut mapping = read(json!({
            "dynamic": "strict",
            "_meta": { "a": { "x": 1 }, "b": 1 },
            "properties": {
                "k": { "type": "keyword", "ignore_above": 5 },
                "o": { "dynamic": "false", "properties": { "x": { "type": "long" } } },
                "l": { "type": "long" },
                "m": { "properties": { "z": { "type": "long" } } },
            },
            "dynamic_templates": [
                { "a": { "match": "a*", "mapping": { "type": "long" } } },
                { "b": { "match": "b*", "mapping": { "type": "long" } } },
            ],
        }));
        overlay(
            &mut mapping,
            read(json!({
                "_meta": { "a": { "y": 1 }, "b": 2 },
                "properties": {
                    "k": { "type": "keyword" }, "o.y": { "type": "long" }, "l.q": { "type": "long" }, "m": { "type": "long" },
                },
                "dynamic_templates": [
                    { "c": { "match": "c*", "mapping": { "type": "long" } } },
                    { "a": { "match": "a*", "mapping": { "type": "keyword" } } },
                ],
            })),
        );
        let expected = read(json!({
            "dynamic": "strict",
            "_meta": { "a": { "x": 1, "y": 1 }, "b": 2 },
            "properties": {
                "k": { "type": "keyword" },
                "o": { "dynamic": "false", "properties": { "x": { "type": "long" }, "y": { "type": "long" } } },
                "l": { "properties": { "q": { "type": "long" } } },
                "m": { "type": "long" },
            },
            "dynamic_templates": [
                { "a": { "match": "a*", "mapping": { "type": "keyword" } } },
                { "b": { "match": "b*", "mapping": { "type": "long" } } },
                { "c": { "match": "c*", "mapping": { "type": "long" } } },
            ],
        }));
        assert_eq!(json!(mapping), json!(expected));
    }

    #[test]
    fn defaults_fill_in_what_is_not_said() {
        let mut content = json!({
            "properties": { "a": { "type": "keyword" } },
            "dynamic_templates": [{ "q": { "match": "q*" } }, { "s": { "match": "z" } }],
            "dynamic_date_formats": ["yyyy"],
        });
        let defaults = json!({
            "dynamic": "strict",
            "properties": { "a": { "type": "long", "ignore_above": 4 }, "b": { "type": "long" } },
            "dynamic_templates": [{ "s": { "match": "*", "mapping": {} } }, { "t": {} }],
            "dynamic_date_formats": ["MM", "yyyy"],
        });
        fill_in(content.as_object_mut().unwrap(), defaults.as_object().unwrap());
        let expected = json!({
            "dynamic": "strict",
            "properties": { "a": { "type": "keyword", "ignore_above": 4 }, "b": { "type": "long" } },
            "dynamic_templates": [{ "q": { "match": "q*" } }, { "s": { "match": "z", "mapping": {} } }, { "t": {} }],
            "dynamic_date_formats": ["MM", "yyyy"],
        });
        assert_eq!(content, expected);
    }
}
