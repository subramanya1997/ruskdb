//! The names that fields go by besides their own.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use serde_json::Value;

use crate::kind::mapping_error;
use crate::mapping::full;
use crate::{Error, FieldMapping, Kind, METADATA, Mapping, Problem, Result};

/// Spaces that a line may be broken at, and the control characters that
/// separate things.
pub fn is_whitespace(c: char) -> bool {
    match c {
        '\t'..='\r' | '\u{1c}'..='\u{1f}' | ' ' => true,
        _ if c.is_ascii() => false,
        '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}' => false,
        _ => c.is_whitespace(),
    }
}

/// Whether there is nothing to be seen of a name.
pub fn is_blank(name: &str) -> bool {
    name.chars().all(is_whitespace)
}

/// The path that the dots in a name make. Those at its end mean nothing. If
/// it has a blank part, that is the error.
pub fn path_of(name: &str) -> Result<&str, &str> {
    let path = name.trim_end_matches('.');
    path.split('.').find(|part| is_blank(part)).map_or(Ok(path), Err)
}

/// A `passthrough` object, or a flattened field that is one, too.
pub(crate) struct Open<'a> {
    path: String,
    priority: u64,
    fields: &'a BTreeMap<String, FieldMapping>,
}

impl FieldMapping {
    /// What comes first if the fields of several such objects have the same
    /// name. `None` if its fields go by their whole names only.
    pub fn passes_through(&self) -> Option<u64> {
        match self.kind {
            Kind::Passthrough => self.options.get("priority")?.as_u64(),
            Kind::Flattened => self.options.get("passthrough")?.get("priority")?.as_u64(),
            _ => None,
        }
    }
}

impl Mapping {
    /// Every other name that fields go by, with the path of the field: those
    /// of `alias` fields, and what the fields of `passthrough` objects are
    /// called without the object. The own name of a field comes first, and so
    /// does what every document has, such as `_id`.
    pub fn other_names(&self) -> BTreeMap<String, String> {
        let (mut names, mut open) = self.aliases();
        open.sort_by_key(|object| std::cmp::Reverse(object.priority));
        for Open { path, fields, .. } in &open {
            for (name, _) in fields.iter().filter(|(_, field)| !field.kind.is_object() && !field.is_alias()) {
                let is_taken = || {
                    METADATA.contains(&name.as_str())
                        || self.get(name).is_some_and(|known| !known.kind.is_object())
                };
                if let Entry::Vacant(free) = names.entry(name.clone())
                    && !is_taken()
                {
                    free.insert(full(path, name));
                }
            }
        }
        names
    }

    pub(crate) fn aliases(&self) -> (BTreeMap<String, String>, Vec<Open<'_>>) {
        fn walk<'a>(
            fields: &'a BTreeMap<String, FieldMapping>,
            path: &str,
            aliases: &mut BTreeMap<String, String>,
            open: &mut Vec<Open<'a>>,
        ) {
            for (name, field) in fields {
                let path = full(path, name);
                if let Some(target) = field.text("path").filter(|_| field.is_alias()) {
                    aliases.insert(path, target.to_owned());
                    continue;
                }
                walk(&field.properties, &path, aliases, open);
                if let Some(priority) = field.passes_through() {
                    open.push(Open { path, priority, fields: &field.properties });
                }
            }
        }
        let (mut aliases, mut open) = (BTreeMap::new(), Vec::new());
        walk(&self.properties, "", &mut aliases, &mut open);
        (aliases, open)
    }

    /// Refuses names that stand for nothing, or for no field in particular.
    pub fn check_other_names(&self) -> Result<()> {
        let (aliases, open) = self.aliases();
        for (name, target) in &aliases {
            let refuse = |why: &str| {
                Err(mapping_error(format!("Invalid [path] value [{target}] for field alias [{name}]: {why}")))
            };
            if name == target {
                return refuse("an alias cannot refer to itself.");
            }
            if aliases.contains_key(target) {
                return refuse("an alias cannot refer to another alias.");
            }
            let is_field = self.get(target).is_some_and(|field| !field.kind.is_object());
            let is_key = || {
                let mut before = target.match_indices('.').filter_map(|(at, _)| self.get(&target[..at]));
                before.any(|field| field.kind == Kind::Flattened)
            };
            // It is not found by the name of an alias, but can have one.
            let is_runtime = || self.runtime().any(|(name, field)| is_or_makes(name, field, target));
            if !is_field && !METADATA.contains(&target.as_str()) && !is_key() && !is_runtime() {
                return refuse("an alias must refer to an existing field in the mappings.");
            }
        }
        let mut seen: BTreeMap<u64, &str> = BTreeMap::new();
        for Open { path, priority, .. } in &open {
            if let Some(other) = seen.insert(*priority, path) {
                let reason = format!(
                    "Pass-through source [{path}] has a conflicting param [priority={priority}] with source \
                     [{other}]"
                );
                return Err(Problem::bad("mapper_exception", reason).into());
            }
        }
        Ok(())
    }
}

