//! Which fields an index has and how they are indexed, in Elasticsearch's
//! shape: read from and returned as the JSON that `_mapping` uses.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use ruskdb_geo::{Rules, read_place, read_point, turns_left};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::kind::mapping_error;
use crate::names::{is_blank, path_of, priority};
use crate::routing::settle_routing;
use crate::runtime::{script_text, settle_calculated};
use crate::source::{merge_source, settle_source};
use crate::{Error, FieldType, Kind, Problem, Result, completion, features, vectors};

/// What happens to a field of a document that the mapping does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dynamic {
    /// It is added to the mapping.
    #[default]
    True,
    /// It becomes a runtime field.
    Runtime,
    /// It stays in the document, but is not indexed.
    False,
    /// The document is refused.
    Strict,
}

impl Dynamic {
    fn parse(value: &Value) -> Result<Self> {
        Ok(match value {
            Value::Bool(true) => Self::True,
            Value::Bool(false) => Self::False,
            Value::String(s) if s.eq_ignore_ascii_case("true") => Self::True,
            Value::String(s) if s.eq_ignore_ascii_case("false") => Self::False,
            Value::String(s) if s.eq_ignore_ascii_case("strict") => Self::Strict,
            Value::String(s) if s.eq_ignore_ascii_case("runtime") => Self::Runtime,
            other => return Err(not_a_flag("dynamic.dynamic").because(neither(other)).into()),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::Runtime => "runtime",
            Self::False => "false",
            Self::Strict => "strict",
        }
    }
}

/// What a part of a `search_as_you_type` field finds of its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    /// So many words side by side, as if they were one.
    Shingles(usize),
    /// The first letters of up to so many words side by side.
    Beginnings(usize),
}

/// The most places there may be between two values of an array.
const MOST_GAP: u64 = 1 << 20;

/// A field, or an object that holds fields.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "Value")]
pub struct FieldMapping {
    pub kind: Kind,
    /// Of an object, or of the keys of a flattened field that have fields of
    /// their own.
    pub properties: BTreeMap<String, FieldMapping>,
    /// The same value indexed in other ways, queried as `field.name`.
    pub fields: BTreeMap<String, FieldMapping>,
    /// Every other option, unless it says what holds anyway.
    pub options: Map<String, Value>,
}

impl FieldMapping {
    /// What it counts for: itself and all it holds.
    pub fn num_fields(&self) -> usize {
        let inner = self.properties.values().chain(self.fields.values());
        1 + inner.map(Self::num_fields).sum::<usize>()
    }

    pub fn new(kind: Kind) -> Self {
        Self { kind, properties: BTreeMap::new(), fields: BTreeMap::new(), options: Map::new() }
    }

    /// Adds an option.
    pub fn with(mut self, option: &str, value: impl Into<Value>) -> Self {
        self.options.insert(option.to_string(), value.into());
        self
    }

    pub fn text(&self, option: &str) -> Option<&str> {
        self.options.get(option).and_then(Value::as_str)
    }

