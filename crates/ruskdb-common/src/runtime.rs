//! What mappings and requests say about runtime fields, put in one form.
//! Whether the scripts among it compile is for others to find out.

use serde_json::{Map, Value, json};

use crate::{Error, Problem, Result, java_text, mapping_error};

/// The types of runtime fields.
const TYPES: &[&str] =
    &["boolean", "composite", "date", "double", "geo_point", "geo_shape", "ip", "keyword", "long", "lookup"];

/// The definition of the runtime field `name` as it is stored and shown.
pub fn settle_runtime(name: &str, definition: &Value) -> Result<Map<String, Value>> {
    let options = match definition {
        Value::Object(options) => options,
        Value::Null => {
            return Err(mapping_error(format!(
                "Runtime field [{name}] was set to null but its removal is not supported in this context"
            )));
        }
        other => {
            return Err(mapping_error(format!(
                "Expected map for runtime field [{name}] definition but got a {}",
                java_class(other)
            )));
        }
    };
    let kind = match options.get("type") {
        None | Some(Value::Null) => {
            return Err(mapping_error(format!("No type specified for runtime field [{name}]")));
        }
        Some(kind) => java_text(kind),
    };
    if !TYPES.contains(&kind.as_str()) {
        return Err(mapping_error(format!(
            "The mapper type [{kind}] declared on runtime field [{name}] does not exist. It might have been \
             created within a future version or requires a plugin to be installed. Check the documentation."
        )));
    }
    let mut settled = Map::from_iter([("type".to_string(), Value::String(kind.clone()))]);
    for (option, value) in options.iter().filter(|(option, _)| *option != "type") {
        let value = match (option.as_str(), kind.as_str()) {
            ("script" | "on_script_error", kind) if value.is_null() && kind != "lookup" => {
                return Err(mapping_error(format!(
                    "[{option}] on runtime field [{name}] of type [{kind}] must not have a [null] value"
                )));
            }
            ("script", kind) if kind != "lookup" => script(name, value)?,
            ("on_script_error", kind) if kind != "lookup" => match java_text(value).as_str() {
                // As it is unless something else is said.
                "fail" => continue,
                "continue" => value.clone(),
                other => {
                    return Err(mapping_error(format!(
                        "Unknown value [{other}] for field [on_script_error] - accepted values are [fail, \
                         continue]"
                    )));
                }
            },
            ("meta", _) => meta(name, value)?,
            ("format" | "locale", "date") if value.is_null() => continue,
            ("format" | "locale", "date") => java_text(value).into(),
            ("fields", "composite") => members(name, value)?,
            ("target_index" | "input_field" | "target_field" | "fetch_fields", "lookup") => value.clone(),
            _ => {
                return Err(mapping_error(format!(
                    "unknown parameter [{option}] on runtime field [{name}] of type [{kind}]"
                )));
            }
        };
        settled.insert(option.clone(), value);
    }
    let has = |option: &str| settled.contains_key(option);
    let missing = match kind.as_str() {
        "composite" if !has("script") => format!("composite runtime field [{name}] must declare a [script]"),
        "composite" if settled.get("fields").and_then(Value::as_object).is_none_or(Map::is_empty) => {
            format!("composite runtime field [{name}] must declare its [fields]")
        }
        _ if has("on_script_error") && !has("script") => {
            "Field [on_script_error] requires field [script] to be configured".to_string()
        }
        _ => return Ok(settled),
    };
    Err(illegal(missing))
}

fn illegal(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

/// The class Java reads a JSON value as.
fn java_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "java.lang.Boolean",
        Value::Number(n) if n.is_f64() => "java.lang.Double",
        Value::Number(n) if n.as_i64().is_some_and(|n| i32::try_from(n).is_ok()) => "java.lang.Integer",
        Value::Number(n) if n.is_i64() => "java.lang.Long",
        Value::Number(_) => "java.math.BigInteger",
        Value::String(_) => "java.lang.String",
        Value::Array(_) => "java.util.ArrayList",
        Value::Object(_) => "java.util.LinkedHashMap",
    }
}

fn simple_class(value: &Value) -> &'static str {
    let class = java_class(value);
    class.rsplit('.').next().unwrap_or(class)
}