/// Whether the runtime field `name` is the one called `wanted`, or one of
/// several with this name.
fn is_or_makes(name: &str, field: &Value, wanted: &str) -> bool {
    match field.get("fields").and_then(Value::as_object) {
        Some(members) => {
            let member = wanted.strip_prefix(name).and_then(|rest| rest.strip_prefix('.'));
            member.is_some_and(|member| members.contains_key(member))
        }
        None => name == wanted,
    }
}

/// A priority as it was given, in a number or a text.
pub(crate) fn priority(given: Option<&Value>) -> Option<Result<u64, i64>> {
    let given = given?;
    let number = given.as_i64().or_else(|| given.as_str()?.trim().parse().ok())?;
    Some(u64::try_from(number).map_err(|_| number))
}

/// The error of a document with a value for the other name of a field.
pub fn only_a_name(what: &str, name: &str) -> Error {
    Problem::bad("document_parsing_exception", format!("Cannot {what} to a field alias [{name}].")).into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn mapping(properties: Value) -> Mapping {
        Mapping::from_request(&json!({ "properties": properties })).unwrap()
    }

    #[test]
    fn fields_go_by_other_names() {
        let long = json!({ "type": "long" });
        let named = mapping(json!({
            "own": long, "t": { "type": "text", "fields": { "raw": { "type": "keyword" } } },
            "x": { "type": "alias", "path": "t.raw" }, "o.y": { "type": "alias", "path": "f.key" },
            "taken": { "properties": { "inner": long } },
            "low": { "type": "passthrough", "priority": 1, "properties": {
                "_id": long, "_doc_count": long, "a": long, "b.c": long, "own": long, "x": long, "taken": long, "z": { "type": "alias", "path": "own" },
            } },
            "o.high": { "type": "passthrough", "priority": "7", "properties": { "a": long, "s": {
                "type": "text", "fields": { "raw": { "type": "keyword" } },
            } } },
            "f": { "type": "flattened", "passthrough": { "priority": 3 }, "properties": { "a": { "type": "ip" }, "k": { "type": "ip" } } },
        }));
        let names = [
            ("a", "o.high.a"),
            ("b.c", "low.b.c"),
            ("k", "f.k"),
            ("low.z", "own"),
            ("o.y", "f.key"),
            ("s", "o.high.s"),
            ("taken", "low.taken"),
            ("x", "t.raw"),
        ];
        let names = names.map(|(name, path)| (name.to_string(), path.to_string()));
        assert_eq!(named.other_names(), names.into());
        named.check_other_names().unwrap();
    }

    #[test]
    fn names_have_to_stand_for_something() {
        for (path, why) in [
            ("x", "cannot refer to itself"),
            ("y", "cannot refer to another alias"),
            ("nope", "must refer to an existing field"),
            ("o", "must refer to an existing field"),
            ("a.b", "must refer to an existing field"),
        ] {
            let alias = |path: &str| json!({ "type": "alias", "path": path });
            let named = mapping(
                json!({ "x": alias(path), "y": alias("a"), "a": { "type": "long" }, "o": { "type": "object" } }),
            );
            let error = named.check_other_names().unwrap_err().to_string();
            assert!(error.contains(why), "{path}: {error}");
        }
        let open = |priority: Value| json!({ "type": "passthrough", "priority": priority });
        let twice = mapping(json!({ "a": open(json!(1)), "o.b": open(json!("1")) }));
        let error = twice.check_other_names().unwrap_err().to_string();
        assert!(error.contains("[o.b] has a conflicting param [priority=1] with source [a]"), "{error}");
        let flattened = |passthrough: Value| json!({ "type": "flattened", "passthrough": passthrough, "properties": { "k": { "type": "ip" } } });
        for (field, why) in [
            (json!({ "type": "alias" }), "The [path] property must be specified for field [n]."),
            (json!({ "type": "alias", "path": "a", "boost": 2 }), "unsupported parameters:  [boost : 2]"),
            (
                json!({ "type": "text", "fields": { "x": { "type": "alias", "path": "a" } } }),
                "Type [alias] cannot be used in multi field",
            ),
            (json!({ "type": "passthrough" }), "Pass-through object [n] is missing a non-negative value"),
            (open(json!(-1)), "Pass-through object [n] is missing a non-negative value"),
            (
                json!({ "type": "passthrough", "priority": 1, "subobjects": true }),
                "unsupported parameters:  [subobjects : true]",
            ),
            (json!({ "type": "object", "priority": 1 }), "unsupported parameters:  [priority : 1]"),
            (
                json!({ "subobjects": false, "properties": { "p": open(json!(1)) } }),
                "the value of [type] is [passthrough]",
            ),
            (flattened(json!(true)), "[passthrough] must be an object with a [priority] field, got [true]"),
            (flattened(json!({})), "[passthrough] requires a [priority] field"),
            (flattened(json!({ "priority": -2 })), "[passthrough.priority] must be non-negative, got [-2]"),
            (
                json!({ "type": "flattened", "passthrough": { "priority": 1 } }),
                "[passthrough] set but no [properties] defined",
            ),
        ] {
            let error =
                Mapping::from_request(&json!({ "properties": { "n": field } })).unwrap_err().to_string();
            assert!(error.contains(why), "{field}: {error}");
        }
    }

    #[test]
    fn objects_become_open_and_stay_so() {
        let keyword = json!({ "type": "keyword" });
        let mut known = mapping(
            json!({ "o": { "properties": { "p": { "properties": { "k": keyword, "d": { "type": "date" } } } } } }),
        );
        let next = [
            json!({ "o": { "type": "passthrough", "priority": 2, "time_series_dimension": true } }),
            json!({ "o": { "properties": { "p.k": keyword, "n": { "type": "long" } } } }),
            json!({ "o": { "type": "passthrough", "priority": 3, "dynamic": false } }),
        ];
        next.into_iter().for_each(|next| known.merge(&mapping(next)).unwrap());
        let expected = json!({ "o": {
            "type": "passthrough", "priority": 3, "time_series_dimension": true, "dynamic": "false",
            "properties": {
                "n": { "type": "long", "time_series_dimension": true }, "p.d": { "type": "date" },
                "p.k": { "type": "keyword", "time_series_dimension": true },
            },
        } });
        assert_eq!(json!(known)["properties"], expected);
        let error = known.merge(&mapping(json!({ "o": { "type": "nested" } }))).unwrap_err().to_string();
        assert!(error.contains("can't merge a non-nested mapping [o] with a nested mapping"), "{error}");

        let nested = |root: bool| json!({ "n": { "type": "nested", "include_in_root": root, "properties": { "k": keyword } } });
        let mut known = mapping(nested(true));
        known.merge(&mapping(nested(true))).unwrap();
        let error = known.merge(&mapping(nested(false))).unwrap_err().to_string();
        assert!(
            error.contains("the [include_in_root] parameter can't be updated on a nested object"),
            "{error}"
        );

        let alias = |path: &str| json!({ "x": { "type": "alias", "path": path } });
        let mut known = mapping(alias("a"));
        known.merge(&mapping(alias("b"))).unwrap();
        assert_eq!(known.other_names()["x"], "b");
        let error = known.merge(&mapping(json!({ "x": keyword }))).unwrap_err().to_string();
        assert!(error.contains("Cannot merge a field alias mapping [x]"), "{error}");
        let mut known = mapping(json!({ "x": keyword }));
        let error = known.merge(&mapping(alias("a"))).unwrap_err().to_string();
        assert!(error.contains("cannot be changed from type [keyword] to [alias]"), "{error}");
    }
}
