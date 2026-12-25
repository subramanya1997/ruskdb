//! What a field that the mapping does not know should be, going by its value.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::RangeInclusive;

use regex::Regex;
use ruskdb_common::{
    Dynamic, Error, FieldMapping, FieldType, IndexConfig, Kind, Mapping, Problem, Result, is_runtime_type,
    java_text, mapping_error, name_length, name_too_long, only_a_name, settle_runtime,
};
use ruskdb_dates::DateFormat;
use ruskdb_geo::{NOT_NUMBERS, points_in};
use serde_json::{Map, Value, json};

use crate::constant;
use crate::document::{NO_OBJECT, NOT_GIVEN, check_key, no_object, not_an_object, unreadable};
use crate::features::FeatureField;
use crate::flattened::{Flat, each_value};
use crate::mapper::{DocMapper, ignores_malformed, reading, takes_anything};
use crate::values::parse_double;
use crate::vectors::{self, VectorField};

/// Strings in one of these formats are dates, unless the mapping says
/// otherwise.
const DATES: &[&str] = &["strict_date_optional_time", "yyyy/MM/dd HH:mm:ss||yyyy/MM/dd||epoch_millis"];

/// Lists of this many numbers, all of them with decimals, are vectors.
const VECTOR_LENGTHS: RangeInclusive<usize> = 128..=4096;

/// The rules an index has for new fields.
pub(crate) struct Inference {
    templates: Vec<Template>,
    date_detection: bool,
    numeric_detection: bool,
    dates: Vec<DateFormat>,
    /// What texts become if no template is for them.
    text: FieldMapping,
    /// Characters a name may have, and whether fields with longer ones are
    /// left out rather than refused.
    max_name: Option<u64>,
    ignores_long_names: bool,
    /// Names a path may have, or one less if it is that of an object.
    max_depth: usize,
    /// How many fields there can still be, if others are to be left out.
    room: Option<usize>,
    /// The index without its mapping, for what fields leave to it.
    index: IndexConfig,
    /// The names of its runtime fields. Values found under them are theirs.
    runtime: HashSet<String>,
}

/// Finds the fields one document brings.
pub(crate) struct Finder<'a, 'd> {
    rules: &'a Inference,
    id: &'a str,
    chosen: Option<&'a Chosen>,
    /// Names that other fields go by.
    taken: &'a HashMap<String, String>,
    /// Whether those that can are to tell time series apart.
    dimensions: bool,
    /// The runtime fields it has brought so far.
    runtime: &'a mut Map<String, Value>,
    /// How many fields it has brought so far, of all kinds.
    brought: &'a mut usize,
    /// Paths of fields that are left out.
    ignored: &'a mut BTreeSet<Cow<'d, str>>,
}

/// The names of the dynamic templates that a document wants for new fields, by
/// the paths of those.
pub type Chosen = HashMap<String, String>;

/// One of the `dynamic_templates`.
struct Template {
    name: String,
    names: Patterns,
    paths: Patterns,
    types: Option<Vec<String>>,
    not_types: Vec<String>,
    mapping: Value,
    /// Whether that is the definition of a runtime field.
    is_runtime: bool,
}

/// What a value calls for that nothing is known of.
enum Found {
    Field(FieldMapping),
    Runtime(Map<String, Value>),
    /// An object that is not in the mapping, though its fields may be.
    Path,
}

/// Names to match, and names not to.
struct Patterns {
    wanted: Option<Vec<Regex>>,
    unwanted: Vec<Regex>,
}

impl Patterns {
    fn new(rule: &Map<String, Value>, wanted: &str, unwanted: &str, as_regex: bool) -> Result<Self> {
        let compile = |key: &str| -> Result<Option<Vec<Regex>>> {
            let Some(patterns) = rule.get(key) else { return Ok(None) };
            let pattern = |text: String| {
                let pattern = match as_regex {
                    true => format!("^(?:{text})$"),
                    false => format!("(?s)^{}$", regex::escape(&text).replace("\\*", ".*")),
                };
                Regex::new(&pattern)
                    .map_err(|_| mapping_error(format!("Pattern [{text}] of type [regex] is invalid.")))
            };
            strings(patterns).into_iter().map(pattern).collect::<Result<_>>().map(Some)
        };
        Ok(Self { wanted: compile(wanted)?, unwanted: compile(unwanted)?.unwrap_or_default() })
    }

    fn accept(&self, text: &str) -> bool {
        let one_of = |patterns: &[Regex]| patterns.iter().any(|p| p.is_match(text));
        self.wanted.as_ref().is_none_or(|p| one_of(p)) && !one_of(&self.unwanted)
    }
}

/// One string or a list of them.
fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().flat_map(strings).collect(),
        Value::String(text) => vec![text.clone()],
        other => vec![other.to_string()],
    }
}

impl Template {
    fn new(name: &str, rule: &Map<String, Value>) -> Result<Self> {
        let as_regex = rule.get("match_pattern").and_then(Value::as_str) == Some("regex");
        let types = |key: &str| rule.get(key).map(strings);
        let runtime = rule.get("runtime").filter(|runtime| !runtime.is_null());
        Ok(Self {
            name: name.to_string(),
            names: Patterns::new(rule, "match", "unmatch", as_regex)?,
            paths: Patterns::new(rule, "path_match", "path_unmatch", as_regex)?,
            types: types("match_mapping_type"),
            not_types: types("unmatch_mapping_type").unwrap_or_default(),
            mapping: runtime.or(rule.get("mapping")).cloned().unwrap_or_else(|| json!({})),
            is_runtime: runtime.is_some(),
        })
    }

