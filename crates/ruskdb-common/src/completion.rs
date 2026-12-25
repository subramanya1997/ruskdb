//! The options of `completion` fields, whose texts are suggested to those
//! who type how they begin.

use ruskdb_geo::{metres_in, metres_of};
use serde_json::{Map, Value};

use crate::mapping::{FieldMapping, java_text};
use crate::{Error, Kind, Problem, Result, mapping_error};

/// Contexts that a field may have.
const MOST_CONTEXTS: usize = 10;
/// Letters of a geohash that a context has unless it says how many.
const USUAL_LETTERS: usize = 6;

/// What a mapping says about a `completion` field.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionOptions {
    /// Whether what is between two words counts.
    pub separators: bool,
    /// Whether words that the analyzer takes out leave a gap.
    pub increments: bool,
    /// UTF-16 units of a text that are kept.
    pub longest: usize,
    pub contexts: Vec<Context>,
}

/// Something that narrows down what is suggested.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    pub name: String,
    pub kind: ContextKind,
    /// The field that has it, for texts that come without.
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ContextKind {
    Category,
    /// Cells with so many letters.
    Geo(usize),
}

impl CompletionOptions {
    pub fn of(field: &FieldMapping) -> Option<Self> {
        if field.kind != Kind::Completion {
            return None;
        }
        let contexts = field.options.get("contexts").and_then(Value::as_array);
        Some(Self {
            separators: field.flag("preserve_separators", true),
            increments: field.flag("preserve_position_increments", true),
            longest: field.options.get("max_input_length").and_then(Value::as_u64).unwrap_or(50) as usize,
            contexts: contexts.into_iter().flatten().filter_map(Context::of).collect(),
        })
    }

    /// The contexts that take their values from other fields.
    pub fn paths(&self) -> impl Iterator<Item = (&Context, &str)> {
        self.contexts.iter().filter_map(|context| Some((context, context.path.as_deref()?)))
    }
}

