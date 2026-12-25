//! Merges a partial document into the one there is, as Elasticsearch's
//! `_update` does: objects are merged field by field, anything else is
//! replaced.
//!
//! This works on the JSON text. What an update does not mention stays as it
//! was written, down to the digits of its numbers and the order of its fields.

use std::collections::{HashMap, HashSet};

use ruskdb_common::{Error, Result};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;

/// The fields of an object in the order they came. Of a field that is there
/// twice the last value counts, as everywhere else.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields: Vec<(String, &RawValue)> = Vec::new();
                let mut places: HashMap<String, usize> = HashMap::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if let Some(place) = places.get(&key) {
                        fields[*place].1 = value;
                    } else {
                        places.insert(key.clone(), fields.len());
                        fields.push((key, value));
                    }
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Reader)
    }
}

fn fields(object: &str) -> Result<Vec<(String, &RawValue)>> {
    serde_json::from_str::<Fields<'_>>(object).map(|fields| fields.0).map_err(malformed)
}

fn malformed(e: serde_json::Error) -> Error {
    Error::invalid(format!("malformed JSON: {e}"))
}

fn is_object(value: &RawValue) -> bool {
    value.get().starts_with('{')
}

/// Whether this can be merged into a document.
pub(crate) fn check(changes: &str) -> Result<()> {
    fields(changes).map(|_| ())
}

/// `source` with `changes` merged into it, and whether that makes it say
/// anything else than before. Both must be JSON objects.
pub(crate) fn merge(source: &str, changes: &str) -> Result<(String, bool)> {
    let mut out = String::with_capacity(source.len() + changes.len());
    let changed = merge_into(&mut out, source, changes)?;
    Ok((out, changed))
}

fn merge_into(out: &mut String, source: &str, changes: &str) -> Result<bool> {
    let (source, changes) = (fields(source)?, fields(changes)?);
    let new: HashMap<&str, &RawValue> = changes.iter().map(|(key, value)| (key.as_str(), *value)).collect();
    let old: HashSet<&str> = source.iter().map(|(key, _)| key.as_str()).collect();
    let mut changed = false;
    let mut first = true;
    let mut name = |out: &mut String, key: &str| -> Result<()> {
        if !std::mem::take(&mut first) {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).map_err(Error::internal)?);
        out.push(':');
        Ok(())
    };
    out.push('{');
    for (key, before) in &source {
        name(out, key)?;
        match new.get(key.as_str()) {
            None => out.push_str(before.get()),
            Some(after) if is_object(before) && is_object(after) => {
                changed |= merge_into(out, before.get(), after.get())?;
            }
            Some(after) => {
                out.push_str(after.get());
                changed |= !same(before, after)?;
            }
        }
    }
    for (key, value) in changes.iter().filter(|(key, _)| !old.contains(key.as_str())) {
        name(out, key)?;
        out.push_str(value.get());
        changed = true;
    }
    out.push('}');
    Ok(changed)
}