    /// Whether it is for a field that no template was chosen for. One that says
    /// nothing of names or types it is for has to be chosen.
    fn matches(&self, path: &str, name: &str, detected: &str) -> bool {
        let is = |t: &String| t == "*" || t == detected;
        let is_for_some = self.names.wanted.is_some()
            || self.paths.wanted.is_some()
            || self.types.is_some()
            || !self.not_types.is_empty();
        is_for_some
            && !(self.is_runtime && detected == "object")
            && self.types.as_ref().is_none_or(|types| types.iter().any(is))
            && !self.not_types.iter().any(is)
            && self.names.accept(name)
            && self.paths.accept(path)
    }

    /// The field it makes, which would be of the type `kind` without it.
    fn field(&self, path: &str, name: &str, kind: &str) -> Result<FieldMapping> {
        let mut mapping = filled(&self.mapping, name, kind);
        // A template that leaves the type open is for values, too. What objects
        // do not take is for the fields in them.
        let is_open = mapping["type"] == "object" && self.mapping.get("type") != Some(&mapping["type"]);
        if let Some(options) = mapping.as_object_mut().filter(|_| is_open) {
            options.retain(|option, _| option == "type" || Kind::Object.takes(option));
        }
        FieldMapping::defined(path, mapping)
    }
}

/// `value` with the placeholders of dynamic templates filled in.
fn fill_in(value: &Value, name: &str, kind: &str) -> Value {
    let text =
        |s: &str| s.replace("{name}", name).replace("{dynamic_type}", kind).replace("{dynamicType}", kind);
    match value {
        Value::String(s) => text(s).into(),
        Value::Array(items) => items.iter().map(|v| fill_in(v, name, kind)).collect(),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (text(k), fill_in(v, name, kind))).collect())
        }
        other => other.clone(),
    }
}

/// What values are to dynamic templates, and the type that fits each.
const DETECTED: &[(&str, &str)] = &[
    ("object", "object"),
    ("string", "text"),
    ("long", "long"),
    ("double", "float"),
    ("boolean", "boolean"),
    ("date", "date"),
    ("binary", "binary"),
];

/// Those that runtime fields cannot be made of.
const NOT_RUNTIME: &[&str] = &["object", "binary"];

/// The type of the runtime field that fits values taken for this.
fn runtime_type(detected: &str) -> &str {
    if detected == "string" { "keyword" } else { detected }
}

/// Everything a dynamic template can say.
const RULES: &[&str] = &[
    "match",
    "unmatch",
    "path_match",
    "path_unmatch",
    "match_mapping_type",
    "unmatch_mapping_type",
    "match_pattern",
    "mapping",
    "runtime",
];

/// Refuses dynamic templates that make no sense, or that no field could come
/// from: else that shows when the first document has one.
pub(crate) fn check_templates(config: &IndexConfig) -> Result<()> {
    let templates = config.mapping.options.get("dynamic_templates").and_then(Value::as_array);
    for template in templates.into_iter().flatten() {
        check_template(config, template)?;
    }
    Ok(())
}