    /// A yes-or-no option that is `default` if not given.
    pub fn flag(&self, option: &str, default: bool) -> bool {
        self.options.get(option).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn dynamic(&self) -> Option<Dynamic> {
        self.options.get("dynamic").and_then(|v| Dynamic::parse(v).ok())
    }

    /// The field that `value` defines at `path`, checked.
    pub fn defined(path: &str, value: Value) -> Result<Self> {
        let mut field = Self::parse(value).map_err(|error| named(path, error))?;
        field.settle(path, Dynamic::True, &Mapping::default())?;
        Ok(field)
    }

    fn parse(value: Value) -> Result<Self> {
        let Value::Object(mut options) = value else {
            return Err(mapping_error("Expected map for property definition"));
        };
        let kind = match options.remove("type") {
            // An object does not have to say so if it shows.
            None if options.contains_key("properties") => Kind::Object,
            None if options.len() == 1 && options.contains_key("enabled") => Kind::Object,
            None => return Err(unknown_type("")),
            Some(Value::String(name)) => Kind::parse(&name).ok_or_else(|| unknown_type(&name))?,
            Some(other) => return Err(unknown_type(&other.to_string())),
        };
        let mut children = |name: &str| match options.remove(name) {
            None | Some(Value::Null) => Ok(BTreeMap::new()),
            Some(Value::Array(none)) if none.is_empty() => Ok(BTreeMap::new()),
            Some(value) => parse_fields(value),
        };
        let (properties, fields) = (children("properties")?, children("fields")?);
        Ok(Self { kind, properties, fields, options })
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        // An object is known by what it holds.
        if self.kind != Kind::Object || self.properties.is_empty() {
            out.insert("type".into(), self.kind.name().into());
        }
        out.extend(self.options.clone());
        for (name, children) in [("properties", &self.properties), ("fields", &self.fields)] {
            if !children.is_empty() {
                let children = children.iter().map(|(name, field)| (name.clone(), field.to_json()));
                out.insert(name.into(), Value::Object(children.collect()));
            }
        }
        Value::Object(out)
    }

    /// Whether it is an object that has no objects in it: what lies further
    /// down has a name with dots.
    pub fn is_dotted(&self) -> bool {
        self.kind == Kind::Passthrough || (self.kind.is_object() && is_dotted(&self.options))
    }

    /// Whether it is no field, but another name for one.
    pub fn is_alias(&self) -> bool {
        self.kind == Kind::Alias
    }

    /// The same field as one that tells time series apart, if it can be that.
    pub fn as_dimension(mut self) -> Result<Self> {
        self.become_dimension().map(|()| self)
    }

    fn become_dimension(&mut self) -> Result<()> {
        if !self.kind.can_be_dimension() {
            return Ok(());
        }
        self.options.insert("time_series_dimension".into(), true.into());
        self.settle_series()
    }

    /// Whether the fields in this object are to be dimensions.
    pub fn has_dimensions(&self) -> bool {
        self.kind == Kind::Passthrough && self.flag("time_series_dimension", false)
    }

    fn pass_on(&mut self) -> Result<()> {
        match self.has_dimensions() {
            true => self.properties.values_mut().try_for_each(Self::become_dimension),
            false => Ok(()),
        }
    }

    /// Checks the options, and drops those that say what holds anyway.
    /// `dynamic` is what holds in the object it is in, and `known` is what
    /// it will be added to.
    fn settle(&mut self, path: &str, dynamic: Dynamic, known: &Mapping) -> Result<()> {
        if self.kind == Kind::Flattened {
            self.settle_flattened(path)?;
        } else if !self.kind.is_object() && !self.properties.is_empty() {
            return Err(mapping_error(format!(
                "unknown parameter [properties] on mapper [{path}] of type [{}]",
                self.kind.name()
            )));
        }
        if self.kind.is_object() && !self.fields.is_empty() {
            return Err(mapping_error(format!(
                "Mapping definition for [{path}] has unsupported parameters:  [fields : ...]"
            )));
        }
        if self.options.get("script").is_some_and(Value::is_null) && !self.kind.is_object() {
            self.options.remove("script");
        }
        if self.kind == Kind::GeoShape {
            let old = self.options.keys().filter(|option| OF_OLD_SHAPES.contains(&option.as_str()));
            let old: Vec<&str> = old.map(String::as_str).collect();
            if !old.is_empty() {
                return Err(illegal(format!(
                    "using deprecated parameters [{}] in mapper [{path}] of type [geo_shape] is no longer allowed",
                    old.join(", ")
                ))
                .into());
            }
        }
        for (option, value) in &self.options {
            let is_no_field = self.kind.is_object() || self.is_alias();
            if is_no_field && self.kind.check_option(path, option).is_err() {
                return Err(mapping_error(format!(
                    "Mapping definition for [{path}] has unsupported parameters:  [{option} : {}]",
                    java_text(value)
                )));
            }
            self.kind.check_option(path, option)?;
            if value.is_null() && !self.kind.takes_null(option) {
                return Err(mapping_error(format!(
                    "[{option}] on mapper [{path}] of type [{}] must not have a [null] value",
                    self.kind.name()
                )));
            }
        }
        settle_subobjects(&mut self.options)?;
        if self.is_alias() && self.text("path").is_none() {
            return Err(mapping_error(format!("The [path] property must be specified for field [{path}].")));
        }
        if self.kind == Kind::ConstantKeyword {
            self.settle_constant(path)?;
        }
        if self.kind == Kind::Passthrough {
            let Some(Ok(priority)) = priority(self.options.get("priority")) else {
                return Err(mapping_error(format!(
                    "Pass-through object [{path}] is missing a non-negative value for parameter [priority]"
                )));
            };
            self.options.insert("priority".into(), priority.into());
        }
        for option in FLAGS {
            let Some(value) = self.options.get_mut(*option) else { continue };
            settle_flag(value).map_err(|why| match *option {
                "doc_values" => not_a_flag("doc_values").because(why),
                "enabled" => not_a_flag("enabled.enabled").because(why),
                _ => why,
            })?;
        }
        if let Some(filter) = self.options.get_mut("fielddata_frequency_filter") {
            settle_frequencies(path, filter)?;
        }
        if self.flag("fielddata", false) && !self.flag("index", true) {
            return Err(mapping_error(format!(
                "Cannot enable fielddata on a [text] field that is not indexed: [{path}]"
            )));
        }
        if let Some(value) = self.options.get_mut("ignore_above") {
            *value = java_int(value)?.into();
            if value.as_i64().is_some_and(|most| most < 0) {
                return Err(illegal(format!("[ignore_above] must be positive, got [{value}]")).into());
            }
        }
        if let Some(value) = self.options.get_mut("dynamic") {
            *value = Dynamic::parse(value)?.name().into();
        }
        // Given as one name or several.
        if let Some(value @ Value::String(_)) = self.options.get_mut("copy_to") {
            *value = Value::Array(vec![value.take()]);
        }
        check_keep(&self.options)?;
        if self.flag("index_terms", false) {
            let refuse = |why: &str| Err(mapping_error(why));
            if !matches!(self.kind, Kind::Integer | Kind::Long) {
                return refuse("[index_terms] is only supported on [integer] and [long] fields");
            }
            if !self.flag("index", true) {
                return refuse("[index_terms] requires that [index] is true");
            }
        }
        self.settle_series()?;
        let kind = self.kind;
        if kind == Kind::DenseVector {
            vectors::settle(self, path)?;
        } else if kind.has_features() {
            features::settle(self)?;
        } else if kind == Kind::Completion {
            completion::settle(self)?;
        } else {
            self.options.retain(|option, value| !is_default(kind, option, value));
        }
        self.settle_text(path)?;
        settle_calculated(self, path)?;
        self.settle_geometry()?;
        for (name, field) in &mut self.fields {
            if name.is_empty() || name.contains('.') {
                return Err(mapping_error(format!(
                    "Field name [{name}] which is a multi field of [{path}] cannot contain '.'"
                )));
            }
            if field.kind.is_object() || field.is_alias() || field.kind == Kind::GeoShape {
                return Err(mapping_error(format!(
                    "Type [{}] cannot be used in multi field",
                    field.kind.name()
                )));
            }
            if field.kind == Kind::DenseVector {
                return Err(mapping_error(format!(
                    "Field [{name}] of type [dense_vector] can't be used in multifields"
                )));
            }
            if !field.fields.is_empty() {
                return Err(mapping_error(
                    "Encountered a multi-field within a multi-field which is not allowed",
                ));
            }
            field.settle(&format!("{path}.{name}"), dynamic, known)?;
        }
        if self.properties.is_empty() {
            return self.pass_on();
        }
        let there = known.get(path).filter(|field| field.kind.is_object());
        let dynamic = self.dynamic().or_else(|| there?.dynamic()).unwrap_or(dynamic);
        let says = matches!(self.kind, Kind::Flattened | Kind::Passthrough);
        let dotted = match says || self.options.contains_key("subobjects") {
            true => self.kind == Kind::Flattened || self.is_dotted(),
            false => there.is_some_and(Self::is_dotted),
        };
        settle_fields(&mut self.properties, path, dynamic, dotted, known)?;
        self.pass_on()
    }

    /// What only makes sense for measurements over time.
    fn settle_series(&mut self) -> Result<()> {
        let is_dimension = self.flag("time_series_dimension", false);
        if !is_dimension && self.kind != Kind::Passthrough {
            self.options.remove("time_series_dimension");
        }
        if is_dimension && !self.flag("doc_values", true) {
            return Err(mapping_error("Field [time_series_dimension] requires that [doc_values] is true"));
        }
        for (option, other) in
            [("normalizer", "time_series_dimension"), ("time_series_dimension", "time_series_metric")]
        {
            if is_dimension && self.options.contains_key(option) && self.options.contains_key(other) {
                return Err(mapping_error(format!(
                    "Field [{option}] cannot be set in conjunction with field [{other}]"
                )));
            }
        }
        if let Some(metric) = self.options.get("time_series_metric").map(java_text) {
            let accepted: &[&str] = match self.kind {
                Kind::AggregateMetricDouble => &["gauge"],
                Kind::GeoPoint => &["position"],
                Kind::Histogram | Kind::ExponentialHistogram => &["histogram"],
                _ => &["gauge", "counter"],
            };
            if !accepted.contains(&metric.as_str()) {
                let accepted = accepted.join(", ");
                return Err(mapping_error(format!(
                    "Unknown value [{metric}] for field [time_series_metric] - accepted values are [{accepted}]"
                )));
            }
        }
        match self.options.get_mut("time_series_dimensions") {
            Some(Value::Array(keys)) => keys.iter_mut().for_each(|key| *key = java_text(key).into()),
            Some(_) => return Err(mapping_error("[time_series_dimensions] has to be a list of keys")),
            None => {}
        }
        Ok(())
    }

    /// What only makes sense for flattened fields, or not for them.
    fn settle_flattened(&mut self, path: &str) -> Result<()> {
        let refuse = |why: String| Err(mapping_error(why));
        for (option, given) in
            [("fields", !self.fields.is_empty()), ("copy_to", self.options.contains_key("copy_to"))]
        {
            if given {
                return refuse(format!("flattened field [{path}] does not support [{option}]"));
            }
        }
        for option in ["depth_limit", "ignore_above"] {
            let Some(given) = self.options.get_mut(option) else { continue };
            let number = given.as_i64().or_else(|| given.as_str()?.trim().parse().ok());
            match number {
                Some(number @ 0..) => *given = number.into(),
                Some(number) => return refuse(format!("[{option}] must be positive, got [{number}]")),
                None => {
                    let given = java_text(given);
                    return refuse(format!("[{option}] must be a whole number, got [{given}]"));
                }
            }
        }
        for (option, accepted) in
            [("index_options", ["docs", "freqs"]), ("preserve_leaf_arrays", ["lossy", "exact"])]
        {
            let given = self.options.get(option).map(java_text);
            if let Some(given) = given.filter(|given| !accepted.contains(&given.as_str())) {
                let accepted = accepted.join(", ");
                return refuse(format!(
                    "Unknown value [{given}] for field [{option}] - accepted values are [{accepted}]"
                ));
            }
        }
        if self.text("index_options") == Some("freqs") {
            return refuse(format!("field [{path}]: [index_options] [freqs] is not supported yet"));
        }
        if let Some(given) = self.options.get_mut("passthrough") {
            let Value::Object(options) = given else {
                let given = java_text(given);
                return refuse(format!(
                    "[passthrough] must be an object with a [priority] field, got [{given}]"
                ));
            };
            match priority(options.get("priority")) {
                Some(Ok(priority)) => options.insert("priority".into(), priority.into()),
                Some(Err(number)) => {
                    return refuse(format!("[passthrough.priority] must be non-negative, got [{number}]"));
                }
                None => return refuse("[passthrough] requires a [priority] field".into()),
            };
            if let Some(unknown) = options.keys().find(|option| *option != "priority") {
                return refuse(format!("unknown parameter [{unknown}] in [passthrough] of field [{path}]"));
            }
            if self.properties.is_empty() {
                return refuse(format!(
                    "Flattened field [{path}] has [passthrough] set but no [properties] defined"
                ));
            }
        }
        for (key, field) in &self.properties {
            if key.split('.').any(is_blank) {
                return refuse(format!("flattened field [{path}] cannot have a field for the key [{key}]"));
            }
            if field.kind == Kind::ConstantKeyword {
                let kind = field.kind.name();
                return refuse(format!("type [{kind}] for the key [{key}] of [{path}] is not supported yet"));
            }
            if !field.kind.fits_key() {
                return refuse(format!(
                    "Type [{}] is not supported as a mapped sub-field of flattened field [{path}]",
                    field.kind.name()
                ));
            }
            if field.options.contains_key("copy_to") {
                return refuse(format!(
                    "[copy_to] is not supported on properties of flattened field [{path}]"
                ));
            }
        }
        Ok(())
    }

    /// What only makes sense for types that are made of words.
    fn settle_text(&mut self, path: &str) -> Result<()> {
        if let Some(gap) = self.options.get("position_increment_gap")
            && gap.as_u64().is_none_or(|gap| gap > MOST_GAP)
        {
            let gap = java_text(gap);
            return Err(mapping_error(match gap.starts_with('-') {
                true => format!("[position_increment_gap] must be positive, got [{gap}]"),
                false => {
                    format!("[position_increment_gap] must be a whole number up to {MOST_GAP}, got [{gap}]")
                }
            }));
        }
        match self.kind {
            kind if kind.ends().is_some_and(|ends| ends != Kind::Date) && self.text("format").is_some() => {
                Err(mapping_error(format!(
                    "field [{path}] of type [range] should not define a dateTimeFormatter unless it is a DATE type"
                )))
            }
            Kind::TokenCount if self.text("analyzer").is_none() => {
                Err(mapping_error(format!("Analyzer must be set for field [{path}] but wasn't.")))
            }
            Kind::SearchAsYouType => {
                if self.flag("doc_values", false) {
                    return Err(mapping_error(
                        "Cannot set [doc_values] on field of type [search_as_you_type]",
                    ));
                }
                let given = self.options.entry("max_shingle_size").or_insert_with(|| 3.into());
                let size = given.as_u64().or_else(|| given.as_str().and_then(|text| text.parse().ok()));
                let Some(size @ 2..=4) = size else {
                    return Err(mapping_error(format!(
                        "[max_shingle_size] must be at least [2] and at most [4], got [{}]",
                        java_text(given)
                    )));
                };
                *given = size.into();
                // It says this about itself whether asked or not.
                self.options.insert("doc_values".into(), false.into());
                match self.parts().find(|(part, _)| self.fields.contains_key(part)) {
                    Some((part, _)) => {
                        Err(mapping_error(format!("Field [{path}.{part}] is defined more than once")))
                    }
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// What only makes sense for points and shapes.
    fn settle_geometry(&mut self) -> Result<()> {
        if self.kind == Kind::GeoPoint {
            if self.options.contains_key("time_series_dimension") {
                return Err(mapping_error("Parameter [time_series_dimension] cannot be set to geo_point"));
            }
            if let Some(metric) = self.text("time_series_metric").filter(|metric| *metric != "position") {
                return Err(mapping_error(format!(
                    "Unknown value [{metric}] for field [time_series_metric] - accepted values are [position]"
                )));
            }
        }
        // They may be given in many forms, and are shown in one.
        if let Some(value) = self.options.get_mut("null_value") {
            match self.kind {
                Kind::GeoPoint => {
                    let point = read_point(value, Rules::default()).map_err(mapping_error)?;
                    *value = json!({ "lat": point.lat, "lon": point.lon });
                }
                Kind::Point => {
                    let place = read_place(value, true).map_err(mapping_error)?;
                    *value = json!({ "x": place.x, "y": place.y });
                }
                _ => {}
            }
        }
        if let Some(value) = self.options.get_mut("orientation") {
            let is_left = turns_left(&java_text(value)).map_err(illegal)?;
            *value = if is_left { "LEFT" } else { "RIGHT" }.into();
        }
        Ok(())
    }

    /// The fields that a `search_as_you_type` field brings along, by name.
    pub fn parts(&self) -> impl Iterator<Item = (String, Part)> + use<> {
        let size = self.options.get("max_shingle_size").and_then(Value::as_u64).unwrap_or(3) as usize;
        let most = if self.kind == Kind::SearchAsYouType { size.min(4) } else { 0 };
        let shingles = (2..=most).map(|words| (format!("_{words}gram"), Part::Shingles(words)));
        shingles.chain((most > 0).then(|| ("_index_prefix".to_string(), Part::Beginnings(most))))
    }

    /// Takes over what `new` says about the field at `path`.
    /// `dynamic` is what holds in the object it is in.
    pub(crate) fn merge(&mut self, new: &FieldMapping, path: &str, dynamic: Dynamic) -> Result<()> {
        let conflict = |reason: String| Error::from(Problem::bad("illegal_argument_exception", reason));
        if (self.kind, new.kind) == (Kind::Object, Kind::Passthrough) {
            self.kind = new.kind;
            self.options.remove("subobjects");
            self.options.extend(new.options.clone());
            arrange(&mut self.properties, path, dynamic, true)?;
        }
        if self.kind != new.kind {
            // Naming fields of an object says nothing about its type.
            let only_names = (self.kind, new.kind) == (Kind::Passthrough, Kind::Object);
            if !only_names {
                let is_nested = |field: &FieldMapping| field.kind == Kind::Nested;
                return Err(conflict(match (self.kind.is_object(), new.kind.is_object()) {
                    _ if self.is_alias() => format!(
                        "Cannot merge a field alias mapping [{path}] with a mapping that is not for a field \
                         alias."
                    ),
                    (_, true) if is_nested(new) || is_nested(self) => {
                        format!("can't merge a non-nested mapping [{path}] with a nested mapping")
                    }
                    (false, false) => format!(
                        "mapper [{path}] cannot be changed from type [{}] to [{}]",
                        self.kind.name(),
                        new.kind.name()
                    ),
                    _ => format!("can't merge a non object mapping [{path}] with an object mapping"),
                }));
            }
        }
        if self.kind.is_object() {
            // What is not said is not so, and that cannot come about later.
            let mut included = ["include_in_parent", "include_in_root"].into_iter();
            if let Some(option) = included.find(|name| self.flag(name, false) && !new.flag(name, false))
                && new.kind == Kind::Nested
            {
                return Err(conflict(format!(
                    "the [{option}] parameter can't be updated on a nested object mapping"
                )));
            }
            let is_open = self.kind == Kind::Passthrough;
            for (option, value) in &new.options {
                let changeable = match option.as_str() {
                    "dynamic" => true,
                    "priority" | "time_series_dimension" => is_open,
                    _ => false,
                };
                if !changeable && self.options.get(option) != Some(value) {
                    // Naming what holds anyway changes nothing.
                    if option == "subobjects" && self.is_dotted() == is_dotted(&new.options) {
                        continue;
                    }
                    let what = match option.starts_with("include_in_") {
                        true => "on a nested object mapping".to_string(),
                        false => format!("for the object mapping [{path}]"),
                    };
                    return Err(conflict(format!("the [{option}] parameter can't be updated {what}")));
                }
                self.options.insert(option.clone(), value.clone());
            }
            let dynamic = self.dynamic().unwrap_or(dynamic);
            let mut new = joined(&new.properties, path, dynamic, self.is_dotted())?;
            if self.has_dimensions() {
                new.to_mut().values_mut().try_for_each(Self::become_dimension)?;
                self.pass_on()?;
            }
            return merge_fields(&mut self.properties, &new, path, dynamic);
        }
        if self.kind == Kind::DenseVector {
            vectors::merge(self, new, path)?;
            return merge_fields(&mut self.fields, &new.fields, path, dynamic);
        }
        let is_completed = self.is_completed_by(new);
        let mut fixed = self.options.keys().chain(new.options.keys());
        let changeable = |option: &str| match (self.kind, option) {
            (Kind::Flattened | Kind::GeoPoint | Kind::Point | Kind::RankFeature, "null_value") => false,
            (Kind::Flattened, "depth_limit" | "passthrough") | (Kind::Alias, "path") => true,
            (Kind::ConstantKeyword, "value") => is_completed,
            (Kind::Completion, "max_input_length") => true,
            (Kind::SparseVector, "store" | "index_options") => true,
            _ => CHANGEABLE.contains(&option),
        };
        let changed =
            fixed.find(|option| !changeable(option) && self.options.get(*option) != new.options.get(*option));
        if let Some(option) = changed {
            let is_point = matches!(self.kind, Kind::GeoPoint | Kind::Point) && option == "null_value";
            let unsaid = match option.as_str() {
                "time_series_dimension" | "index_terms" => "false",
                "time_series_metric" | "value" => "null",
                _ if is_point => "null",
                _ => "default",
            };
            let said = |options: &Map<String, Value>| match options.get(option) {
                script if option == "script" => script_text(script),
                value if self.kind.has_features() => features::said(option, value),
                value if self.kind == Kind::Completion => completion::said(option, value),
                Some(point) if is_point && self.kind == Kind::Point => {
                    format!("{}, {}", point["x"], point["y"])
                }
                Some(point) if is_point => format!("{}, {}", point["lat"], point["lon"]),
                value => value.map_or(unsaid.into(), java_text),
            };
            return Err(conflict(format!(
                "Mapper for [{path}] conflicts with existing mapper:\n\tCannot update parameter [{option}] \
                 from [{}] to [{}]",
                said(&self.options),
                said(&new.options)
            )));
        }
        self.options = new.options.clone();
        merge_fields(&mut self.fields, &new.fields, path, dynamic)?;
        merge_fields(&mut self.properties, &new.properties, path, dynamic)
    }
}

/// Options of a field that may change while it has documents.
const CHANGEABLE: &[&str] = &[
    "coerce",
    "copy_to",
    "eager_global_ordinals",
    "fielddata",
    "fielddata_frequency_filter",
    "ignore_above",
    "ignore_malformed",
    "ignore_z_value",
    "meta",
    "normalizer_skip_store_original_value",
    "null_value",
    "on_script_error",
    "orientation",
    "search_analyzer",
    "search_quote_analyzer",
    "split_queries_on_whitespace",
    "synthetic_source_keep",
];

/// What a shape on the earth took when it was still held as words.
const OF_OLD_SHAPES: &[&str] =
    &["distance_error_pct", "points_only", "precision", "strategy", "tree", "tree_levels"];

/// Options that are either on or off.
const FLAGS: &[&str] = &[
    "coerce",
    "doc_values",
    "eager_global_ordinals",
    "enable_position_increments",
    "enabled",
    "fielddata",
    "ignore_malformed",
    "ignore_z_value",
    "include_in_parent",
    "include_in_root",
    "index",
    "index_phrases",
    "index_terms",
    "normalizer_skip_store_original_value",
    "norms",
    "positive_score_impact",
    "preserve_position_increments",
    "preserve_separators",
    "split_queries_on_whitespace",
    "store",
    "time_series_dimension",
];

fn check_keep(options: &Map<String, Value>) -> Result<()> {
    match options.get("synthetic_source_keep").map(java_text) {
        Some(keep) if !matches!(keep.as_str(), "none" | "arrays" | "all") => Err(mapping_error(format!(
            "Unknown synthetic_source_keep value [{keep}], accepted values are [none,arrays,all]"
        ))),
        _ => Ok(()),
    }
}

fn is_default(kind: Kind, option: &str, value: &Value) -> bool {
    match (option, value) {
        ("index" | "enabled" | "enable_position_increments", Value::Bool(value)) => *value,
        ("doc_values", Value::Bool(value)) => *value == kind.has_column(),
        ("norms", Value::Bool(value)) => *value == (kind != Kind::Keyword),
        (
            "store"
            | "eager_global_ordinals"
            | "fielddata"
            | "index_phrases"
            | "index_terms"
            | "include_in_parent"
            | "include_in_root"
            | "split_queries_on_whitespace",
            Value::Bool(value),
        ) => !value,
        ("null_value", Value::Null) => true,
        ("similarity", Value::String(name)) => name == "BM25",
        ("term_vector", Value::String(name)) => name == "no",
        ("index_options", Value::String(name)) => {
            name == if kind.field_type() == Some(FieldType::Keyword) { "docs" } else { "positions" }
        }
        ("preserve_leaf_arrays", Value::String(name)) => name == "lossy",
        ("position_increment_gap", Value::Number(gap)) => gap.as_u64() == Some(100),
        ("copy_to", Value::Array(names)) => names.is_empty(),
        ("fielddata_frequency_filter", Value::Object(filter)) => filter.is_empty(),
        _ => false,
    }
}

/// How Java writes a value, which is how it appears in Elasticsearch's
/// messages.
pub fn java_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => format!("[{}]", items.iter().map(java_text).collect::<Vec<_>>().join(", ")),
        Value::Object(fields) => {
            let fields = fields.iter().map(|(name, value)| format!("{name}={}", java_text(value)));
            format!("{{{}}}", fields.collect::<Vec<_>>().join(", "))
        }
        other => other.to_string(),
    }
}

fn illegal(reason: String) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// Makes `"true"` out of a text, too.
pub(crate) fn settle_flag(value: &mut Value) -> Result<(), Problem> {
    *value = match value {
        Value::Bool(flag) => *flag,
        Value::String(text) if text == "true" => true,
        Value::String(text) if text == "false" => false,
        other => return Err(neither(other)),
    }
    .into();
    Ok(())
}

/// Writes out which words `fielddata` leaves out.
fn settle_frequencies(path: &str, filter: &mut Value) -> Result<(), Problem> {
    const USUAL: [(&str, f64); 3] = [("min", 0.0), ("max", i32::MAX as f64), ("min_segment_size", 0.0)];
    let wrong = |why: String| Problem::bad("mapper_parsing_exception", why);
    let Value::Object(given) = filter else {
        return Err(wrong(format!("[fielddata_frequency_filter] of [{path}] has to be an object")));
    };
    if let Some((name, value)) = given.iter().find(|(name, _)| !USUAL.iter().any(|(known, _)| known == name))
    {
        let value = java_text(value);
        return Err(wrong(format!(
            "Mapping definition for [{path}] has unsupported parameters:  [{name} : {value}]"
        )));
    }
    if given.is_empty() {
        return Ok(());
    }
    for (name, usual) in USUAL {
        let value = given.get(name).map(java_text);
        let number = match &value {
            None => usual,
            Some(text) => text
                .trim()
                .parse()
                .ok()
                .filter(|number: &f64| number.is_finite())
                .ok_or_else(|| wrong(format!("Failed to parse mapping: For input string: \"{text}\"")))?,
        };
        let is_whole = name == "min_segment_size";
        given.insert(name.into(), if is_whole { (number as i32).into() } else { number.into() });
    }
    Ok(())
}

fn neither(value: &Value) -> Problem {
    let value = java_text(value);
    illegal(format!("Failed to parse value [{value}] as only [true] or [false] are allowed."))
}

fn not_a_flag(option: &str) -> Problem {
    illegal(format!("Could not convert [{option}] to boolean"))
}

/// A whole number, or a text that is one.
fn java_int(value: &Value) -> Result<i32, Problem> {
    let text = java_text(value);
    match (text.parse(), value) {
        (Ok(number), _) => Ok(number),
        (_, Value::Number(_)) => Err(illegal(format!("{text} is not an integer value"))),
        _ => Err(Problem::bad("number_format_exception", format!("For input string: \"{text}\""))),
    }
}

fn unknown_type(name: &str) -> Error {
    // Whoever knows the field's name puts it in.
    Error::NotFound(name.to_string())
}

fn parse_fields(value: Value) -> Result<BTreeMap<String, FieldMapping>> {
    let Value::Object(fields) = value else {
        return Err(mapping_error("Expected map for property [properties] on field"));
    };
    let parse = |(name, field): (String, Value)| match FieldMapping::parse(field) {
        Ok(field) => Ok((name, field)),
        Err(error) => Err(named(&name, error)),
    };
    fields.into_iter().map(parse).collect()
}

/// The error of a field that turned out to be called `name`.
fn named(name: &str, error: Error) -> Error {
    match error {
        Error::NotFound(kind) if kind.is_empty() => {
            mapping_error(format!("No type specified for field [{name}]"))
        }
        Error::NotFound(kind) => mapping_error(format!(
            "The mapper type [{kind}] declared on field [{name}] does not exist. It might have been created \
             within a future version or requires a plugin to be installed. Check the documentation."
        )),
        other => other,
    }
}

/// Puts those of `new` among `fields` that are not there. Returns whether
/// there were any.
fn add_missing(fields: &mut BTreeMap<String, FieldMapping>, new: &BTreeMap<String, FieldMapping>) -> bool {
    let mut added = false;
    for (name, field) in new {
        match fields.get_mut(name) {
            Some(known) if known.kind.is_object() => {
                let new = found(&field.properties, &known.properties, known.is_dotted());
                added |= add_missing(&mut known.properties, &new);
            }
            Some(known) if known.is_completed_by(field) => {
                known.options = field.options.clone();
                added = true;
            }
            Some(_) => {}
            None => {
                fields.insert(name.clone(), field.clone());
                added = true;
            }
        }
    }
    added
}

/// The field or sub-field at a path.
fn find<'a>(fields: &'a BTreeMap<String, FieldMapping>, path: &str) -> Option<&'a FieldMapping> {
    if let Some(field) = fields.get(path) {
        return Some(field);
    }
    path.match_indices('.').find_map(|(at, _)| {
        let (field, rest) = (fields.get(&path[..at])?, &path[at + 1..]);
        find(&field.properties, rest).or_else(|| field.fields.get(rest))
    })
}

pub(crate) fn full(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}.{name}") }
}

