//! Putting several mappings on top of each other.

use std::collections::HashSet;

use ruskdb_common::{Mapping, Problem, Result};
use serde_json::{Map, Value};

/// The mappings of several templates, laid over each other as they are
/// written. `a.b` stays a field of its own beside an object `a`. What the two
/// make together is found out once all are there, by reading the result like
/// a request that says both.
#[derive(Debug, Clone, Default)]
pub struct Layers(Map<String, Value>);

impl Layers {
    /// Lays `mappings` over the rest. Unlike in an index that has documents,
    /// a field takes the place of one of the same name, whatever that was.
    pub fn add(&mut self, mappings: &Value) -> Result<()> {
        let Some(new) = members(mappings)? else { return Ok(()) };
        for (name, value) in new {
            match (name.as_str(), self.0.get_mut(name), value) {
                ("properties", Some(Value::Object(old)), Value::Object(new)) => {
                    remove_fields(old, "", &taken_by(new), None);
                    lay_fields(old, new);
                }
                ("_routing", Some(old), new) if contradict(old, new) => {
                    let reason = "contradicting `_routing.required` settings";
                    return Err(Problem::bad("mapper_parsing_exception", reason).into());
                }
                (_, Some(old), new) => lay_value(old, new),
                (_, None, new) => drop(self.0.insert(name.clone(), new.clone())),
            }
        }
        Ok(())
    }

    /// Lays `mappings` over the rest the way of legacy templates.
    pub fn fill_in(&mut self, mappings: &Value) -> Result<()> {
        if let Some(new) = members(mappings)? {
            if let (Some(Value::Object(old)), Some(Value::Object(new))) =
                (self.0.get_mut("properties"), new.get("properties"))
            {
                remove_fields(old, "", &taken_by(new), Some(new));
            }
            let mut new = new.clone();
            fill_in(&mut new, &self.0);
            self.0 = new;
        }
        Ok(())
    }

    /// What they come to.
    pub fn mapping(&self) -> Result<Mapping> {
        Mapping::from_request(&Value::Object(self.0.clone()))
    }
}

/// What mappings say, without the name of a type around it.
fn members(mappings: &Value) -> Result<Option<&Map<String, Value>>> {
    let inner = match mappings.as_object() {
        Some(map) if map.len() == 1 => map.get("_doc").filter(|inner| inner.is_object()),
        _ => None,
    };
    match inner.unwrap_or(mappings) {
        Value::Object(members) => Ok(Some(members)),
        // Nothing, or the error of something else.
        other => Mapping::from_request(other).map(|_| None),
    }
}

/// Whether one says that each document needs a routing, and the other that it
/// does not.
fn contradict(old: &Value, new: &Value) -> bool {
    let required = |routing: &Value| match routing.get("required")? {
        Value::Bool(flag) => Some(*flag),
        Value::String(flag) => flag.parse().ok(),
        _ => None,
    };
    required(old).is_some_and(|old| required(new).is_some_and(|new| new != old))
}