fn check_template(config: &IndexConfig, template: &Value) -> Result<(), Problem> {
    let malformed = |why: String| Problem::bad("mapper_parsing_exception", why);
    let illegal = |why: String| Problem::bad("illegal_argument_exception", why);
    let (name, rule) = match template.as_object().map(|named| (named.len(), named.iter().next())) {
        Some((1, Some((name, Value::Object(rule))))) => (name, rule),
        _ => return Err(malformed("A dynamic template must be defined with a name".into())),
    };
    if let Some(unknown) = rule.keys().find(|key| !RULES.contains(&key.as_str())) {
        return Err(illegal(format!("Illegal dynamic template parameter: [{unknown}]")));
    }
    let said = |key: &str| rule.get(key).filter(|value| !value.is_null());
    let (mapping, is_runtime) = match (said("mapping"), said("runtime")) {
        (Some(mapping), None) => (mapping, false),
        (None, Some(runtime)) => (runtime, true),
        (Some(_), Some(_)) => {
            return Err(malformed(format!(
                "mapping and runtime cannot be both specified in the same dynamic template [{name}]"
            )));
        }
        (None, None) => {
            return Err(malformed(format!("template [{name}] must have either mapping or runtime set")));
        }
    };
    let all: Vec<&str> = DETECTED.iter().map(|(detected, _)| *detected).collect();
    let mut types = all.clone();
    for key in ["match_mapping_type", "unmatch_mapping_type"] {
        let Some(given) = rule.get(key).map(strings).filter(|given| !given.iter().any(|one| one == "*"))
        else {
            continue;
        };
        if let Some(unknown) = given.iter().find(|one| !all.contains(&one.as_str())) {
            let possible = all.join(", ");
            return Err(illegal(format!(
                "No field type matched on [{unknown}], possible values are [{possible}]"
            )));
        }
        let of_none = given.iter().find(|one| is_runtime && NOT_RUNTIME.contains(&one.as_str()));
        if let Some(kind) = of_none.filter(|_| key == "match_mapping_type") {
            return Err(malformed(format!(
                "Dynamic template [{name}] defines a runtime field but type [{kind}] is not supported as runtime \
                 field"
            )));
        }
        let given = |one: &&str| given.iter().any(|given| given == one);
        types.retain(|one| given(one) == (key == "match_mapping_type"));
    }
    types.retain(|one| !is_runtime || !NOT_RUNTIME.contains(one));
    if let Some(pattern) = rule.get("match_pattern").map(java_text)
        && !matches!(pattern.as_str(), "simple" | "regex")
    {
        return Err(illegal(format!("No matching pattern matched on [{pattern}]")));
    }
    Template::new(name, rule).map_err(as_problem)?;
    // What it comes to depends on the field.
    if mapping.to_string().contains("{name}") {
        return Ok(());
    }
    let attempt = |detected: &&str| -> Result<(), Problem> {
        let kind = DETECTED.iter().find(|(one, _)| one == detected).map_or("object", |(_, kind)| kind);
        let path = format!("__dynamic__{name}");
        if is_runtime {
            let field = filled(mapping, "", runtime_type(detected));
            return match field.get("type").and_then(Value::as_str).filter(|kind| !is_runtime_type(kind)) {
                Some(kind) => Err(illegal(format!("No runtime field found for type [{kind}]"))),
                None => settle_runtime(&path, &field).map(|_| ()).map_err(as_problem),
            };
        }
        let mapping = filled(mapping, "", kind);
        let known = mapping.get("type").and_then(Value::as_str).map(|kind| (kind, Kind::parse(kind)));
        if let Some((kind, None)) = known {
            return Err(illegal(format!("No mapper found for type [{kind}]")));
        }
        let field = FieldMapping::defined(&path, mapping).map_err(as_problem)?;
        let alone = IndexConfig {
            name: config.name.clone(),
            format: config.format,
            settings: config.settings.clone(),
            analysis: config.analysis.clone(),
            mapping: Mapping { properties: [("field".to_string(), field)].into(), ..Mapping::default() },
            ..IndexConfig::default()
        };
        DocMapper::new(&alone).map(|_| ()).map_err(as_problem)
    };
    // It is enough if one of them works.
    let mut why = None;
    for detected in &types {
        match attempt(detected) {
            Ok(()) => return Ok(()),
            Err(error) => why = why.or(Some(error)),
        }
    }
    let Some(why) = why else { return Ok(()) };
    let reason = format!(
        "dynamic template [{name}] has invalid content [{}], attempted to validate it with the following \
         match_mapping_type: [{}]",
        written(rule),
        types.join(", ")
    );
    Err(illegal(reason).because(why))
}

/// A dynamic template in the order in which Elasticsearch writes it.
fn written(rule: &Map<String, Value>) -> String {
    let said = RULES.iter().filter_map(|key| rule.get(*key).map(|value| format!("\"{key}\":{value}")));
    format!("{{{}}}", said.collect::<Vec<_>>().join(","))
}

pub(crate) fn as_problem(error: Error) -> Problem {
    match error {
        Error::Problem(problem) => *problem,
        error => Problem::bad("illegal_argument_exception", error.to_string()),
    }
}

/// The mapping of a template for the field `name`, which would be of the
/// type `kind` without it.
fn filled(mapping: &Value, name: &str, kind: &str) -> Value {
    let mut mapping = fill_in(mapping, name, kind);
    if let Some(mapping) = mapping.as_object_mut() {
        mapping.entry("type").or_insert_with(|| kind.into());
    }
    mapping
}

/// The field that an index makes of texts.
fn text_field(config: &IndexConfig) -> FieldMapping {
    let is_on = |name: &str| config.setting(name).is_none() || config.is_set(name);
    if !is_on("mapping.dynamic_strings.auto_text") {
        return FieldMapping::new(Kind::Keyword);
    }
    let mut field = FieldMapping::new(Kind::Text);
    if is_on("mapping.dynamic_strings.auto_keyword_subfield") {
        field.fields.insert("keyword".into(), FieldMapping::new(Kind::Keyword).with("ignore_above", 256));
    }
    field
}

impl Inference {
    pub fn new(config: &IndexConfig) -> Result<Self> {
        let mapping = &config.mapping;
        let formats = |value: &Value| {
            let format = |f: String| DateFormat::parse_pattern(&f).map_err(|e| mapping_error(e.to_string()));
            strings(value).into_iter().map(format).collect::<Result<Vec<_>>>()
        };
        let templates = mapping.options.get("dynamic_templates").and_then(Value::as_array);
        let rules = templates.into_iter().flatten().filter_map(Value::as_object).flatten();
        Ok(Self {
            templates: rules
                .filter_map(|(name, rule)| Some((name, rule.as_object()?)))
                .map(|(name, rule)| Template::new(name, rule))
                .collect::<Result<_>>()?,
            date_detection: mapping.flag("date_detection", true),
            numeric_detection: mapping.flag("numeric_detection", false),
            dates: match mapping.options.get("dynamic_date_formats") {
                Some(value) => formats(value)?,
                None => formats(&json!(DATES))?,
            },
            text: text_field(config),
            max_depth: config.max_depth() as usize,
            room: config.room(),
            max_name: config.max_name(),
            ignores_long_names: config.ignores_long_names(),
            index: IndexConfig {
                format: config.format,
                settings: config.settings.clone(),
                ..IndexConfig::default()
            },
            runtime: mapping.runtime().map(|(name, _)| name.clone()).collect(),
        })
    }