impl Context {
    /// Reads one that has been settled.
    fn of(options: &Value) -> Option<Self> {
        let kind = match options["type"].as_str()?.to_ascii_uppercase().as_str() {
            "GEO" => ContextKind::Geo(options["precision"].as_u64()? as usize),
            _ => ContextKind::Category,
        };
        let path = options["path"].as_str().map(str::to_string);
        Some(Self { name: options["name"].as_str()?.to_string(), kind, path })
    }
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

fn unreadable(reason: impl Into<String>) -> Error {
    Error::from(Problem::bad("parse_exception", reason))
}

/// Letters of the smallest geohash cell that a distance fits into, or a
/// number of letters.
pub fn letters_of(precision: &Value) -> Result<usize, Problem> {
    let text = match precision {
        Value::Number(number) => {
            return number.as_i64().and_then(|letters| usize::try_from(letters).ok()).ok_or_else(|| {
                illegal(format!("precision must be a number of letters or a distance, but was [{number}]"))
            });
        }
        Value::String(text) => text.trim(),
        other => return Err(illegal(format!("invalid precision [{}]", java_text(other)))),
    };
    let metres = metres_of(text, metres_in("m").unwrap_or(1.0))
        .ok()
        .filter(|metres| *metres >= 0.0)
        .ok_or_else(|| illegal(format!("invalid precision [{text}]")))?;
    // The earth around the equator, and from pole to pole by that.
    const AROUND: f64 = 2.0 * std::f64::consts::PI * 6_378_137.0;
    const RATIO: f64 = 1.0 + std::f64::consts::PI * 6_356_752.314_245 / AROUND;
    // How often the longitude can be halved.
    let halves = (AROUND * RATIO / metres.max(1e-12)).ceil().log2().floor() as usize;
    Ok((1..=24).rev().find(|letters: &usize| (letters * 5).div_ceil(2) <= halves).unwrap_or(1))
}

/// Checks the options of a `completion` field and fills in those that are not
/// given: such a field tells them all.
pub(crate) fn settle(field: &mut FieldMapping) -> Result<()> {
    let options = &mut field.options;
    if let Some(longest) = options.remove("max_input_len") {
        options.entry("max_input_length").or_insert(longest);
    }
    let analyzer = options.entry("analyzer").or_insert_with(|| "simple".into()).clone();
    if options.get("search_analyzer") == Some(&analyzer) {
        options.remove("search_analyzer");
    }
    for option in ["preserve_separators", "preserve_position_increments"] {
        options.entry(option).or_insert(true.into());
    }
    let longest = options.entry("max_input_length").or_insert_with(|| 50.into());
    let text = java_text(longest);
    match text.trim().parse::<i32>() {
        Ok(number @ 1..) => *longest = number.into(),
        Ok(number) => {
            let why = format!("[max_input_length] must be > 0 but was [{number}]");
            return Err(illegal(why).into());
        }
        Err(_) => {
            let why = Problem::bad("number_format_exception", format!("For input string: \"{text}\""));
            return Err(illegal(format!("Failed to parse value [{text}] as an integer")).because(why).into());
        }
    }
    if let Some(contexts) = options.get_mut("contexts") {
        let given = match contexts.take() {
            Value::Array(contexts) => contexts,
            one => vec![one],
        };
        if given.is_empty() {
            return Err(unreadable("expected at least one context mapping"));
        }
        if given.len() > MOST_CONTEXTS {
            return Err(illegal(format!(
                "Limit of total context mappings [{MOST_CONTEXTS}] has been exceeded"
            ))
            .into());
        }
        *contexts = given.into_iter().map(context).collect::<Result<Vec<_>>>()?.into();
    }
    Ok(())
}

/// A context as it is told.
fn context(given: Value) -> Result<Value> {
    let Value::Object(mut given) = given else {
        return Err(unreadable("context mapping has to be an object"));
    };
    let mut wanted = |option: &str| match given.remove(option) {
        Some(value) if !value.is_null() => Ok(java_text(&value)),
        _ => Err(unreadable(format!("missing [{option}] in context mapping"))),
    };
    let (name, kind) = (wanted("name")?, wanted("type")?);
    let mut told = Map::new();
    told.insert("name".into(), name.as_str().into());
    match kind.to_lowercase().as_str() {
        "category" => drop(told.insert("type".into(), "CATEGORY".into())),
        "geo" => {
            told.insert("type".into(), "GEO".into());
            let letters = given.remove("precision").map(|precision| letters_of(&precision)).transpose()?;
            let letters = letters.unwrap_or(USUAL_LETTERS);
            if letters == 0 {
                return Err(illegal("[precision] of a geo context has to be at least 1").into());
            }
            told.insert("precision".into(), letters.into());
        }
        _ => return Err(illegal(format!("No context type for [{kind}]")).into()),
    }
    if let Some(path) = given.remove("path") {
        told.insert("path".into(), java_text(&path).into());
    }
    if let Some((option, value)) = given.iter().next() {
        return Err(mapping_error(format!(
            "Mapping definition for [{name}] has unsupported parameters:  [{option} : {}]",
            java_text(value)
        )));
    }
    Ok(Value::Object(told))
}

/// How an option is told where one that may not change does.
pub(crate) fn said(option: &str, value: Option<&Value>) -> String {
    match (option, value) {
        (_, None) => "null".into(),
        ("contexts", Some(Value::Array(contexts))) => {
            let each = contexts.iter().map(|context| {
                let options = context.as_object().into_iter().flatten();
                let options = options.map(|(name, value)| format!("{name}={}", java_text(value)));
                format!("{{{}}}", options.collect::<Vec<_>>().join(", "))
            });
            format!("[{}]", each.collect::<Vec<_>>().join(", "))
        }
        (_, Some(value)) => java_text(value),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn field(options: Value) -> Result<FieldMapping> {
        FieldMapping::defined("f", options)
    }

    #[test]
    fn options_are_told_in_full() {
        let usual = json!({
            "type": "completion", "analyzer": "simple", "preserve_separators": true,
            "preserve_position_increments": true, "max_input_length": 50,
        });
        let told = |options: Value| serde_json::to_value(field(options).unwrap()).unwrap();
        assert_eq!(told(json!({ "type": "completion" })), usual);
        assert_eq!(told(json!({ "type": "completion", "search_analyzer": "simple" })), usual);
        let short = told(json!({ "type": "completion", "max_input_len": "7", "search_analyzer": "keyword" }));
        assert_eq!((&short["max_input_length"], &short["search_analyzer"]), (&json!(7), &json!("keyword")));
        let contexts =
            |given: Value| told(json!({ "type": "completion", "contexts": given }))["contexts"].clone();
        assert_eq!(
            contexts(json!({ "name": "c", "type": "category", "path": "p" })),
            json!([{ "name": "c", "type": "CATEGORY", "path": "p" }])
        );
        assert_eq!(
            contexts(
                json!([{ "name": "g", "type": "geo", "precision": "5km" }, { "name": "h", "type": "GEO" }])
            ),
            json!([{ "name": "g", "type": "GEO", "precision": 5 }, { "name": "h", "type": "GEO", "precision": 6 }])
        );
        // What is told can be given again.
        let mapping =
            field(json!({ "type": "completion", "contexts": [{ "name": "g", "type": "geo" }] })).unwrap();
        assert_eq!(field(serde_json::to_value(&mapping).unwrap()).unwrap(), mapping);
        let options = CompletionOptions::of(&mapping).unwrap();
        assert_eq!(options.contexts, [Context { name: "g".into(), kind: ContextKind::Geo(6), path: None }]);

        let many: Vec<Value> =
            (0..11).map(|n| json!({ "name": n.to_string(), "type": "category" })).collect();
        for (option, value, why) in [
            ("max_input_length", json!(0), "[max_input_length] must be > 0 but was [0]"),
            ("store", json!(true), "unknown parameter [store] on mapper [f] of type [completion]"),
            ("boost", json!(2), "Unknown parameter [boost] on mapper [f]"),
            ("contexts", json!([]), "expected at least one context mapping"),
            ("contexts", json!([{ "name": "c" }]), "missing [type] in context mapping"),
            ("contexts", json!([{ "type": "geo" }]), "missing [name] in context mapping"),
            ("contexts", json!([{ "name": "c", "type": "x" }]), "No context type for [x]"),
            ("contexts", json!([{ "name": "c", "type": "category", "precision": 3 }]), "[precision : 3]"),
            ("contexts", json!(many), "has been exceeded"),
        ] {
            let mut options = json!({ "type": "completion" });
            options[option] = value;
            let error = field(options).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn what_cannot_change() {
        let merged = |new: Value| {
            let mut mapping = field(json!({ "type": "completion" }))?;
            mapping.merge(&field(new)?, "f", crate::Dynamic::True)?;
            Ok::<_, Error>(mapping)
        };
        let longer =
            merged(json!({ "type": "completion", "max_input_length": 9, "search_analyzer": "keyword" }));
        assert_eq!(CompletionOptions::of(&longer.unwrap()).unwrap().longest, 9);
        for (option, value, why) in [
            ("analyzer", json!("standard"), "parameter [analyzer] from [simple] to [standard]"),
            ("preserve_separators", json!(false), "[preserve_separators] from [true] to [false]"),
            ("contexts", json!({ "name": "c", "type": "category" }), "[contexts] from [null] to [[{name=c"),
        ] {
            let mut options = json!({ "type": "completion" });
            options[option] = value;
            let error = merged(options).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }

    /// What Elasticsearch 9.6 makes of these distances.
    #[test]
    fn cells_for_distances() {
        for (distance, letters) in [
            ("0m", 24),
            ("1mm", 14),
            ("1cm", 12),
            ("10cm", 11),
            ("1m", 10),
            ("5m", 9),
            ("7", 9),
            ("12", 8),
            ("20m", 8),
            ("40m", 8),
            ("100m", 7),
            ("150m", 7),
            ("300", 6),
            ("500m", 6),
            ("1km", 6),
            ("1mi", 6),
            ("2km", 5),
            ("5km", 5),
            ("10km", 4),
            ("39km", 4),
            ("78km", 3),
            ("156km", 3),
            ("500km", 2),
            ("1000km", 2),
            ("2500km", 1),
            ("40000km", 1),
        ] {
            assert_eq!(letters_of(&distance.into()).unwrap(), letters, "{distance}");
        }
        assert_eq!(letters_of(&4.into()).unwrap(), 4);
        assert!(letters_of(&"far".into()).is_err());
    }
}