/// Whether two values say the same. Numbers do only if they are written the
/// same: comparing them as numbers would take long ones that differ in their
/// last digits for equal, and drop the change.
fn same(a: &RawValue, b: &RawValue) -> Result<bool> {
    if a.get() == b.get() {
        return Ok(true);
    }
    let kind = |value: &RawValue| value.get().as_bytes().first().copied();
    match (kind(a), kind(b)) {
        (Some(b'"'), Some(b'"')) => {
            let text = |value: &RawValue| serde_json::from_str::<String>(value.get()).map_err(malformed);
            Ok(text(a)? == text(b)?)
        }
        (Some(b'['), Some(b'[')) => {
            let a: Vec<&RawValue> = serde_json::from_str(a.get()).map_err(malformed)?;
            let b: Vec<&RawValue> = serde_json::from_str(b.get()).map_err(malformed)?;
            if a.len() != b.len() {
                return Ok(false);
            }
            for (a, b) in a.into_iter().zip(b) {
                if !same(a, b)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Some(b'{'), Some(b'{')) => {
            let (a, b) = (fields(a.get())?, fields(b.get())?);
            let b: HashMap<&str, &RawValue> = b.iter().map(|(key, value)| (key.as_str(), *value)).collect();
            if a.len() != b.len() {
                return Ok(false);
            }
            for (key, a) in &a {
                match b.get(key.as_str()) {
                    Some(b) if same(a, b)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::merge;

    fn merged(source: Value, changes: Value) -> (Value, bool) {
        let (text, changed) = merge(&source.to_string(), &changes.to_string()).unwrap();
        (serde_json::from_str(&text).unwrap(), changed)
    }

    #[test]
    fn objects_are_merged_and_the_rest_is_replaced() {
        let source =
            json!({ "foo": "bar", "count": 1, "nested": { "one": 1, "two": 2 }, "tags": ["a", "b"] });
        let changes =
            json!({ "foo": "baz", "nested": { "one": 3, "new": {} }, "tags": ["c"], "added": null });
        let expected = json!({
            "foo": "baz", "count": 1, "nested": { "one": 3, "two": 2, "new": {} }, "tags": ["c"], "added": null
        });
        assert_eq!(merged(source, changes), (expected, true));
        // An object takes the place of a value, and a value that of an object.
        assert_eq!(merged(json!({ "a": 1 }), json!({ "a": { "b": 1 } })), (json!({ "a": { "b": 1 } }), true));
        assert_eq!(merged(json!({ "a": { "b": 1 } }), json!({ "a": null })), (json!({ "a": null }), true));
        // A dot in a name is part of the name.
        let dotted = merged(json!({ "a": { "b": 1 } }), json!({ "a.b": 2 }));
        assert_eq!(dotted, (json!({ "a": { "b": 1 }, "a.b": 2 }), true));
        assert_eq!(merged(json!({}), json!({ "a": 1 })), (json!({ "a": 1 }), true));
    }

    #[test]
    fn what_is_not_mentioned_stays_as_it_was_written() {
        let source =
            r#"{"z":1.10,"id":123456789012345678901234567890,"a":{"y":1e2,"b":[1, 2]},"é":"\u00e9"}"#;
        let (text, changed) = merge(source, r#"{"a":{"c":0.30}}"#).unwrap();
        let expected = concat!(
            r#"{"z":1.10,"id":123456789012345678901234567890,"#,
            r#""a":{"y":1e2,"b":[1, 2],"c":0.30},"é":"\u00e9"}"#
        );
        assert_eq!((text.as_str(), changed), (expected, true));
    }

    #[test]
    fn saying_the_same_again_changes_nothing() {
        let source = json!({ "a": 1, "b": { "c": ["x", { "d": "é", "e": 2 }] }, "n": null });
        for changes in [
            json!({}),
            json!({ "a": 1 }),
            json!({ "b": {} }),
            json!({ "n": null }),
            source.clone(),
            json!({ "b": { "c": ["x", { "e": 2, "d": "é" }] } }),
        ] {
            assert_eq!(merged(source.clone(), changes.clone()), (source.clone(), false), "{changes}");
        }
        let spaced = r#"{ "b" : { "c": [ "x", {"d":"\u00e9","e":2} ] } }"#;
        assert!(!merge(&source.to_string(), spaced).unwrap().1);
        for changes in [
            json!({ "a": 1.0 }),
            json!({ "a": "1" }),
            json!({ "b": { "c": ["x"] } }),
            json!({ "b": { "c": ["x", { "d": "é", "e": 3 }] } }),
            json!({ "b": { "c": ["x", { "d": "é" }] } }),
            json!({ "m": null }),
        ] {
            assert!(merged(source.clone(), changes.clone()).1, "{changes}");
        }
        // Equal once rounded, but not equal.
        let (a, b) = (r#"{"id":12345678901234567890123}"#, r#"{"id":12345678901234567890124}"#);
        assert_eq!(merge(a, b).unwrap(), (r#"{"id":12345678901234567890124}"#.to_string(), true));
    }

    #[test]
    fn the_last_of_two_equal_names_counts() {
        let (text, changed) = merge(r#"{"a":1,"b":0,"a":2}"#, r#"{"a":3,"a":2}"#).unwrap();
        assert_eq!((text.as_str(), changed), (r#"{"a":2,"b":0}"#, false));
    }
}