    /// Looks for new fields of the document `id`, which has `chosen` templates
    /// for some, has already `brought` others, `runtime` fields among them, and
    /// had more `ignored`.
    #[allow(clippy::too_many_arguments)]
    pub fn finder<'a, 'd>(
        &'a self,
        id: &'a str,
        chosen: Option<&'a Chosen>,
        taken: &'a HashMap<String, String>,
        dimensions: bool,
        runtime: &'a mut Map<String, Value>,
        brought: &'a mut usize,
        ignored: &'a mut BTreeSet<Cow<'d, str>>,
    ) -> Finder<'a, 'd> {
        Finder { rules: self, id, chosen, taken, dimensions, runtime, brought, ignored }
    }

    /// Whether values at `path` are those of a runtime field that is known.
    pub fn is_runtime(&self, path: &str) -> bool {
        self.runtime.contains(path)
    }

    /// What the field at `path` with this value is to be, in an object that
    /// makes new ones runtime fields or not. `is_dimension` if it is to tell
    /// time series apart, unless it is a runtime field.
    fn field(
        &self,
        path: &str,
        name: &str,
        value: &Value,
        chosen: Option<&Template>,
        as_runtime: bool,
        is_dimension: bool,
    ) -> Result<Found> {
        let (detected, default) = self.detect(value);
        let runtime = |definition: Value| match definition.get("type").map(java_text) {
            Some(kind) if !is_runtime_type(&kind) => {
                Err(mapping_error(format!("failed to find type parsed [{kind}] for [{path}]")))
            }
            _ => settle_runtime(path, &definition).map(Found::Runtime),
        };
        let field = match chosen.or_else(|| self.template(path, name, detected)) {
            Some(template) if template.is_runtime => {
                return runtime(filled(&template.mapping, name, runtime_type(detected)));
            }
            Some(template) => template.field(path, name, default.kind.name())?,
            None if as_runtime && detected == "object" => return Ok(Found::Path),
            None if as_runtime => {
                return runtime(match default.text("format") {
                    Some(format) if detected == "date" => json!({ "type": "date", "format": format }),
                    _ => json!({ "type": runtime_type(detected) }),
                });
            }
            None if is_dimension && default.kind == Kind::Text => FieldMapping::new(Kind::Keyword),
            None if detected == "string" => self.text.clone(),
            None => default,
        };
        let field = if is_dimension && !field.is_alias() { field.as_dimension()? } else { field };
        Ok(Found::Field(field))
    }

    /// The first template that is for a field with values of this type.
    fn template(&self, path: &str, name: &str, detected: &str) -> Option<&Template> {
        self.templates.iter().find(|template| template.matches(path, name, detected))
    }

    /// What a template makes of objects, if there is one for them.
    fn kind_of_objects(&self, path: &str, name: &str, chosen: Option<&Template>) -> Result<Option<Kind>> {
        let template = chosen.or_else(|| self.template(path, name, "object"));
        let template = template.filter(|template| !template.is_runtime);
        template.map(|template| Ok(template.field(path, name, "object")?.kind)).transpose()
    }

    /// Whether a new list at `path` is to have points. What else the template
    /// says may not be for lists or objects, and is not asked here.
    fn makes_points(&self, path: &str, name: &str, chosen: Option<&Template>) -> bool {
        let template = chosen.or_else(|| self.template(path, name, "object"));
        let template = template.filter(|template| !template.is_runtime);
        let kind = template.and_then(|template| template.mapping.get("type"));
        kind.is_some_and(|kind| fill_in(kind, name, "object") == Kind::GeoPoint.name())
    }

    /// The field of vectors that a list is a value of, if it is one: because a
    /// template says so, or because it looks like one.
    fn vector(
        &self,
        path: &str,
        name: &str,
        items: &[Value],
        chosen: Option<&Template>,
        as_runtime: bool,
    ) -> Result<Option<FieldMapping>> {
        let Some(first @ Value::Number(_)) = items.first() else { return Ok(None) };
        let detected = self.detect(first).0;
        if let Some(template) = chosen.or_else(|| self.template(path, name, detected)) {
            if template.is_runtime {
                return Ok(None);
            }
            let field = template.field(path, name, detected)?;
            return Ok(Some(field).filter(|field| field.kind == Kind::DenseVector));
        }
        if as_runtime {
            return Ok(None);
        }
        let looks_like_one =
            VECTOR_LENGTHS.contains(&items.len()) && first.is_f64() && items.iter().all(Value::is_number);
        looks_like_one.then(|| FieldMapping::new(Kind::DenseVector).with_dims(items.len(), path)).transpose()
    }

    /// The type of a value as templates call it, and what it becomes if none
    /// of them applies.
    fn detect(&self, value: &Value) -> (&'static str, FieldMapping) {
        let text = match value {
            Value::Bool(_) => return ("boolean", FieldMapping::new(Kind::Boolean)),
            Value::Number(n) if n.is_f64() => return ("double", FieldMapping::new(Kind::Float)),
            Value::Number(_) => return ("long", FieldMapping::new(Kind::Long)),
            Value::String(text) => text,
            _ => return ("object", FieldMapping::new(Kind::Object)),
        };
        // Numbers are not taken for dates, although many formats would.
        let double = parse_double(text).is_some();
        let long = text.parse::<i64>().is_ok();
        if self.numeric_detection && long {
            return ("long", FieldMapping::new(Kind::Long));
        }
        if self.numeric_detection && double {
            return ("double", FieldMapping::new(Kind::Float));
        }
        if self.date_detection
            && !double
            && let Some(format) = self.dates.iter().find(|format| format.parse(text, None).is_ok())
        {
            let date = FieldMapping::new(Kind::Date);
            return match format.pattern() {
                "strict_date_optional_time" => ("date", date),
                other => ("date", date.with("format", other)),
            };
        }
        ("string", FieldMapping::new(Kind::Text))
    }
}