fn is_dotted(options: &Map<String, Value>) -> bool {
    options.get("subobjects") == Some(&Value::Bool(false))
}

fn settle_subobjects(options: &mut Map<String, Value>) -> Result<()> {
    let Some(value) = options.get_mut("subobjects") else { return Ok(()) };
    *value = match java_text(value).as_str() {
        "true" => true.into(),
        "false" => false.into(),
        other => return Err(mapping_error(format!("unknown subobjects value: {other}"))),
    };
    Ok(())
}

/// The fields in an object, by the names that they have in one that is
/// `dotted`. An object inside of that is only a way to write them.
fn joined<'a>(
    fields: &'a BTreeMap<String, FieldMapping>,
    path: &str,
    dynamic: Dynamic,
    dotted: bool,
) -> Result<Cow<'a, BTreeMap<String, FieldMapping>>> {
    if !dotted || !fields.values().any(|field| matches!(field.kind, Kind::Object | Kind::Passthrough)) {
        return Ok(Cow::Borrowed(fields));
    }
    let mut out = BTreeMap::new();
    for (name, field) in fields {
        let full = full(path, name);
        if !matches!(field.kind, Kind::Object | Kind::Passthrough) {
            add_joined(&mut out, name.clone(), field.clone(), &full, dynamic)?;
            continue;
        }
        let refuse = |why: String| {
            Err(mapping_error(format!(
                "Object mapper [{full}] was found in a context where subobjects is set to false. \
                 Auto-flattening [{full}] failed because {why}"
            )))
        };
        if field.kind == Kind::Passthrough {
            return refuse("the value of [type] is [passthrough]".into());
        }
        let says = |option: &str| field.options.get(option).map(java_text);
        if let Some(own) = field.dynamic().filter(|own| *own != dynamic) {
            let [own, around] = [own, dynamic].map(|dynamic| dynamic.name().to_uppercase());
            return refuse(format!(
                "the value of [dynamic] ({own}) is not compatible with the value from its parent context \
                 ({around})"
            ));
        }
        if says("enabled").is_some_and(|enabled| enabled == "false") {
            return refuse(format!(
                "the value of [enabled] is [false]; no fields with the prefix [{full}] are allowed"
            ));
        }
        if says("subobjects").is_some_and(|value| value != "false") {
            return refuse("the value of [subobjects] is [true]".into());
        }
        if let Some(keep) = says("synthetic_source_keep").filter(|keep| keep != "none") {
            return refuse(format!("the value of [synthetic_source_keep] is [ {keep} ]"));
        }
        for (inner, field) in joined(&field.properties, &full, dynamic, true)?.into_owned() {
            let whole = format!("{full}.{inner}");
            add_joined(&mut out, format!("{name}.{inner}"), field, &whole, dynamic)?;
        }
    }
    Ok(Cow::Owned(out))
}

