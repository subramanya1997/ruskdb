//! Runtime fields: their values are kept nowhere, but made by a script or
//! taken from the source whenever somebody asks for them.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, FieldMapping, Kind, Problem, Result, StoredScripts};
use ruskdb_dates::DateFormat;
use ruskdb_geo::Rules;
use ruskdb_script::{Asked, Context, Script};
use serde_json::{Map, Value};

use crate::values::{DATE_FORMAT, Reading};

/// Where the values of a runtime field come from.
#[derive(Debug, Clone)]
pub struct RuntimeField {
    /// None if they are what the source has under the name of the field.
    pub script: Option<FieldScript>,
    pub meta: BTreeMap<String, String>,
}

/// A script that says what values a field has.
#[derive(Debug, Clone)]
pub struct FieldScript {
    pub asked: Asked,
    pub script: Script,
    /// By what name the script calls this field, if it makes several.
    pub member: Option<String>,
    /// Whether it is enough what the script said before it failed.
    pub continues: bool,
}

/// How a field is read, and from where.
pub(crate) type Definition = (Reading, RuntimeField);

/// A runtime field that shows what documents of another index have. They are
/// those that have in one of their fields what this document has in one of its
/// own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lookup {
    pub target_index: String,
    /// The field of this document.
    pub input_field: String,
    /// The field of the others.
    pub target_field: String,
    /// What to show of them, and in which format.
    pub fetch_fields: Vec<(String, Option<String>)>,
    pub meta: BTreeMap<String, String>,
}

impl Lookup {
    fn read(options: &Map<String, Value>) -> Self {
        let text = |options: &Map<String, Value>, name: &str| {
            options.get(name).and_then(Value::as_str).map(str::to_string)
        };
        let own = |name: &str| text(options, name).unwrap_or_default();
        let fields = options.get("fetch_fields").and_then(Value::as_array).into_iter().flatten();
        let fields = fields.filter_map(Value::as_object);
        Self {
            target_index: own("target_index"),
            input_field: own("input_field"),
            target_field: own("target_field"),
            fetch_fields: fields.filter_map(|one| Some((text(one, "field")?, text(one, "format")))).collect(),
            meta: meta(options),
        }
    }
}

/// The runtime fields of a mapping or a request.
#[derive(Debug, Default)]
pub(crate) struct Defined {
    pub fields: BTreeMap<String, Definition>,
    pub lookups: BTreeMap<String, Arc<Lookup>>,
}

fn illegal(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

/// The fields that these definitions, which have been settled, stand for.
/// Compiles their scripts, which may take a moment.
pub(crate) fn define<'a>(definitions: impl Iterator<Item = (&'a String, &'a Value)>) -> Result<Defined> {
    let Defined { mut fields, mut lookups } = Defined::default();
    for (name, definition) in definitions {
        let Value::Object(options) = definition else { continue };
        let kind = options.get("type").and_then(Value::as_str).unwrap_or_default();
        if kind == Kind::Lookup.name() {
            lookups.insert(name.clone(), Arc::new(Lookup::read(options)));
            continue;
        }
        let script = script(kind, options)?;
        let Some(Value::Object(members)) = options.get("fields") else {
            fields.insert(
                name.clone(),
                (reading(name, options)?, RuntimeField { script, meta: meta(options) }),
            );
            continue;
        };
        for (member, options) in members.iter().filter_map(|(name, own)| Some((name, own.as_object()?))) {
            let script = script.clone().map(|script| FieldScript { member: Some(member.clone()), ..script });
            let field = (reading(member, options)?, RuntimeField { script, meta: meta(options) });
            fields.insert(format!("{name}.{member}"), field);
        }
    }
    Ok(Defined { fields, lookups })
}

fn meta(options: &Map<String, Value>) -> BTreeMap<String, String> {
    let meta = options.get("meta").and_then(Value::as_object).into_iter().flatten();
    meta.filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))).collect()
}

/// The script that makes the values of a mapped field.
pub(crate) fn calculation(mapping: &FieldMapping) -> Result<Option<FieldScript>> {
    let kind = if mapping.kind == Kind::DateNanos { Kind::Date } else { mapping.kind };
    script(kind.name(), &mapping.options)
}

fn script(kind: &str, options: &Map<String, Value>) -> Result<Option<FieldScript>> {
    let Some(script) = options.get("script") else { return Ok(None) };
    let context = Context::named(&format!("{kind}_field"))
        .ok_or_else(|| Error::invalid(format!("runtime fields of type [{kind}] are not supported yet")))?;
    let asked = Asked::read(script)?;
    // None that is stored can be called, so there are none to choose from.
    let script = asked.compile(&StoredScripts::default(), context)?;
    let continues = options.get("on_script_error").is_some_and(|then| then == "continue");
    Ok(Some(FieldScript { asked, script, member: None, continues }))
}

fn reading(name: &str, options: &Map<String, Value>) -> Result<Reading> {
    let text = |option: &str| options.get(option).and_then(Value::as_str);
    let kind = text("type").unwrap_or_default();
    let not_yet = || Error::invalid(format!("runtime field [{name}]: type [{kind}] is not supported yet"));
    if kind == Kind::Lookup.name() {
        return Err(illegal(format!("[{name}] cannot be a [lookup], as its values come from a script")));
    }
    let known = Kind::parse(kind).ok_or_else(not_yet)?;
    let field_type = known.field_type().filter(|_| known != Kind::GeoShape).ok_or_else(not_yet)?;
    let pattern = text("format").unwrap_or(DATE_FORMAT);
    let format = DateFormat::parse_pattern(pattern).map_err(|why| {
        let why = why.to_string();
        let cause = why.strip_prefix(&format!("Invalid format: [{pattern}]: ")).unwrap_or(&why).to_string();
        let cause = Problem::bad("illegal_argument_exception", cause);
        Problem::bad("illegal_argument_exception", why).because(cause)
    })?;
    if let Some(locale) = text("locale") {
        let parts: Vec<&str> = locale.split(['-', '_']).collect();
        if parts.len() > 3 {
            return Err(illegal(format!(
                "Locales can have at most 3 parts but got {}: [{}]",
                parts.len(),
                parts.join(", ")
            )));
        }
    }
    Ok(Reading {
        kind: known,
        field_type,
        coerce: true,
        scaling_factor: 1.0,
        format,
        date_unit: None,
        nanos_per_count: if known == Kind::Date { 1_000_000 } else { 1 },
        lenient: false,
        ends: None,
        points: Rules::default(),
        turns_left: false,
    })
}