/// The error of a document with a field that its template cannot make.
fn no_field(why: Error) -> Error {
    let why = as_problem(why);
    let reason = format!("failed to parse: {}", why.reason);
    Problem::bad("document_parsing_exception", reason).because(why).into()
}

pub(crate) fn full_name(parent: &str, key: &str) -> String {
    if parent.is_empty() { key.to_string() } else { format!("{parent}.{key}") }
}

/// Whether a value of a field of this type can be an object.
fn takes_objects(kind: Kind) -> bool {
    matches!(kind, Kind::Flattened | Kind::GeoPoint | Kind::RankFeatures | Kind::SparseVector)
        || kind.ends().is_some()
}

impl<'a> Finder<'a, '_> {
    /// The template that the document wants for the new field at `path`.
    fn chosen(&self, path: &str) -> Result<Option<&'a Template>> {
        let Some(name) = self.chosen.and_then(|chosen| chosen.get(path)) else { return Ok(None) };
        let template = self.rules.templates.iter().find(|template| template.name == *name);
        template.map(Some).ok_or_else(|| {
            let reason =
                format!("Can't find dynamic template for dynamic template name [{name}] of field [{path}]");
            Problem::bad("document_parsing_exception", reason).into()
        })
    }

    /// Adds to `fields`, which are those of the object at `parent`, what the
    /// value of `key` calls for. The object is as `dynamic` as it says or as
    /// what is around it, which is to say that it takes new fields.
    pub fn add(
        &mut self,
        fields: &mut BTreeMap<String, FieldMapping>,
        dynamic: Dynamic,
        parent: &str,
        key: &str,
        value: &Value,
    ) -> Result<()> {
        // Names of the mapping are not looked at again.
        check_key(key)?;
        if let Some((first, rest)) = key.split_once('.') {
            self.check_depth(parent, key, value)?;
            let inner = Map::from_iter([(rest.to_string(), value.clone())]);
            return self.add(fields, dynamic, parent, first, &Value::Object(inner));
        }
        self.add_named(fields, dynamic, parent, key, value, false)
    }

    /// The same for an object whose fields have names with dots.
    pub fn add_dotted(
        &mut self,
        fields: &mut BTreeMap<String, FieldMapping>,
        dynamic: Dynamic,
        parent: &str,
        key: &str,
        value: &Value,
    ) -> Result<()> {
        let Value::Object(object) = value else {
            return self.add_named(fields, dynamic, parent, key, value, true);
        };
        let kind = match fields.get(key) {
            Some(known) => Some(known.kind),
            None => {
                let path = full_name(parent, key);
                let chosen = self.chosen(&path)?;
                self.rules.kind_of_objects(&path, key, chosen).map_err(no_field)?
            }
        };
        if kind == Some(Kind::Nested) {
            let around = if parent.is_empty() { "_doc" } else { parent };
            let reason = format!(
                "Tried to add nested object [{key}] to object [{around}] which does not support subobjects"
            );
            return Err(Problem::bad("document_parsing_exception", reason).into());
        }
        if kind.is_some_and(takes_objects) {
            return self.add_named(fields, dynamic, parent, key, value, true);
        }
        self.check_depth(parent, key, value)?;
        object.iter().try_for_each(|(inner, value)| {
            check_key(inner)?;
            self.add_dotted(fields, dynamic, parent, &format!("{key}.{inner}"), value)
        })
    }

    fn check_depth(&self, parent: &str, key: &str, value: &Value) -> Result<()> {
        // Before anything is done for each of the objects around it.
        let names = parent.split('.').filter(|name| !name.is_empty()).chain(key.split('.'));
        let depth = names.clone().count() + usize::from(value.is_object());
        let max = self.rules.max_depth;
        if depth > max {
            let object = names.take(max).collect::<Vec<_>>().join(".");
            let why =
                format!("Limit of mapping depth [{max}] has been exceeded due to object field [{object}]");
            let cause = Problem::bad("mapper_parsing_exception", why.clone());
            let reason = format!("failed to parse: {why}");
            return Err(Problem::bad("document_parsing_exception", reason).because(cause).into());
        }
        Ok(())
    }

    /// What `add` does for a key that is the name of a field, which only has
    /// dots if the names are `dotted`.
    fn add_named(
        &mut self,
        fields: &mut BTreeMap<String, FieldMapping>,
        dynamic: Dynamic,
        parent: &str,
        key: &str,
        value: &Value,
        dotted: bool,
    ) -> Result<()> {
        self.check_depth(parent, key, value)?;
        if value.is_null() {
            return Ok(());
        }
        let path = full_name(parent, key);
        if self.taken.contains_key(&path) {
            return Ok(());
        }
        if let Some(max) = self.rules.max_name.filter(|max| name_length(key) > *max) {
            if !self.rules.ignores_long_names {
                return Err(name_too_long(key, max).into());
            }
            self.ignored.insert(path.into());
            return Ok(());
        }
        let is_new = !fields.contains_key(key) && !self.rules.runtime.contains(&path);
        let chosen = if is_new { self.chosen(&path)? } else { None };
        let mut vector = None;
        if let Value::Array(items) = value {
            let as_runtime = dynamic == Dynamic::Runtime;
            vector = self.rules.vector(&path, key, items, chosen, as_runtime).map_err(no_field)?;
            // Otherwise only for points it matters what a list is as a whole.
            let has_points = match fields.get(key) {
                Some(known) => known.kind == Kind::GeoPoint,
                None => self.rules.makes_points(&path, key, chosen),
            };
            if vector.is_none() && (!has_points || items.is_empty()) {
                return items.iter().try_for_each(|item| match dotted {
                    true => self.add_dotted(fields, dynamic, parent, key, item),
                    false => self.add_named(fields, dynamic, parent, key, item, false),
                });
            }
        }
        let field = match fields.entry(key.to_string()) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                if self.rules.runtime.contains(&path) && !value.is_object() {
                    return Ok(());
                }
                let room = self.rules.room.map(|room| room.saturating_sub(*self.brought));
                // Once left out it stays out, even if another of its values
                // would make a smaller field.
                if room.is_some() && self.ignored.contains(path.as_str()) {
                    return Ok(());
                }
                let as_runtime = dynamic == Dynamic::Runtime;
                let takes_no_room = self.runtime.contains_key(&path) || (as_runtime && value.is_object());
                let found = match room {
                    Some(0) if !takes_no_room => None,
                    _ if vector.is_some() => vector,
                    _ => match self
                        .rules
                        .field(&path, key, value, chosen, as_runtime, self.dimensions)
                        .map_err(no_field)?
                    {
                        Found::Field(field) if field.is_alias() => return Err(only_a_name("write", &path)),
                        Found::Field(field) => Some(field),
                        Found::Runtime(_) if value.is_object() => {
                            let kind = FieldMapping::new(Kind::Object).kind;
                            return Err(unreadable(&path, kind, self.id, value, NO_OBJECT.into()));
                        }
                        Found::Runtime(field) => {
                            // Of several values the last one counts.
                            if self.runtime.insert(path, field.into()).is_none() {
                                *self.brought += 1;
                            }
                            return Ok(());
                        }
                        Found::Path => {
                            let mut object = FieldMapping::new(Kind::Object);
                            for (key, value) in value.as_object().into_iter().flatten() {
                                self.add(&mut object.properties, dynamic, &path, key, value)?;
                            }
                            // Only there if a template has put a field in it.
                            if !object.properties.is_empty() {
                                *self.brought += 1;
                                new.insert(object);
                            }
                            return Ok(());
                        }
                    },
                };
                let fits = |field: &FieldMapping| room.is_none_or(|room| field.num_fields() <= room);
                let Some(field) = found.filter(fits) else {
                    self.ignored.insert(path.into());
                    return Ok(());
                };
                *self.brought += field.num_fields();
                new.insert(field)
            }
        };
        match value {
            _ if field.kind == Kind::ConstantKeyword => {
                if let Some(told) = constant::take(&path, field, self.id, value)? {
                    *field = told;
                }
                Ok(())
            }
            _ if !field.kind.is_object() => self.check(field, &path, value),
            _ if !field.flag("enabled", true) => Ok(()),
            // It is new, so it takes any field unless its template says
            // otherwise.
            Value::Object(object) => match (field.dynamic().unwrap_or(dynamic), object.keys().next()) {
                (dynamic @ (Dynamic::True | Dynamic::Runtime), _) => {
                    let dotted = field.is_dotted();
                    let around = std::mem::replace(&mut self.dimensions, field.has_dimensions());
                    let done = object.iter().try_for_each(|(key, value)| match dotted {
                        true => {
                            check_key(key)?;
                            self.add_dotted(&mut field.properties, dynamic, &path, key, value)
                        }
                        false => self.add(&mut field.properties, dynamic, &path, key, value),
                    });
                    self.dimensions = around;
                    done
                }
                (Dynamic::Strict, Some(key)) => Err(not_allowed(&path, key).into()),
                _ => Ok(()),
            },
            _ => Err(not_an_object(&path)),
        }
    }

    /// Refuses the document if the new field could not take this value. The
    /// field would be there to stay without a document that has it.
    fn check(&self, field: &FieldMapping, path: &str, value: &Value) -> Result<()> {
        if let Some(field) = VectorField::new(path, field) {
            return vectors::take(&field, self.id, value).map(|_| ());
        }
        if field.kind.has_features() {
            return FeatureField::check(path, field, self.id, value);
        }
        if field.options.contains_key("script") {
            return Err(unreadable(path, field.kind, self.id, value, NOT_GIVEN.into()));
        }
        for (name, sub_field) in field.fields.iter().filter(|(_, field)| field.constant().is_some()) {
            constant::take(&format!("{path}.{name}"), sub_field, self.id, value)?;
        }
        let sure = match (field.kind.field_type(), value) {
            // Refused, but not for the value.
            (None, _) => true,
            (_, value) if takes_anything(field) => !value.is_object(),
            (Some(FieldType::Long), Value::Number(n)) => field.kind == Kind::Long && n.is_i64(),
            (Some(FieldType::Boolean), Value::Bool(_)) => true,
            _ => false,
        };
        if sure || ignores_malformed(&self.rules.index, field) {
            return Ok(());
        }
        if field.kind == Kind::GeoPoint {
            let reading = reading(&self.rules.index, path, field)?;
            return points_in(value).try_for_each(|point| {
                let (value, read) = match point {
                    Ok(Value::Null) => return Ok(()),
                    Ok(point) => (point, reading.read(point).map(|_| ())),
                    Err(list) => (list, Err(NOT_NUMBERS.into())),
                };
                read.map_err(|why| unreadable(path, field.kind, self.id, value, why))
            });
        }
        if let Some(flat) = Flat::of(field) {
            if !value.is_object() {
                return Err(no_object(path, self.id, value));
            }
            return each_value(None, None, value, flat.depth_limit, &mut |key, found, value| match found
                .refused(path, flat, key)
            {
                Some(why) => Err(unreadable(path, field.kind, self.id, value, why)),
                None => Ok(()),
            });
        }
        match reading(&self.rules.index, path, field)?.read(value) {
            Ok(_) => Ok(()),
            Err(why) => Err(unreadable(path, field.kind, self.id, value, why)),
        }
    }
}