fn add_joined(
    fields: &mut BTreeMap<String, FieldMapping>,
    name: String,
    field: FieldMapping,
    path: &str,
    dynamic: Dynamic,
) -> Result<()> {
    match fields.entry(name) {
        Entry::Occupied(mut known) => known.get_mut().merge(&field, path, dynamic),
        Entry::Vacant(free) => {
            free.insert(field);
            Ok(())
        }
    }
}

/// The same for fields that documents brought, whose objects say nothing.
/// Those of objects that are `known`, which only nested ones can be, stay in
/// them.
fn found<'a>(
    fields: &'a BTreeMap<String, FieldMapping>,
    known: &BTreeMap<String, FieldMapping>,
    dotted: bool,
) -> Cow<'a, BTreeMap<String, FieldMapping>> {
    fn join(
        fields: &BTreeMap<String, FieldMapping>,
        path: &str,
        known: &BTreeMap<String, FieldMapping>,
        out: &mut BTreeMap<String, FieldMapping>,
    ) -> Result<()> {
        for (name, field) in fields {
            let name = full(path, name);
            let is_known = || known.get(&name).is_some_and(|known| known.kind.is_object());
            if field.kind == Kind::Object && !is_known() {
                join(&field.properties, &name, known, out)?;
            } else {
                add_joined(out, name.clone(), field.clone(), &name, Dynamic::True)?;
            }
        }
        Ok(())
    }
    if !dotted || !fields.values().any(|field| field.kind == Kind::Object) {
        return Cow::Borrowed(fields);
    }
    let mut out = BTreeMap::new();
    match join(fields, "", known, &mut out) {
        Ok(()) => Cow::Owned(out),
        Err(_) => Cow::Borrowed(fields),
    }
}