/// Lays an option over what it was before. Of an object what is not said anew
/// stays, and of a list what the new one does not have.
fn lay_value(old: &mut Value, new: &Value) {
    match (old, new) {
        (_, Value::Null) => {}
        (Value::Object(old), Value::Object(new)) => {
            for (name, value) in new {
                match old.get_mut(name) {
                    Some(known) => lay_value(known, value),
                    None => drop(old.insert(name.clone(), value.clone())),
                }
            }
        }
        (Value::Array(old), Value::Array(new)) if old.iter().chain(new).all(|e| name_of(e).is_some()) => {
            for entry in new {
                match old.iter_mut().find(|known| name_of(known) == name_of(entry)) {
                    Some(known) => *known = entry.clone(),
                    None => old.push(entry.clone()),
                }
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            old.retain(|value| !new.contains(value));
            old.splice(..0, new.iter().cloned());
        }
        (old, new) => *old = new.clone(),
    }
}

/// Whether what is written about a field is about an object, whose fields go
/// together with those of another.
fn is_object(field: &Value) -> bool {
    match field.get("type") {
        Some(kind) => kind == "object" || kind == "nested",
        None => field.get("properties").is_some_and(|fields| !fields.is_null()),
    }
}

/// The last to say something about an object says all about it, but for its
/// fields and whether their names have dots.
fn lay_fields(old: &mut Map<String, Value>, new: &Map<String, Value>) {
    for (name, field) in new {
        let known = old.get_mut(name);
        if field.is_null() && known.is_some() {
            continue;
        }
        let mut field = field.clone();
        if let Some(known) = known.filter(|known| is_object(known) && is_object(&field)) {
            if let Some(Value::Object(mut fields)) = known.get_mut("properties").map(Value::take) {
                if let Some(Value::Object(more)) = field.get("properties") {
                    lay_fields(&mut fields, more);
                }
                field["properties"] = fields.into();
            }
            if let (Some(dotted), None) = (known.get("subobjects"), field.get("subobjects")) {
                field["subobjects"] = dotted.clone();
            }
        }
        old.insert(name.clone(), field);
    }
}

fn taken_by(fields: &Map<String, Value>) -> HashSet<String> {
    let mut names = HashSet::new();
    names_in(fields, "", &mut names);
    names
}

/// Adds the full names of the fields that are no objects.
fn names_in(fields: &Map<String, Value>, path: &str, names: &mut HashSet<String>) {
    for (name, field) in fields {
        let path = format!("{path}{name}");
        match field.get("properties") {
            Some(Value::Object(inner)) if is_object(field) => names_in(inner, &format!("{path}."), names),
            _ if is_object(field) || field.is_null() => {}
            _ => drop(names.replace(path)),
        }
    }
}

/// Removes fields however their names are written, except those that are
/// written the same way in `like`.
fn remove_fields(
    fields: &mut Map<String, Value>,
    path: &str,
    taken: &HashSet<String>,
    like: Option<&Map<String, Value>>,
) {
    fields.retain(|name, field| {
        let path = format!("{path}{name}");
        let same = like.and_then(|like| like.get(name));
        if !is_object(field) {
            return same.is_some() || !taken.contains(&path);
        }
        if let Some(Value::Object(inner)) = field.get_mut("properties") {
            let like = same.and_then(|same| same.get("properties")?.as_object());
            remove_fields(inner, &format!("{path}."), taken, like);
        }
        true
    });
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
fn fill_in(content: &mut Map<String, Value>, defaults: &Map<String, Value>) {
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

    fn laid(layers: &[Value]) -> Result<Value> {
        let mut all = Layers::default();
        layers.iter().try_for_each(|layer| all.add(layer))?;
        all.mapping().map(|mapping| json!(mapping))
    }

    fn refused(layers: &[Value], why: &str) {
        let error = laid(layers).unwrap_err().to_string();
        assert!(error.contains(why), "{layers:?}: {error}");
    }

    #[test]
    fn later_mappings_lie_over_earlier_ones() {
        let long = json!({ "type": "long" });
        let first = json!({
            "dynamic": "strict",
            "_meta": { "a": { "x": 1 }, "b": 1, "l": [1, 2] },
            "_source": { "includes": ["a"] },
            "_routing": { "required": true },
            "dynamic_date_formats": ["yyyy", "MM"],
            "properties": {
                "k": { "type": "keyword", "ignore_above": 5 },
                "o": { "dynamic": "false", "properties": { "x": long, "y": { "type": "ip" } } },
                "m": { "properties": { "z": long } },
                "l": long,
            },
            "dynamic_templates": [
                { "a": { "match": "a*", "mapping": long } },
                { "b": { "match": "b*", "mapping": long } },
            ],
        });
        let second = json!({ "_doc": {
            "dynamic": null,
            "_meta": { "a": { "y": 1 }, "b": 2, "l": [2, 3] },
            "_source": { "excludes": ["b"] },
            "_routing": {},
            "dynamic_date_formats": ["MM", "dd"],
            "properties": { "k": { "type": "keyword" }, "o.y": long, "m": long, "l": null },
            "dynamic_templates": [
                { "c": { "match": "c*", "mapping": long } },
                { "a": { "match": "a*", "mapping": { "type": "keyword" } } },
            ],
        } });
        let expected = json!({
            "dynamic": "strict",
            "_meta": { "a": { "x": 1, "y": 1 }, "b": 2, "l": [2, 3, 1] },
            "_source": { "includes": ["a"], "excludes": ["b"] },
            "_routing": { "required": true },
            "dynamic_date_formats": ["MM", "dd", "yyyy"],
            "properties": {
                "k": { "type": "keyword" },
                "o": { "dynamic": "false", "properties": { "x": long, "y": long } },
                "m": long,
                "l": long,
            },
            "dynamic_templates": [
                { "a": { "match": "a*", "mapping": { "type": "keyword" } } },
                { "b": { "match": "b*", "mapping": long } },
                { "c": { "match": "c*", "mapping": long } },
            ],
        });
        assert_eq!(laid(&[first.clone(), second, Value::Null]).unwrap(), expected);
        refused(&[first.clone(), json!({ "_routing": { "required": "false" } })], "contradicting `_routing");
        refused(&[first, json!([1])], "Expected a map");
    }

    #[test]
    fn the_last_says_what_an_object_is() {
        let (long, word) = (json!({ "type": "long" }), json!({ "type": "keyword" }));
        let of = |object: Value| json!({ "properties": { "o": object } });
        let both = json!({ "k": long, "z": word });
        let strict =
            |kind: &str| of(json!({ "type": kind, "dynamic": "strict", "properties": { "k": long } }));
        for (over, result) in [
            (json!({ "properties": { "z": word } }), json!({ "properties": both })),
            (json!({ "type": "object", "properties": { "z": word } }), json!({ "properties": both })),
            (
                json!({ "type": "nested", "properties": { "z": word } }),
                json!({ "type": "nested", "properties": both }),
            ),
            (
                json!({ "type": "object", "enabled": false }),
                json!({ "enabled": false, "properties": { "k": long } }),
            ),
            (json!({ "enabled": false }), json!({ "type": "object", "enabled": false })),
            (
                json!({ "type": "passthrough", "priority": 1, "properties": { "z": word } }),
                json!({ "type": "passthrough", "priority": 1, "properties": { "z": word } }),
            ),
            (word.clone(), word.clone()),
        ] {
            for kind in ["object", "nested"] {
                assert_eq!(laid(&[strict(kind), of(over.clone())]).unwrap(), of(result.clone()), "{over}");
            }
        }
        // A name with dots says nothing about the object.
        let dotted = json!({ "properties": { "o.z": word } });
        let expected = of(json!({ "dynamic": "strict", "properties": both }));
        assert_eq!(laid(&[strict("object"), dotted.clone()]).unwrap(), expected);
        let why = "can't merge a non object mapping [o] with an object mapping";
        refused(&[of(long.clone()), dotted.clone()], why);
        refused(&[dotted, of(long.clone())], why);
        // Two parts that are only wrong together.
        let q = json!({ "properties": { "b": long, "b.c": long } });
        let passthrough = json!({ "type": "passthrough", "priority": 1 });
        let layers = [passthrough, q].map(|q| json!({ "properties": { "q": q } }));
        refused(&layers, "can't merge a non object mapping [q.b] with an object mapping");
    }

    #[test]
    fn the_last_object_written_out_says_what_holds() {
        let long = json!({ "type": "long" });
        let nested = |options: Value| {
            let mut object = json!({ "type": "nested", "properties": { "a": long } });
            object.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            json!({ "n": object })
        };
        let open =
            |fields: Value| json!({ "n": { "type": "passthrough", "priority": 3, "properties": fields } });
        let both = json!({ "a": long, "b": long });
        for (old, new, expected) in [
            (
                nested(json!({ "include_in_root": true, "dynamic": "strict" })),
                json!({ "n": { "type": "nested", "include_in_root": false, "include_in_parent": true } }),
                nested(json!({ "include_in_root": false, "include_in_parent": true })),
            ),
            (
                json!({ "o.n": { "dynamic": "strict", "properties": { "a": long } } }),
                json!({ "o": { "properties": { "n.b": long } } }),
                json!({ "o": { "properties": { "n": { "dynamic": "strict", "properties": both } } } }),
            ),
            (
                json!({ "n": { "type": "object", "enabled": false } }),
                json!({ "n": { "type": "object" } }),
                json!({ "n": { "type": "object" } }),
            ),
            (
                json!({ "n": { "subobjects": false, "dynamic": "strict", "properties": { "a.x": long } } }),
                json!({ "n": { "type": "object", "dynamic": "false" } }),
                json!({ "n": { "subobjects": false, "dynamic": "false", "properties": { "a.x": long } } }),
            ),
            (open(json!({ "a": long })), json!({ "n.b": long }), open(both.clone())),
        ] {
            let mapping = laid(&[old.clone(), new.clone()].map(|fields| json!({ "properties": fields })));
            let expected = laid(&[json!({ "properties": expected })]).unwrap();
            assert_eq!(mapping.unwrap(), expected, "{new} over {old}");
        }
    }

    #[test]
    fn the_last_says_whether_names_have_dots() {
        let long = json!({ "type": "long" });
        let layers = [
            json!({ "properties": { "a.b": long, "p.a.b": long } }),
            json!({ "subobjects": false }),
            json!({ "properties": { "a": { "type": "keyword" }, "o": { "properties": { "x": long } } } }),
        ];
        let names = json!({ "a": { "type": "keyword" }, "a.b": long, "o.x": long, "p.a.b": long });
        assert_eq!(laid(&layers).unwrap(), json!({ "subobjects": false, "properties": names }));
        let with = |more: Value| [&layers[..], &[more]].concat();
        refused(&with(json!({ "subobjects": true })), "can't merge a non object mapping [a]");
        let strict = json!({ "type": "object", "dynamic": "strict", "properties": { "x": long } });
        refused(&with(json!({ "properties": { "o": strict } })), "[o]");

        let inner = json!({ "properties": { "p": { "type": "object", "subobjects": false } } });
        let more =
            json!({ "properties": { "p": { "properties": { "c": { "properties": { "g": long } } } } } });
        let laid = laid(&[inner, more]).unwrap();
        assert_eq!(laid["properties"]["p"], json!({ "subobjects": false, "properties": { "c.g": long } }));
    }

    #[test]
    fn legacy_ones_add_what_is_not_said() {
        let long = json!({ "type": "long" });
        let of = |object: Value| json!({ "properties": { "o": object } });
        let nested = of(json!({ "type": "nested", "dynamic": "strict", "properties": { "k": long } }));
        for (over, kind) in [
            (json!({ "properties": { "z": long } }), Some("nested")),
            (json!({ "type": "object", "properties": { "z": long } }), None),
        ] {
            let mut all = Layers::default();
            all.fill_in(&nested).unwrap();
            all.fill_in(&of(over)).unwrap();
            let mut expected = json!({ "dynamic": "strict", "properties": { "k": long, "z": long } });
            if let Some(kind) = kind {
                expected["type"] = kind.into();
            }
            assert_eq!(json!(all.mapping().unwrap()), of(expected));
        }
        // However the name is written it is one field, and the last says more.
        let short = json!({ "type": "keyword", "ignore_above": 5 });
        let [inside, dotted] =
            [json!({ "o": { "properties": { "k": short, "z": long } } }), json!({ "o.k": short })];
        for (old, new, expected) in [
            (inside.clone(), json!({ "o.k": long }), json!({ "k": long, "z": long })),
            (dotted.clone(), json!({ "o": { "properties": { "k": long } } }), json!({ "k": long })),
            (dotted, json!({ "o.k": { "type": "keyword" } }), json!({ "k": short })),
            (
                inside,
                json!({ "o": { "properties": { "k": { "type": "keyword" } } } }),
                json!({ "k": short, "z": long }),
            ),
        ] {
            let mut all = Layers::default();
            [old, new].iter().for_each(|fields| all.fill_in(&json!({ "properties": fields })).unwrap());
            assert_eq!(json!(all.mapping().unwrap()), of(json!({ "properties": expected })));
        }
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