/// Refuses a document with a field that a strict mapping does not have.
pub(crate) fn not_allowed(parent: &str, name: &str) -> Problem {
    let parent = if parent.is_empty() { "_doc" } else { parent };
    Problem::bad(
        "strict_dynamic_mapping_exception",
        format!("mapping set to strict, dynamic introduction of [{name}] within [{parent}] is not allowed"),
    )
}

#[cfg(test)]
mod tests {
    use ruskdb_common::Mapping;

    use super::*;

    fn inferred(mapping: Value, document: Value) -> Value {
        let mapping = Mapping::from_request(&mapping).unwrap();
        let dynamic = mapping.dynamic().unwrap_or_default();
        let rules = Inference::new(&IndexConfig { mapping, ..Default::default() }).unwrap();
        let (mut fields, mut runtime) = (BTreeMap::new(), Map::new());
        let (mut brought, mut ignored) = (0, BTreeSet::new());
        for (key, value) in document.as_object().unwrap() {
            let none = HashMap::new();
            let mut finder = rules.finder("1", None, &none, false, &mut runtime, &mut brought, &mut ignored);
            finder.add(&mut fields, dynamic, "", key, value).unwrap();
        }
        let mut fields = serde_json::to_value(&fields).unwrap();
        if !runtime.is_empty() {
            fields["runtime"] = runtime.into();
        }
        fields
    }