/// Arranges the fields of an object and settles them.
fn settle_fields(
    fields: &mut BTreeMap<String, FieldMapping>,
    path: &str,
    dynamic: Dynamic,
    dotted: bool,
    known: &Mapping,
) -> Result<()> {
    arrange(fields, path, dynamic, dotted)?;
    for (name, field) in fields {
        field.settle(&full(path, name), dynamic, known)?;
    }
    Ok(())
}

/// Puts fields named `a.b` into an object `a`, unless the names are to have
/// dots: then those in an object `a` get the name `a.b`. `dynamic` is what
/// holds in the object at `path`, which has these fields.
pub fn arrange(
    fields: &mut BTreeMap<String, FieldMapping>,
    path: &str,
    dynamic: Dynamic,
    dotted: bool,
) -> Result<()> {
    let around = if path.is_empty() { 0 } else { path.split('.').count() };
    // Before anything is done for each of the objects around a field.
    if fields.keys().any(|name| around + name.split('.').count() > DEEPEST) {
        return Err(too_deep(DEEPEST as u64));
    }
    if dotted {
        if let Some(name) = fields.keys().find(|name| is_blank(name)) {
            return Err(blank_name(name, name));
        }
        if let Cow::Owned(joined) = joined(fields, path, dynamic, true)? {
            *fields = joined;
        }
        if fields.keys().any(|name| around + name.split('.').count() > DEEPEST) {
            return Err(too_deep(DEEPEST as u64));
        }
    } else {
        for (name, field) in std::mem::take(fields) {
            let inner = path_of(&name).map_err(|blank| blank_name(&name, blank))?;
            insert(fields, inner, field, path, dynamic)?;
        }
    }
    Ok(())
}

/// The error of a name that is `blank` or has such a part.
fn blank_name(name: &str, blank: &str) -> Error {
    let only_dots = !name.is_empty() && name.bytes().all(|byte| byte == b'.');
    let mut why = String::from(match blank.is_empty() {
        _ if only_dots => "field name cannot contain only dots",
        true => "field name cannot be an empty string",
        false => "field name cannot contain only whitespaces",
    });
    if name != blank && !only_dots {
        why.push_str(&format!(": [{name}]"));
    }
    Problem::bad("illegal_argument_exception", why).into()
}

fn insert(
    fields: &mut BTreeMap<String, FieldMapping>,
    name: &str,
    field: FieldMapping,
    path: &str,
    dynamic: Dynamic,
) -> Result<()> {
    match name.split_once('.') {
        Some((parent, rest)) => {
            let object = fields.entry(parent.to_string()).or_insert_with(|| FieldMapping::new(Kind::Object));
            let refused = match object.kind {
                Kind::Nested => Some(("non-nested", "a nested")),
                kind if !kind.is_object() => Some(("non object", "an object")),
                _ => None,
            };
            if let Some((given, known)) = refused {
                let parent = full(path, parent);
                return Err(illegal(format!(
                    "can't merge a {given} mapping [{parent}] with {known} mapping"
                ))
                .into());
            }
            insert(&mut object.properties, rest, field, &full(path, parent), dynamic)
        }
        None => match fields.get_mut(name) {
            Some(known) => known.merge(&field, &full(path, name), dynamic),
            None => {
                fields.insert(name.to_string(), field);
                Ok(())
            }
        },
    }
}

fn merge_fields(
    fields: &mut BTreeMap<String, FieldMapping>,
    new: &BTreeMap<String, FieldMapping>,
    path: &str,
    dynamic: Dynamic,
) -> Result<()> {
    for (name, field) in new {
        match fields.get_mut(name) {
            Some(known) => known.merge(field, &full(path, name), dynamic)?,
            None => {
                fields.insert(name.clone(), field.clone());
            }
        }
    }
    Ok(())
}

impl TryFrom<Value> for FieldMapping {
    type Error = Error;
    fn try_from(value: Value) -> Result<Self> {
        Self::parse(value)
    }
}

impl Serialize for FieldMapping {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

/// The mapping of an index.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "Value")]
pub struct Mapping {
    pub properties: BTreeMap<String, FieldMapping>,
    /// Everything else: `dynamic`, `dynamic_templates`, `_source`, ...
    pub options: Map<String, Value>,
}

/// What may stand beside `properties`.
const ROOT_OPTIONS: &[&str] = &[
    "_data_stream_timestamp",
    "_doc_count",
    "_field_names",
    "_meta",
    "_routing",
    "_size",
    "_source",
    "_tier",
    "date_detection",
    "dynamic",
    "dynamic_date_formats",
    "dynamic_templates",
    "enabled",
    "numeric_detection",
    "runtime",
    "subobjects",
    "synthetic_source_keep",
];

/// The field with the time of a document of a data stream.
pub const TIMESTAMP: &str = "@timestamp";

/// Objects within objects, whatever the limit of an index. Each takes two
/// levels of the JSON a mapping is stored as, and that can only be read again
/// if it has less than 128.
pub(crate) const DEEPEST: usize = 50;

pub(crate) fn too_deep(limit: u64) -> Error {
    mapping_error(format!("Limit of mapping depth [{limit}] has been exceeded"))
}

impl Mapping {
    pub fn new(properties: impl IntoIterator<Item = (String, FieldMapping)>) -> Self {
        Self { properties: properties.into_iter().collect(), options: Map::new() }
    }

    /// Reads what a request says. `{"_doc": {...}}` is how it used to be
    /// written.
    pub fn from_request(value: &Value) -> Result<Self> {
        Self::from_request_for(value, &Self::default())
    }

    /// Reads what is to be added to `known`, which may have said already
    /// whether names have dots.
    pub fn from_request_for(value: &Value, known: &Self) -> Result<Self> {
        let mut mapping = match value {
            Value::Null => return Ok(Self::default()),
            Value::Object(map) if map.len() == 1 && map.get("_doc").is_some_and(Value::is_object) => {
                Self::try_from(map["_doc"].clone())
            }
            value => Self::try_from(value.clone()),
        }
        .map_err(in_mapping)?;
        mapping.settle(known).and_then(|()| mapping.settle_runtime()).map_err(in_mapping)?;
        Ok(mapping)
    }

    fn settle_runtime(&mut self) -> Result<()> {
        let Some(runtime) = self.options.get_mut("runtime") else { return Ok(()) };
        let Value::Object(fields) = runtime else {
            return Err(Problem::bad("parse_exception", "runtime must be a map type").into());
        };
        // `null` takes away one that is there.
        for (name, field) in fields.iter_mut().filter(|(_, field)| !field.is_null()) {
            *field = crate::settle_runtime(name, field)?.into();
        }
        // An empty list is as good as none.
        if fields.is_empty() {
            self.options.remove("runtime");
        }
        Ok(())
    }

    fn settle(&mut self, known: &Self) -> Result<()> {
        let unknown: Vec<String> = self
            .options
            .iter()
            .filter(|(option, _)| !ROOT_OPTIONS.contains(&option.as_str()))
            .map(|(option, value)| format!(" [{option} : {}]", java_text(value)))
            .collect();
        if !unknown.is_empty() {
            return Err(mapping_error(format!(
                "Root mapping definition has unsupported parameters: {}",
                unknown.join("")
            )));
        }
        if let Some(value) = self.options.get_mut("dynamic") {
            *value = Dynamic::parse(value)?.name().into();
        }
        for option in ["date_detection", "numeric_detection"] {
            if let Some(value) = self.options.get_mut(option) {
                settle_flag(value).map_err(|why| not_a_flag(option).because(why))?;
            }
        }
        check_keep(&self.options)?;
        if let Some(source) = self.options.get_mut("_source") {
            let says = |options: &Map<String, Value>| options.keys().any(|option| option != "mode");
            let says_nothing = source.as_object().is_some_and(|options| !says(options));
            settle_source(source)?;
            if says_nothing {
                self.options.remove("_source");
            }
        }
        if let Some(routing) = self.options.get_mut("_routing") {
            settle_routing(routing)?;
        }
        settle_subobjects(&mut self.options)?;
        let dynamic = self.dynamic().or_else(|| known.dynamic()).unwrap_or(Dynamic::True);
        let dotted = match self.options.contains_key("subobjects") {
            true => self.is_dotted(),
            false => known.is_dotted(),
        };
        settle_fields(&mut self.properties, "", dynamic, dotted, known)?;
        for name in self.properties.keys().filter(|name| name.starts_with('_')) {
            if METADATA.contains(&name.as_str()) {
                return Err(mapping_error(format!(
                    "Field [{name}] is defined more than once: it is a metadata field"
                )));
            }
        }
        self.check_names()
    }

    /// Whether there are no objects in it: what lies further down has a name
    /// with dots.
    pub fn is_dotted(&self) -> bool {
        is_dotted(&self.options)
    }