/// A script as an object with its source and language. It has to go on
/// working whatever happens to the scripts that are stored, so it cannot be
/// one of those.
fn script(name: &str, value: &Value) -> Result<Value> {
    let options = match value {
        Value::String(source) => return Ok(json!({ "source": source, "lang": "painless" })),
        Value::Object(options) => options,
        _ => return Err(illegal("Script value should be a String or a Map")),
    };
    let mut settled = Map::from_iter([("lang".to_string(), Value::from("painless"))]);
    for (option, value) in options {
        let fits = match option.as_str() {
            "source" | "inline" | "id" | "stored" | "lang" => value.is_string(),
            "params" | "options" => value.is_object(),
            _ => return Err(Problem::bad("parse_exception", format!("Unsupported field [{option}]")).into()),
        };
        if !fits {
            let reason = format!("Value must be of a different type: [{option}]");
            return Err(Problem::bad("parse_exception", reason).into());
        }
        match option.as_str() {
            "id" | "stored" => {
                return Err(illegal(format!("stored scripts are not supported for runtime field [{name}]")));
            }
            "inline" => settled.insert("source".into(), value.clone()),
            _ if value.as_object().is_some_and(Map::is_empty) => continue,
            option => settled.insert(option.into(), value.clone()),
        };
    }
    if !settled.contains_key("source") {
        let reason = "must specify either [source] for an inline script or [id] for a stored script";
        return Err(illegal(reason));
    }
    Ok(settled.into())
}

fn meta(name: &str, value: &Value) -> Result<Value> {
    let shown = |value: &Value| format!("{}[{}]", simple_class(value), java_text(value));
    let Value::Object(meta) = value else {
        return Err(mapping_error(format!(
            "[meta] must be an object, got {} for field [{name}]",
            shown(value)
        )));
    };
    if let Some(other) = meta.values().find(|value| !value.is_string()) {
        return Err(mapping_error(format!(
            "[meta] values can only be strings, but got {} for field [{name}]",
            shown(other)
        )));
    }
    Ok(value.clone())
}

/// The fields that one script makes together.
fn members(of: &str, value: &Value) -> Result<Value> {
    let Value::Object(fields) = value else {
        return Err(mapping_error(format!(
            "[fields] must be an object, got {}[{}] for field [{of}]",
            simple_class(value),
            java_text(value)
        )));
    };
    let mut settled = Map::new();
    for (name, definition) in fields {
        let field = settle_runtime(name, definition)?;
        if field.contains_key("script") {
            return Err(illegal(match field["type"] == "composite" {
                true => format!("Composite field [{name}] cannot be a child of composite field [{of}]"),
                false => {
                    format!("Cannot use [script] parameter on sub-field [{name}] of composite field [{of}]")
                }
            }));
        }
        settled.insert(name.clone(), field.into());
    }
    Ok(settled.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled(definition: Value) -> Value {
        settle_runtime("f", &definition).unwrap().into()
    }

    #[test]
    fn definitions_get_one_form() {
        let script = json!({ "source": "emit(1)", "lang": "painless" });
        assert_eq!(
            settled(json!({ "type": "long", "script": "emit(1)", "on_script_error": "fail" })),
            json!({ "type": "long", "script": script })
        );
        let with = json!({ "source": "emit(params.x)", "params": { "x": 1 }, "options": {} });
        assert_eq!(
            settled(json!({ "type": "long", "script": with, "on_script_error": "continue" })),
            json!({
                "type": "long",
                "script": { "source": "emit(params.x)", "lang": "painless", "params": { "x": 1 } },
                "on_script_error": "continue",
            })
        );
        let several =
            json!({ "type": "composite", "script": "emit(1)", "fields": { "a": { "type": "ip" } } });
        assert_eq!(settled(several.clone())["fields"], several["fields"]);
    }

    #[test]
    fn definitions_that_make_no_sense_are_refused() {
        for (definition, wanted) in [
            (json!(null), "was set to null"),
            (json!([]), "but got a java.util.ArrayList"),
            (json!({}), "No type specified for runtime field [f]"),
            (json!({ "type": "text" }), "The mapper type [text] declared on runtime field [f]"),
            (json!({ "type": "long", "format": "x" }), "unknown parameter [format] on runtime field [f]"),
            (json!({ "type": "long", "script": null }), "must not have a [null] value"),
            (json!({ "type": "long", "script": 3 }), "should be a String or a Map"),
            (json!({ "type": "long", "script": { "id": "x" } }), "stored scripts are not supported"),
            (json!({ "type": "long", "on_script_error": "continue" }), "requires field [script]"),
            (json!({ "type": "long", "on_script_error": "x", "script": "1" }), "Unknown value [x]"),
            (json!({ "type": "long", "meta": { "x": 3 } }), "but got Integer[3] for field [f]"),
            (json!({ "type": "composite", "script": "1" }), "must declare its [fields]"),
            (json!({ "type": "composite", "fields": {} }), "must declare a [script]"),
            (
                json!({ "type": "composite", "script": "1", "fields": { "a": { "type": "ip", "script": "1" } } }),
                "Cannot use [script] parameter on sub-field [a] of composite field [f]",
            ),
        ] {
            let reason = settle_runtime("f", &definition).unwrap_err().to_string();
            assert!(reason.contains(wanted), "{definition}: {reason}");
        }
    }
}