    #[test]
    fn runtime_fields_are_made_where_they_are_wanted() {
        let mapping = json!({
            "dynamic": "runtime", "dynamic_date_formats": ["yyyy/MM/dd"], "runtime": { "known": { "type": "ip" } },
            "dynamic_templates": [
                { "words": { "match": "w_*", "mapping": { "type": "keyword" } } },
                { "sizes": { "match": "s_*", "runtime": { "type": "double", "script": "emit(1); // {name}" } } },
                { "plain": { "match": "p_*", "mapping": { "type": "object", "dynamic": true } } },
            ],
        });
        let document = json!({
            "word": "x", "whole": 1, "part": 1.5, "flag": false, "day": "2020/01/02", "none": null, "no": [],
            "list": [2, "x"], "in": { "one": { "two": "x" }, "w_a": "x" }, "of.it": [{ "a": 1 }, { "b": 2 }],
            "s_a": "x", "s_b": { "c": 1 }, "p_a": { "b": 1 }, "known": 5, "w_b": 5,
        });
        let long = json!({ "type": "long" });
        let expected = json!({
            "in": { "properties": { "w_a": { "type": "keyword" } } },
            "p_a": { "dynamic": "true", "properties": { "b": long } },
            "w_b": { "type": "keyword" },
            "runtime": {
                "word": { "type": "keyword" }, "whole": long, "part": { "type": "double" },
                "flag": { "type": "boolean" }, "day": { "type": "date", "format": "yyyy/MM/dd" },
                "list": { "type": "keyword" }, "in.one.two": { "type": "keyword" }, "of.it.a": long, "of.it.b": long,
                "s_a": { "type": "double", "script": { "source": "emit(1); // s_a", "lang": "painless" } },
                "s_b.c": long,
            },
        });
        assert_eq!(inferred(mapping, document), expected);
        // Else only where a template says so.
        let mapping =
            json!({ "dynamic_templates": [{ "t": { "match_mapping_type": "long", "runtime": {} } }] });
        let expected = json!({
            "b": { "type": "boolean" }, "o": { "properties": { "b": { "type": "boolean" } } },
            "runtime": { "a": long, "o.a": long },
        });
        assert_eq!(inferred(mapping, json!({ "a": 1, "b": true, "o": { "a": 1, "b": true } })), expected);
    }