    /// Refuses a field that has the name of another's sub-field or key, or of
    /// one in nested objects. That can only be where names have dots.
    pub(crate) fn check_names(&self) -> Result<()> {
        fn check(fields: &BTreeMap<String, FieldMapping>, path: &str, dotted: bool) -> Result<()> {
            for (name, field) in fields {
                let full = full(path, name);
                if dotted
                    && let Some(sub) = field
                        .fields
                        .keys()
                        .chain(field.properties.keys())
                        .find(|sub| fields.contains_key(&format!("{name}.{sub}")))
                {
                    return Err(mapping_error(format!("Field [{full}.{sub}] is defined more than once")));
                }
                let mut around = name.match_indices('.').map(|(at, _)| &name[..at]);
                let is_nested =
                    |around: &&str| fields.get(*around).is_some_and(|field| field.kind == Kind::Nested);
                if let Some(nested) = around.find(is_nested) {
                    let nested = &full[..full.len() - name.len() + nested.len()];
                    return Err(mapping_error(format!(
                        "Field [{full}] cannot be added because [{nested}] is a nested field; its sub-fields \
                         must be declared within its [properties]"
                    )));
                }
                if field.kind.is_object() {
                    check(&field.properties, &full, field.is_dotted())?;
                }
            }
            Ok(())
        }
        check(&self.properties, "", self.is_dotted())
    }

    /// Names in the longest path there is.
    pub fn depth(&self) -> usize {
        fn of(fields: &BTreeMap<String, FieldMapping>, dotted: bool) -> usize {
            let names = |name: &str| if dotted { name.split('.').count() } else { 1 };
            let depth = |(name, field): (&String, &FieldMapping)| {
                names(name) + of(&field.properties, field.is_dotted())
            };
            fields.iter().map(depth).max().unwrap_or(0)
        }
        of(&self.properties, self.is_dotted())
    }

    pub fn dynamic(&self) -> Option<Dynamic> {
        self.options.get("dynamic").and_then(|value| Dynamic::parse(value).ok())
    }

    pub fn flag(&self, option: &str, default: bool) -> bool {
        self.options.get(option).and_then(Value::as_bool).unwrap_or(default)
    }

    /// Whether every document has to have one [`TIMESTAMP`], as those of data
    /// streams do.
    pub fn wants_timestamp(&self) -> bool {
        let option = self.options.get("_data_stream_timestamp").and_then(|option| option.get("enabled"));
        option.is_some_and(|enabled| *enabled == true || enabled == "true")
    }

    /// Refuses a mapping that wants a [`TIMESTAMP`] and has no field for it
    /// that can be searched by.
    pub fn check_timestamp(&self) -> Result<()> {
        if self.options.get("_data_stream_timestamp").is_some_and(|options| !options.is_object()) {
            let reason = "[_data_stream_timestamp] config must be an object";
            return Err(mapping_error(format!("Failed to parse mapping: {reason}")));
        }
        if !self.wants_timestamp() {
            return Ok(());
        }
        let refuse =
            |why: &str| Err(Error::invalid(format!("data stream timestamp field [{TIMESTAMP}] {why}")));
        match self.get(TIMESTAMP) {
            None => refuse("does not exist"),
            Some(field) if !matches!(field.kind, Kind::Date | Kind::DateNanos) => {
                refuse(&format!("is of type [{}], but [date,date_nanos] is expected", field.kind.name()))
            }
            Some(field) if !field.flag("doc_values", true) => refuse("doesn't have doc values"),
            Some(field) if !field.flag("index", true) => refuse("indexing can't be explicitly disabled"),
            Some(field) if field.options.contains_key("null_value") => {
                refuse("has disallowed [null_value] attribute specified")
            }
            Some(field) if field.flag("ignore_malformed", false) => {
                refuse("has disallowed [ignore_malformed] attribute specified")
            }
            Some(field) if field.flag("store", false) => refuse("has disallowed attributes: [store]"),
            Some(field) if !field.fields.is_empty() => refuse("has disallowed attributes: [fields]"),
            Some(field) if field.options.contains_key("script") => {
                refuse("has disallowed attributes: [script]")
            }
            Some(_) => Ok(()),
        }
    }

    /// Runtime fields as they were declared, by name.
    pub fn runtime(&self) -> impl Iterator<Item = (&String, &Value)> {
        let fields = self.options.get("runtime").and_then(Value::as_object).into_iter().flatten();
        fields.filter(|(_, field)| !field.is_null())
    }

    /// Adds what `new` says. Fails, possibly having taken over a part, if a
    /// field is there already as something else.
    pub fn merge(&mut self, new: &Mapping) -> Result<()> {
        if new.options.contains_key("subobjects") && new.is_dotted() != self.is_dotted() {
            let reason = "the [subobjects] parameter can't be updated for the object mapping [_doc]";
            return Err(Problem::bad("illegal_argument_exception", reason).into());
        }
        let dynamic = self.dynamic().unwrap_or(Dynamic::True);
        let fields = joined(&new.properties, "", dynamic, self.is_dotted())?;
        merge_fields(&mut self.properties, &fields, "", dynamic)?;
        for (option, value) in &new.options {
            match (option.as_str(), self.options.get_mut(option), value) {
                ("runtime", known, Value::Object(new)) => {
                    let mut fields = match known {
                        Some(Value::Object(known)) => std::mem::take(known),
                        _ => Map::new(),
                    };
                    for (name, field) in new {
                        // `null` takes one away.
                        match field {
                            Value::Null => fields.remove(name),
                            field => fields.insert(name.clone(), field.clone()),
                        };
                    }
                    self.options.insert(option.clone(), Value::Object(fields));
                }
                ("_source", known, new) => merge_source(known.as_deref(), new)?,
                // An empty one takes nothing back.
                ("_routing", Some(_), Value::Object(new)) if new.is_empty() => {}
                _ => {
                    self.options.insert(option.clone(), value.clone());
                }
            }
        }
        if self.options.get("runtime").and_then(Value::as_object).is_some_and(Map::is_empty) {
            self.options.remove("runtime");
        }
        Ok(())
    }

    /// Whether fields that are there are something else in `new`.
    pub fn differs(&self, new: &NewFields) -> bool {
        fn differ(fields: &BTreeMap<String, FieldMapping>, new: &BTreeMap<String, FieldMapping>) -> bool {
            new.iter().any(|(name, field)| match fields.get(name) {
                Some(known) if known.kind.is_object() && field.kind.is_object() => {
                    differ(&known.properties, &found(&field.properties, &known.properties, known.is_dotted()))
                }
                Some(known) => known != field && !known.is_completed_by(field),
                None => false,
            })
        }
        // A runtime field takes any value, but no mapped field comes beside it.
        let is_mapped = |field: Option<&FieldMapping>| field.is_some_and(|field| !field.kind.is_object());
        differ(&self.properties, &found(&new.properties, &self.properties, self.is_dotted()))
            || new.runtime.keys().any(|name| is_mapped(self.get(name)))
            || !new.properties.is_empty()
                && self.runtime().any(|(name, _)| is_mapped(find(&new.properties, name)))
    }

    /// Whether a mapping with these fields could not have come from documents
    /// that bring `new` as well.
    pub fn contradicts(&self, new: &NewFields) -> bool {
        let known = self.options.get("runtime").and_then(Value::as_object);
        let is_other =
            |(name, field)| known.and_then(|known| known.get(name)).is_some_and(|known| known != field);
        self.differs(new) || new.runtime.iter().any(is_other)
    }

    /// Whether there is anything at a path or under it, be it a runtime field.
    pub fn has(&self, path: &str) -> bool {
        fn under<'a>(name: &'a str, path: &str) -> Option<&'a str> {
            let rest = name.strip_prefix(path)?;
            if rest.is_empty() { Some(rest) } else { rest.strip_prefix('.') }
        }
        fn has(fields: &BTreeMap<String, FieldMapping>, path: &str) -> bool {
            fields.iter().any(|(name, field)| {
                under(name, path).is_some()
                    || under(path, name).is_some_and(|inside| has(&field.properties, inside))
            })
        }
        has(&self.properties, path) || self.runtime().any(|(name, _)| under(name, path).is_some())
    }

    /// Whether there are fields in `new` that are not there yet.
    pub fn lacks(&self, new: &NewFields) -> bool {
        fn lack(fields: &BTreeMap<String, FieldMapping>, new: &BTreeMap<String, FieldMapping>) -> bool {
            new.iter().any(|(name, field)| match fields.get(name) {
                Some(known) if known.kind.is_object() => {
                    lack(&known.properties, &found(&field.properties, &known.properties, known.is_dotted()))
                }
                Some(known) => known.is_completed_by(field),
                None => true,
            })
        }
        let known = self.options.get("runtime").and_then(Value::as_object);
        let is_known = |name: &String| known.is_some_and(|known| known.contains_key(name));
        let new_fields = found(&new.properties, &self.properties, self.is_dotted());
        lack(&self.properties, &new_fields) || !new.runtime.keys().all(is_known)
    }

    /// Adds the fields of `new` that are not there yet, whatever it says
    /// about the others. Returns whether there were any.
    pub fn add_missing(&mut self, new: &NewFields) -> bool {
        let properties = found(&new.properties, &self.properties, self.is_dotted());
        let is_new = add_missing(&mut self.properties, &properties);
        if new.runtime.is_empty() {
            return is_new;
        }
        let known = self.options.entry("runtime").or_insert_with(|| Map::new().into());
        let Some(known) = known.as_object_mut() else { return is_new };
        let before = known.len();
        for (name, field) in &new.runtime {
            known.entry(name.clone()).or_insert_with(|| field.clone());
        }
        is_new || known.len() > before
    }

    /// Every field that holds values, sub-fields right after their parent.
    /// Aliases do not.
    pub fn leaves(&self) -> Vec<Leaf<'_>> {
        fn walk<'a>(fields: &'a BTreeMap<String, FieldMapping>, path: &str, out: &mut Vec<Leaf<'a>>) {
            for (name, field) in fields {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                if field.kind.is_object() {
                    walk(&field.properties, &path, out);
                    continue;
                }
                if field.is_alias() {
                    continue;
                }
                out.push(Leaf { path: path.clone(), source: path.clone(), field, sub_field: false });
                for (sub, sub_field) in &field.fields {
                    let full = format!("{path}.{sub}");
                    out.push(Leaf { path: full, source: path.clone(), field: sub_field, sub_field: true });
                }
                walk(&field.properties, &path, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.properties, "", &mut out);
        out
    }

    /// The field or object at `path`.
    pub fn get(&self, path: &str) -> Option<&FieldMapping> {
        find(&self.properties, path)
    }

    /// Fields, objects and sub-fields, which is what their limit counts.
    pub fn num_fields(&self) -> usize {
        let fields: usize = self.properties.values().map(FieldMapping::num_fields).sum();
        fields + self.runtime().count()
    }

    fn to_json(&self) -> Value {
        let mut out = self.options.clone();
        // Said, but only what holds anyway.
        if out.get("_source").and_then(Value::as_object).is_some_and(Map::is_empty) {
            out.remove("_source");
        }
        if !self.properties.is_empty() {
            let fields = self.properties.iter().map(|(name, field)| (name.clone(), field.to_json()));
            out.insert("properties".into(), Value::Object(fields.collect()));
        }
        Value::Object(out)
    }
}