    #[test]
    fn templates_may_have_options_that_lists_do_not() {
        let document = json!({ "t": ["x"], "n": [1, 2], "b": [true], "none": [], "d": ["2020-01-01"] });
        for (key, option, rule) in [
            (
                "doc_values",
                json!(false),
                json!({ "match_mapping_type": "*", "mapping": { "type": "{dynamic_type}" } }),
            ),
            (
                "index",
                json!(false),
                json!({ "match_mapping_type": "*", "mapping": { "type": "{dynamic_type}" } }),
            ),
            (
                "store",
                json!(true),
                json!({ "match_mapping_type": "*", "mapping": { "type": "{dynamicType}" } }),
            ),
            ("index", json!(false), json!({ "match": "*", "mapping": {} })),
        ] {
            let mut rule = rule;
            rule["mapping"][key] = option.clone();
            let found = inferred(json!({ "dynamic_templates": [{ "all": rule }] }), document.clone());
            let kinds = json!({ "t": "text", "n": "long", "b": "boolean", "d": "date" });
            for (name, kind) in kinds.as_object().unwrap() {
                assert_eq!(found[name]["type"], *kind, "{rule}");
                // Text has no such option to begin with.
                assert!(name == "t" || found[name][key] == option, "{rule} {found}");
            }
            assert!(found.get("none").is_none(), "{found}");
        }
        // Objects have some of the options, and leave the others to the fields in them.
        for (rule, object, inner) in [
            (json!({ "doc_values": false }), json!({}), json!({ "doc_values": false })),
            (json!({ "type": "{dynamic_type}", "store": true }), json!({}), json!({ "store": true })),
            (
                json!({ "synthetic_source_keep": "all", "index": false }),
                json!({ "synthetic_source_keep": "all" }),
                json!({ "synthetic_source_keep": "all", "index": false }),
            ),
        ] {
            let rules = json!({ "dynamic_templates": [{ "all": { "match": "*", "mapping": rule } }] });
            for document in [json!({ "o": { "z": 1 } }), json!({ "o": [{ "z": 1 }] })] {
                let found = inferred(rules.clone(), document);
                let (mut object, mut inner) = (object.clone(), inner.clone());
                inner["type"] = json!("long");
                object["properties"] = json!({ "z": inner });
                assert_eq!(found, json!({ "o": object }));
            }
        }
        let off =
            json!({ "dynamic_templates": [{ "all": { "match": "*", "mapping": { "enabled": false } } }] });
        let found = inferred(off, json!({ "o": { "z": 1 } }));
        assert_eq!(found, json!({ "o": { "type": "object", "enabled": false } }));
        // And points still are.
        let rule = json!({ "match": "p*", "mapping": { "type": "geo_{name}int", "index": false } });
        let found = inferred(json!({ "dynamic_templates": [{ "p": rule }] }), json!({ "po": [1.5, 2.5] }));
        assert_eq!(found, json!({ "po": { "type": "geo_point", "index": false } }));
    }

    #[test]
    fn types_follow_the_values() {
        let text =
            json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
        let document = json!({
            "text": "abc", "year": "2015", "whole": 3, "part": [null, 1.5, 2], "flag": true, "none": null,
            "no": [], "empty": {}, "day": "2015-01-01", "user.name": "x", "user": { "age": 1 },
            "list": [{ "a": 1 }, { "b": false }],
        });
        let expected = json!({
            "text": text, "year": text, "whole": { "type": "long" }, "part": { "type": "float" },
            "flag": { "type": "boolean" }, "empty": { "type": "object" }, "day": { "type": "date" },
            "user": { "properties": { "name": text, "age": { "type": "long" } } },
            "list": { "properties": { "a": { "type": "long" }, "b": { "type": "boolean" } } },
        });
        assert_eq!(inferred(json!({}), document), expected);
        let numbers =
            inferred(json!({ "numeric_detection": true }), json!({ "a": "5", "b": "1.5", "c": "x" }));
        assert_eq!(numbers["a"]["type"], "long");
        assert_eq!(numbers["b"]["type"], "float");
        assert_eq!(numbers["c"]["type"], "text");
        let plain = inferred(json!({ "date_detection": false }), json!({ "a": "2015-01-01" }));
        assert_eq!(plain["a"]["type"], "text");
    }

    #[test]
    fn templates_come_first() {
        let mapping = json!({ "dynamic_templates": [
            { "codes": { "match": ["*_code", "*_id"], "unmatch": "old_*", "mapping": { "type": "keyword" } } },
            { "sizes": { "path_match": "size.*", "match_mapping_type": "long",
                         "mapping": { "type": "{dynamic_type}", "copy_to": "{name}_all" } } },
            { "shorts": { "match_pattern": "regex", "match": "^n\\d+$", "mapping": { "type": "short" } } },
            { "closed": { "match_mapping_type": "object", "match": "raw", "mapping": { "dynamic": false } } },
            { "words": { "match_mapping_type": "string", "mapping": { "norms": false } } },
        ]});
        let document = json!({
            "part_code": 5, "old_code": 5, "size": { "mm": 3, "in": 0.5 }, "n12": 1, "nx": 1,
            "raw": { "a": 1 }, "name": "x",
        });
        let expected = json!({
            "part_code": { "type": "keyword" }, "old_code": { "type": "long" },
            "size": { "properties": {
                "mm": { "type": "long", "copy_to": ["mm_all"] }, "in": { "type": "float" },
            }},
            "n12": { "type": "short" }, "nx": { "type": "long" },
            "raw": { "type": "object", "dynamic": "false" }, "name": { "type": "text", "norms": false },
        });
        assert_eq!(inferred(mapping, document), expected);
    }

    #[test]
    fn templates_can_make_points() {
        let mapping = json!({ "dynamic_templates": [
            { "points": { "match": "at*", "mapping": { "type": "geo_point" } } },
        ]});
        let document = json!({
            "at_object": { "lat": 1, "lon": 2 }, "at_text": "1,2", "at_pair": [2, 1],
            "at_list": [[2, 1], [3, 4]], "at_objects": [{ "lat": 1, "lon": 2 }], "far": { "lat": 1 },
        });
        let point = json!({ "type": "geo_point" });
        let expected = json!({
            "at_object": point, "at_text": point, "at_pair": point, "at_list": point, "at_objects": point,
            "far": { "properties": { "lat": { "type": "long" } } },
        });
        assert_eq!(inferred(mapping, document), expected);
    }
}