/// Fields that documents have and their mapping lacks, as they would be
/// added.
#[derive(Debug, Clone, Default)]
pub struct NewFields {
    pub properties: BTreeMap<String, FieldMapping>,
    /// By their full names.
    pub runtime: Map<String, Value>,
}

impl NewFields {
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty() && self.runtime.is_empty()
    }

    /// Fields, objects and sub-fields.
    pub fn num_fields(&self) -> usize {
        self.properties.values().map(FieldMapping::num_fields).sum::<usize>() + self.runtime.len()
    }

    /// Adds the fields of `new` that are not there yet. Returns whether there
    /// were any.
    pub fn add_missing(&mut self, new: &Self) -> bool {
        let missing = new.runtime.iter().filter(|(name, _)| !self.runtime.contains_key(*name));
        let missing: Vec<_> = missing.map(|(name, field)| (name.clone(), field.clone())).collect();
        let is_new = !missing.is_empty();
        self.runtime.extend(missing);
        add_missing(&mut self.properties, &new.properties) || is_new
    }
}

/// How many documents one stands for. The only metadata that documents have
/// in themselves. An index has a column for it once one of them does.
pub const DOC_COUNT: &str = "_doc_count";

/// Names a mapping cannot give to fields.
pub const METADATA: &[&str] = &[
    "_data_stream_timestamp",
    DOC_COUNT,
    "_field_names",
    "_id",
    "_ignored",
    "_index",
    "_index_mode",
    "_nested_path",
    "_primary_term",
    "_routing",
    "_seq_no",
    "_source",
    "_tier",
    "_tsid",
    "_version",
];

/// A field that holds values.
#[derive(Debug, Clone)]
pub struct Leaf<'a> {
    pub path: String,
    /// Whose values it holds: its own path, or its parent's for a sub-field.
    pub source: String,
    pub field: &'a FieldMapping,
    pub sub_field: bool,
}

pub(crate) fn in_mapping(error: Error) -> Error {
    match error {
        Error::Problem(mut cause) => {
            let reason = format!("Failed to parse mapping: {}", cause.reason);
            // One about the mapping of a field is there only for its reason.
            let inner = cause.cause.take_if(|inner| inner.kind == "mapper_parsing_exception");
            let cause = inner.unwrap_or(cause);
            Problem::bad("mapper_parsing_exception", reason).because(*cause).into()
        }
        other => other,
    }
}

impl TryFrom<Value> for Mapping {
    type Error = Error;
    fn try_from(value: Value) -> Result<Self> {
        let Value::Object(mut options) = value else {
            return Err(mapping_error("Expected a map for the mapping"));
        };
        let properties = match options.remove("properties") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(value) => parse_fields(value)?,
        };
        Ok(Self { properties, options })
    }
}

impl Serialize for Mapping {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn mapping(value: Value) -> Mapping {
        Mapping::from_request(&value).unwrap()
    }

    fn reason(result: Result<impl std::fmt::Debug>) -> String {
        result.unwrap_err().to_string()
    }

    #[test]
    fn returned_as_given_without_what_holds_anyway() {
        let given = mapping(json!({
            "dynamic": false,
            "properties": {
                "sku": { "type": "keyword", "index": true, "doc_values": "true", "norms": false, "ignore_above": 9 },
                "size": { "dynamic": "strict", "properties": { "mm": { "type": "short", "coerce": true } } },
                "price.net": { "type": "scaled_float", "scaling_factor": 100 },
                "name": { "type": "text", "norms": false, "fields": { "raw": { "type": "keyword" } } },
                "extra": { "type": "object" },
                "parts": { "type": "nested" },
            }
        }));
        let expected = json!({
            "dynamic": "false",
            "properties": {
                "sku": { "type": "keyword", "ignore_above": 9 },
                "size": { "dynamic": "strict", "properties": { "mm": { "type": "short", "coerce": true } } },
                "price": { "properties": { "net": { "type": "scaled_float", "scaling_factor": 100 } } },
                "name": { "type": "text", "norms": false, "fields": { "raw": { "type": "keyword" } } },
                "extra": { "type": "object" },
                "parts": { "type": "nested" },
            }
        });
        assert_eq!(serde_json::to_value(&given).unwrap(), expected);
        assert_eq!(serde_json::from_value::<Mapping>(expected).unwrap(), given);
        let paths: Vec<String> = given.leaves().into_iter().map(|leaf| leaf.path).collect();
        assert_eq!(paths, ["name", "name.raw", "price.net", "size.mm", "sku"]);
        assert_eq!(given.get("name.raw").unwrap().kind, Kind::Keyword);
        assert_eq!(given.get("size.mm").unwrap().kind, Kind::Short);
        assert_eq!(given.num_fields(), 9);
    }

    #[test]
    fn mistakes_are_named() {
        let of = |field: Value| reason(Mapping::from_request(&json!({ "properties": { "f": field } })));
        assert_eq!(
            of(json!({ "type": "keyword", "colour": 1 })),
            "Failed to parse mapping: unknown parameter [colour] on mapper [f] of type [keyword]"
        );
        assert!(
            of(json!({ "type": "words" })).contains("mapper type [words] declared on field [f] does not")
        );
        assert!(of(json!({ "type": "long", "scaling_factor": 2 })).contains("unknown parameter"));
        let terms =
            |kind: &str, index: bool| of(json!({ "type": kind, "index": index, "index_terms": true }));
        assert!(terms("short", true).contains("only supported on [integer] and [long] fields"));
        assert!(terms("unsigned_long", true).contains("unknown parameter [index_terms]"));
        assert!(terms("long", false).contains("[index_terms] requires that [index] is true"));
        assert_eq!(
            reason(Mapping::from_request(&json!({ "propertys": {} }))),
            "Failed to parse mapping: Root mapping definition has unsupported parameters:  [propertys : {}]"
        );
    }

    #[test]
    fn grows_but_does_not_change() {
        let mut known = mapping(json!({ "properties": {
            "a": { "type": "keyword", "ignore_above": 5 },
            "o": { "properties": { "x": { "type": "long" } } },
        }}));
        let mut put = |new: Value| known.merge(&mapping(json!({ "properties": new })));
        put(json!({ "a": { "type": "keyword", "fields": { "t": { "type": "text" } } } })).unwrap();
        put(json!({ "o.y": { "type": "date" }, "b": { "type": "ip" } })).unwrap();
        assert_eq!(
            reason(put(json!({ "a": { "type": "long" } }))),
            "mapper [a] cannot be changed from type [keyword] to [long]"
        );
        assert!(reason(put(json!({ "a": { "type": "keyword", "index": false } }))).contains("[index]"));
        assert!(reason(put(json!({ "o": { "type": "long" } }))).contains("object mapping"));
        let paths: Vec<String> = known.leaves().into_iter().map(|leaf| leaf.path).collect();
        assert_eq!(paths, ["a", "a.t", "b", "o.x", "o.y"]);
    }

    #[test]
    fn shapes_have_options_of_their_own() {
        let of = |kind: &str, options: Value| {
            let mut field = json!({ "type": kind });
            field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            Mapping::from_request(&json!({ "properties": { "g": field } }))
        };
        let shown = |mapping: &Mapping| serde_json::to_value(mapping).unwrap()["properties"]["g"].clone();
        for (given, name) in
            [("left", "LEFT"), ("cw", "LEFT"), ("counterclockwise", "RIGHT"), ("RIGHT", "RIGHT")]
        {
            for kind in ["shape", "geo_shape"] {
                let mapping = of(kind, json!({ "orientation": given })).unwrap();
                assert_eq!(shown(&mapping), json!({ "type": kind, "orientation": name }));
            }
        }
        for form in [json!("3,4"), json!([3, 4, 5]), json!("POINT (3 4)"), json!({ "x": 3, "y": 4 })] {
            let mapping = of("point", json!({ "null_value": form })).unwrap();
            assert_eq!(shown(&mapping)["null_value"], json!({ "x": 3.0, "y": 4.0 }), "{form}");
        }
        for (kind, options, why) in [
            ("geo_shape", json!({ "orientation": "up" }), "up"),
            ("geo_shape", json!({ "null_value": "POINT (1 2)" }), "unknown parameter [null_value]"),
            ("geo_shape", json!({ "tree_levels": 3 }), "deprecated parameters [tree_levels]"),
            (
                "geo_shape",
                json!({ "fields": { "g": { "type": "geo_shape" } } }),
                "cannot be used in multi field",
            ),
            ("shape", json!({ "store": true }), "unknown parameter [store]"),
            ("point", json!({ "coerce": true }), "unknown parameter [coerce]"),
            ("point", json!({ "null_value": "north" }), "unsupported symbol [n]"),
        ] {
            let told = reason(of(kind, options.clone()));
            assert!(told.contains(why), "{kind} {options}: {told}");
        }

        // How shapes are read may change, but not what is held of them.
        let mut known = of("geo_shape", json!({ "orientation": "left" })).unwrap();
        known.merge(&of("geo_shape", json!({ "coerce": true })).unwrap()).unwrap();
        assert_eq!(shown(&known), json!({ "type": "geo_shape", "coerce": true }));
        for option in ["index", "doc_values"] {
            let told = reason(known.merge(&of("geo_shape", json!({ option: false })).unwrap()));
            assert!(told.contains(&format!("Cannot update parameter [{option}]")), "{told}");
        }
        let mut known = of("point", json!({ "null_value": "1,2" })).unwrap();
        known.merge(&of("point", json!({ "null_value": [1, 2] })).unwrap()).unwrap();
        let told = reason(known.merge(&of("point", json!({ "null_value": [1, 3] })).unwrap()));
        assert!(told.contains("[null_value] from [1.0, 2.0] to [1.0, 3.0]"), "{told}");
    }

    #[test]
    fn points_have_options_of_their_own() {
        let of = |options: Value| {
            let mut field = json!({ "type": "geo_point" });
            field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            Mapping::from_request(&json!({ "properties": { "p": field } }))
        };
        for form in [json!("4,3"), json!([3, 4]), json!("POINT (3 4)"), json!({ "lat": 4, "lon": 3 })] {
            let shown = serde_json::to_value(of(json!({ "null_value": form })).unwrap()).unwrap();
            assert_eq!(shown["properties"]["p"]["null_value"], json!({ "lat": 4.0, "lon": 3.0 }), "{form}");
        }
        assert!(of(json!({ "null_value": "91,0" })).is_err());
        assert!(reason(of(json!({ "analyzer": "standard" }))).contains("unknown parameter [analyzer]"));
        assert!(reason(of(json!({ "time_series_dimension": true }))).contains("cannot be set to geo_point"));

        let mut known = of(json!({ "null_value": "4,3" })).unwrap();
        known.merge(&of(json!({ "null_value": [3, 4], "ignore_z_value": false })).unwrap()).unwrap();
        let told = reason(known.merge(&of(json!({ "null_value": "4,4" })).unwrap()));
        assert!(told.contains("Cannot update parameter [null_value]"), "{told}");
        assert!(
            reason(known.merge(&of(json!({ "null_value": "4,3", "index": false })).unwrap()))
                .contains("[index]")
        );
    }

    #[test]
    fn names_have_dots_where_there_are_no_objects() {
        let long = json!({ "type": "long" });
        let flat = |fields: Value| json!({ "subobjects": false, "properties": fields });
        let given = json!({
            "a": { "type": "keyword" }, "a.b": long, "o": { "properties": { "x": long, "y.z": long } },
            "e": { "type": "object" },
        });
        let expected = json!({ "a": { "type": "keyword" }, "a.b": long, "o.x": long, "o.y.z": long });
        let mut known = mapping(flat(given));
        assert_eq!(json!(known), flat(expected.clone()));
        assert_eq!((known.depth(), known.get("o.y.z").map(|field| field.kind)), (3, Some(Kind::Long)));
        let mut inner =
            mapping(json!({ "properties": { "p": { "type": "object", "subobjects": "false" } } }));
        inner.merge(&mapping(json!({ "properties": { "p.a.b": long } }))).unwrap();
        assert_eq!(json!(inner), json!({ "properties": { "p": flat(json!({ "a.b": long })) } }));

        let more = mapping(json!({ "properties": { "o": { "properties": { "w": long, "x": long } } } }));
        let found = NewFields { properties: more.properties.clone(), ..NewFields::default() };
        assert!(known.lacks(&found) && !known.differs(&found));
        assert!(known.clone().add_missing(&found));
        known.merge(&more).unwrap();
        assert_eq!(known.properties.keys().collect::<Vec<_>>(), ["a", "a.b", "o.w", "o.x", "o.y.z"]);
        for (new, why) in [
            (
                json!({ "properties": { "a.b": { "type": "ip" } } }),
                "mapper [a.b] cannot be changed from type",
            ),
            (json!({ "subobjects": true }), "the [subobjects] parameter can't be updated"),
            (
                json!({ "properties": { "n": { "type": "object", "dynamic": "strict" } } }),
                "[dynamic] (STRICT)",
            ),
        ] {
            let error = known.clone().merge(&mapping(new.clone())).unwrap_err().to_string();
            assert!(error.contains(why), "{new}: {error}");
        }

        for (fields, why) in [
            (json!({ "n": { "enabled": false } }), "no fields with the prefix [n] are allowed"),
            (json!({ "n": { "type": "object", "subobjects": true } }), "the value of [subobjects] is [true]"),
            (
                json!({ "o": { "properties": { "n": { "type": "object", "dynamic": false } } } }),
                "Auto-flattening [o.n]",
            ),
            (
                json!({ "t": { "type": "text", "fields": { "raw": { "type": "keyword" } } }, "t.raw": long }),
                "Field [t.raw] is defined more than once",
            ),
            (json!({ " ": long }), "field name cannot contain only whitespaces"),
        ] {
            let error = Mapping::from_request(&flat(fields.clone())).unwrap_err().to_string();
            assert!(error.contains(why), "{fields}: {error}");
        }
        for (name, why) in [
            ("", "field name cannot be an empty string"),
            ("a..b", "field name cannot be an empty string: [a..b]"),
            ("..", "field name cannot contain only dots"),
            ("a. ", "field name cannot contain only whitespaces: [a. ]"),
        ] {
            let error = Mapping::from_request(&json!({ "properties": { name: long } })).unwrap_err();
            assert_eq!(error.to_string(), format!("Failed to parse mapping: {why}"));
        }
        let error = Mapping::from_request(&json!({ "subobjects": "auto" })).unwrap_err().to_string();
        assert!(error.contains("unknown subobjects value: auto"), "{error}");
        // However it is written, a path has an end.
        let deep = (0..40).fold(long, |field, _| json!({ "properties": { "o.o": field } }));
        assert!(Mapping::from_request(&flat(json!({ "o": deep }))).is_err());
    }

    #[test]
    fn names_with_dots_speak_of_plain_objects() {
        let long = json!({ "type": "long" });
        let nested = json!({ "properties": { "n": { "type": "nested", "properties": { "k": long } } } });
        let error = Mapping::from_request(&json!({ "properties": { "o": nested, "o.n.z": long } }));
        let error = error.unwrap_err().to_string();
        assert!(error.contains("can't merge a non-nested mapping [o.n] with a nested mapping"), "{error}");
        mapping(json!({ "properties": { "o": nested, "o.z": long } }));
    }

    #[test]
    fn nested_objects_can_have_names_with_dots() {
        let long = json!({ "type": "long" });
        let nested = |fields: Value| json!({ "type": "nested", "properties": fields });
        let flat = |fields: Value| json!({ "subobjects": false, "properties": fields });
        let mut known = mapping(flat(
            json!({ "a": long, "o": { "properties": { "n": nested(json!({ "x.y": long })) } } }),
        ));
        let inside = json!({ "x": { "properties": { "y": long } } });
        assert_eq!(json!(known), flat(json!({ "a": long, "o.n": nested(inside) })));

        // What documents bring stays in the objects it was in.
        let more = json!({ "properties": { "o": { "properties": { "b": long, "n": { "properties": { "z": { "properties": { "w": long } } } } } } } });
        let found = NewFields { properties: mapping(more).properties, ..NewFields::default() };
        assert!(known.lacks(&found) && known.add_missing(&found) && !known.lacks(&found));
        assert_eq!(known.properties.keys().collect::<Vec<_>>(), ["a", "o.b", "o.n"]);
        assert_eq!(known.get("o.n.z.w").map(|field| field.kind), Some(Kind::Long));

        for (new, why) in [
            (json!({ "o.n.v": long }), "Field [o.n.v] cannot be added because [o.n] is a nested field"),
            (json!({ "o.n": { "properties": { "v": long } } }), "Field [o.n.v] cannot be added"),
            (json!({ "a": nested(json!({})) }), "can't merge a non-nested mapping [a] with a nested mapping"),
        ] {
            let mut grown = known.clone();
            let merged = grown.merge(&mapping(json!({ "properties": new })));
            let error = merged.and_then(|()| grown.check_names()).unwrap_err().to_string();
            assert!(error.contains(why), "{new}: {error}");
        }
    }
}
