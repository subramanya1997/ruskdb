//! Templates: what indexes get when they are created, by their names. They
//! are kept in the registry.
//!
//! An index template says all that the indexes it matches get, partly
//! through component templates that several of them share; the one with the
//! highest priority applies. Legacy templates apply all at once, and only if
//! no index template does.

mod merge;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{
    CURRENT_FORMAT, Error, FieldMapping, IndexConfig, Kind, Mapping, Problem, Result, StoredScripts,
    TIMESTAMP,
};
use ruskdb_metastore::aliases::validate_alias_name;
use ruskdb_metastore::names::{date_name, matches};
use ruskdb_metastore::{Alias, FailureOptions, Lifecycle, Manifest, Section, Streams, now_ms};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

pub(crate) use self::merge::overlay_values;
use crate::Node;
use crate::api::settings;
use crate::streams::{check, only_creates, prepare, thins_out};
use crate::warnings::{DYNAMIC_TEMPLATES, about_dots, about_doubles, about_source_mode};

/// Name patterns one template may have.
const MAX_PATTERNS: usize = 256;

/// What a template gives to an index, or a request to create one asks for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Content {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mappings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<BTreeMap<String, Alias>>,
    /// About the data streams it makes. What is `null` takes back what the
    /// templates before it say.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "even_null")]
    pub data_stream_options: Option<Value>,
    /// For how long the data streams it makes keep documents. Here, too, a
    /// part that is `null` takes back what was said before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Value>,
}

fn even_null<'de, D: Deserializer<'de>>(from: D) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(from).map(Some)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComponentTemplate {
    pub template: Content,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<bool>,
    pub created_date_millis: u64,
    pub modified_date_millis: u64,
}

/// What a template says about the data streams it makes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTemplate {
    pub hidden: bool,
    pub allow_custom_routing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexTemplate {
    pub index_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<Content>,
    /// Component templates, later ones over earlier ones.
    #[serde(default)]
    pub composed_of: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    /// It makes data streams and no indexes of their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_stream: Option<StreamTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_auto_create: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_missing_component_templates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<bool>,
    pub created_date_millis: u64,
    pub modified_date_millis: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacyTemplate {
    pub order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    pub index_patterns: Vec<String>,
    #[serde(flatten)]
    pub content: Content,
}

/// All templates there are.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Templates {
    #[serde(default)]
    pub index: BTreeMap<String, IndexTemplate>,
    #[serde(default)]
    pub component: BTreeMap<String, ComponentTemplate>,
    #[serde(default)]
    pub legacy: BTreeMap<String, LegacyTemplate>,
}

impl Content {
    fn dynamic_templates(&self) -> Option<&Value> {
        self.mappings.as_ref()?.get(DYNAMIC_TEMPLATES)
    }
}

impl Section for Templates {
    const NAME: &'static str = "templates";
}

/// An index as it is about to be created.
#[derive(Debug, Clone, Default)]
pub struct Design {
    pub config: IndexConfig,
    pub aliases: BTreeMap<String, Alias>,
    /// Those of a data stream, if anything is said about them.
    pub options: Option<Value>,
    pub lifecycle: Option<Value>,
}

/// Puts what one template says about data streams over what those before it
/// say. The parts are those that [`Content`] may have.
fn put_over(under: &mut Option<Value>, over: &Value) {
    let Value::Object(over) = over else {
        *under = None;
        return;
    };
    let under = under.get_or_insert_with(|| json!({}));
    for (name, value) in over {
        // How long to keep something is a value, even if that is for ever.
        let is_value = name == "data_retention" || !matches!(value, Value::Object(_) | Value::Null);
        let mut before = under.get(name).cloned();
        if is_value {
            before = Some(value.clone());
        } else {
            put_over(&mut before, value);
        }
        let Some(under) = under.as_object_mut() else { return };
        match before {
            Some(Value::Object(empty)) if empty.is_empty() => under.remove(name),
            Some(value) => under.insert(name.clone(), value),
            None => under.remove(name),
        };
    }
}

impl Design {
    fn new(index: &str) -> Self {
        let config = IndexConfig { format: CURRENT_FORMAT, name: index.to_string(), ..Default::default() };
        Self { config, ..Self::default() }
    }

    /// What is asked of the failure store of a data stream.
    pub(crate) fn failure_options(&self) -> Result<Option<FailureOptions>> {
        let options = self.options.as_ref().and_then(|options| options.get("failure_store"));
        options.map(FailureOptions::deserialize).transpose().map_err(Error::internal)
    }

    /// How long a data stream is to keep its documents.
    pub(crate) fn lifecycle(&self) -> Result<Option<Lifecycle>> {
        self.lifecycle.as_ref().map(Lifecycle::deserialize).transpose().map_err(Error::internal)
    }

    pub(crate) fn add(&mut self, content: &Content) -> Result<()> {
        if let Some(settings) = &content.settings {
            settings::apply(&mut self.config, settings)?;
        }
        if let Some(mappings) = &content.mappings {
            let known = &mut self.config.mapping;
            merge::overlay(known, Mapping::from_request_for(mappings, known)?)?;
            about_source_mode(mappings);
        }
        if let Some(options) = &content.data_stream_options {
            put_over(&mut self.options, options);
        }
        if let Some(lifecycle) = &content.lifecycle {
            put_over(&mut self.lifecycle, lifecycle);
            if let Some(Value::Object(lifecycle)) = &mut self.lifecycle {
                lifecycle.retain(|_, value| !value.is_null());
            }
        }
        self.add_aliases(content)
    }

    fn add_aliases(&mut self, content: &Content) -> Result<()> {
        for (name, alias) in content.aliases.iter().flatten() {
            self.aliases.insert(alias_name(name, &self.config.name)?, alias.clone());
        }
        Ok(())
    }
}

/// The name of an alias in a template, for one index.
fn alias_name(name: &str, index: &str) -> Result<String> {
    Ok(date_name(&name.replace("{index}", index), now_ms())?.into_owned())
}

fn matches_any(patterns: &[String], index: &str) -> bool {
    patterns.iter().any(|pattern| matches(pattern, index))
}

fn matches_all(patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| !pattern.is_empty() && pattern.bytes().all(|b| b == b'*'))
}

/// Whether some name matches both patterns.
fn overlap(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    // `row[j]`: what is before `i` in `a` and before `j` in `b` can be the
    // same.
    let mut row = vec![false; b.len() + 1];
    row[0] = true;
    for i in 0..=a.len() {
        let mut next = vec![false; b.len() + 1];
        for j in 0..=b.len() {
            if j > 0 && row[j - 1] && b[j - 1] == b'*' {
                row[j] = true;
            }
            if !row[j] || i == a.len() {
                continue;
            }
            if a[i] == b'*' {
                next[j] = true;
                // Takes any further character of the other.
                if j < b.len() {
                    row[j + 1] = true;
                }
            }
            if j < b.len() && a[i] == b[j] {
                next[j + 1] = true;
            }
            if j < b.len() && b[j] == b'*' {
                next[j] = true;
            }
        }
        if i == a.len() {
            return row[b.len()];
        }
        row = next;
    }
    false
}

fn overlap_any(a: &[String], b: &[String]) -> bool {
    a.iter().any(|a| b.iter().any(|b| overlap(a, b)))
}

pub fn invalid_template(name: &str, why: impl std::fmt::Display) -> Error {
    Problem::bad(
        "invalid_index_template_exception",
        format!("index_template [{name}] invalid, cause [{why}]"),
    )
    .into()
}

/// `Validation Failed: 1: ...;2: ...;`
pub fn failed_validation(reasons: &[String]) -> String {
    let reasons: String = reasons.iter().zip(1..).map(|(reason, n)| format!("{n}: {reason};")).collect();
    format!("Validation Failed: {reasons}")
}

fn check_name(name: &str) -> Result<()> {
    let mut wrong = Vec::new();
    for (found, what) in [(' ', "a space"), (',', "a ','"), ('#', "a '#'"), ('*', "a '*'")] {
        if name.contains(found) {
            wrong.push(format!("name must not contain {what}"));
        }
    }
    if name.starts_with('_') {
        wrong.push("name must not start with '_'".into());
    }
    if name.to_lowercase() != name {
        wrong.push("name must be lower cased".into());
    }
    if name.is_empty() || name.len() > 255 {
        wrong.push("name must have 1 to 255 bytes".into());
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(invalid_template(name, failed_validation(&wrong))),
    }
}

fn check_patterns(name: &str, patterns: &[String]) -> Result<()> {
    if patterns.len() > MAX_PATTERNS {
        return Err(invalid_template(name, format!("more than {MAX_PATTERNS} index patterns")));
    }
    let mut wrong = Vec::new();
    for pattern in patterns {
        for (found, what) in [(' ', "a space"), (',', "a ','"), ('#', "a '#'"), (':', "a ':'")] {
            if pattern.contains(found) {
                wrong.push(format!("index_patterns [{pattern}] must not contain {what}"));
            }
        }
        if pattern.starts_with('_') {
            wrong.push(format!("index_pattern [{pattern}] must not start with '_'"));
        }
        if let Some(c) = pattern.chars().find(|c| matches!(c, '"' | '/' | '<' | '>' | '?' | '\\' | '|')) {
            wrong.push(format!("index_pattern [{pattern}] must not contain [{c}]"));
        }
        if pattern.is_empty() || pattern.len() > 255 {
            wrong.push(format!("index_pattern [{pattern}] must have 1 to 255 bytes"));
        }
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(invalid_template(name, failed_validation(&wrong))),
    }
}

/// Which templates there are whose patterns share a name with these, and
/// what theirs are.
fn list_patterns(found: &[(&String, &Vec<String>)]) -> (String, String) {
    let names: Vec<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
    let patterns: Vec<String> =
        found.iter().map(|(name, patterns)| format!("{name} => [{}]", patterns.join(", "))).collect();
    (names.join(", "), patterns.join("; "))
}

impl Templates {
    /// The index template for an index of this name. One whose pattern is
    /// just `*` leaves hidden indexes alone.
    pub fn matching(&self, index: &str, hidden: bool) -> Option<(&String, &IndexTemplate)> {
        let applies =
            |patterns: &[String]| matches_any(patterns, index) && !(hidden && matches_all(patterns));
        self.index
            .iter()
            .filter(|(_, template)| applies(&template.index_patterns))
            .max_by_key(|(_, template)| template.priority.unwrap_or(0))
    }

    /// Whether a data stream of this name can go on with a new index.
    fn serves(&self, stream: &str) -> bool {
        self.matching(stream, false).is_some_and(|(_, template)| template.data_stream.is_some())
    }

    /// Those of the data streams that could go on `before` and cannot any more.
    fn orphans<'a>(&self, before: &Self, streams: &'a Streams) -> Vec<&'a str> {
        let names = streams.iter().map(|(name, _)| name);
        names.filter(|name| !self.serves(name) && before.serves(name)).collect()
    }

    /// Refuses the index template `name`, which is among these, if it takes
    /// data streams away from the ones they had `before`.
    fn check_orphans(&self, before: &Self, name: &str, streams: &Streams) -> Result<()> {
        let orphans = self.orphans(before, streams);
        if orphans.is_empty() {
            return Ok(());
        }
        let IndexTemplate { index_patterns, priority, data_stream, .. } = &self.index[name];
        Err(Error::invalid(format!(
            "composable template [{name}] with index patterns [{}], priority [{}]{} would cause data streams \
             [{}] to no longer match a data stream template",
            index_patterns.join(", "),
            priority.unwrap_or(0),
            if data_stream.is_none() { " and no data stream configuration" } else { "" },
            orphans.join(", ")
        )))
    }

    fn legacy_matching(&self, index: &str, hidden: bool) -> Vec<&LegacyTemplate> {
        let applies =
            |patterns: &[String]| matches_any(patterns, index) && !(hidden && matches_all(patterns));
        let mut found: Vec<&LegacyTemplate> =
            self.legacy.values().filter(|template| applies(&template.index_patterns)).collect();
        found.sort_by_key(|template| template.order);
        found
    }

    /// What an index template gives on its own.
    pub fn compose(&self, index: &str, template: &IndexTemplate) -> Result<Design> {
        let mut design = Design::new(index);
        if template.data_stream.is_some() {
            let time = FieldMapping::new(Kind::Date);
            design.config.mapping.properties.insert(TIMESTAMP.into(), time);
        }
        for component in template.composed_of.iter().filter_map(|name| self.component.get(name)) {
            design.add(&component.template)?;
        }
        if let Some(content) = &template.template {
            design.add(content)?;
        }
        if template.data_stream.is_some() {
            let options = &mut design.config.mapping.options;
            options.insert("_data_stream_timestamp".into(), json!({ "enabled": true }));
        }
        // Then no document can be found without its routing.
        if template.data_stream.is_some_and(|stream| stream.allow_custom_routing) {
            let options = &mut design.config.mapping.options;
            if options.get("_routing").is_some_and(|routing| routing["required"] == json!(false)) {
                let reason = "contradicting `_routing.required` settings";
                return Err(Problem::bad("mapper_parsing_exception", reason).into());
            }
            options.insert("_routing".into(), json!({ "required": true }));
        }
        Ok(design)
    }

    /// What an index of this name will be like if a write creates it.
    pub(crate) fn planned(&self, index: &str) -> Result<IndexConfig> {
        let design = match self.matching(index, false) {
            Some((_, template)) => self.compose(index, template)?,
            None => self.design(index, &Content::default())?,
        };
        Ok(design.config)
    }

    /// The index that a request asks for, with what templates add to it.
    pub fn design(&self, index: &str, request: &Content) -> Result<Design> {
        let mut design = Design::new(index);
        if let Some(settings) = &request.settings {
            settings::apply(&mut design.config, settings)?;
        }
        let hidden = design.config.is_hidden();
        if let Some((name, template)) = self.matching(index, hidden) {
            if template.data_stream.is_some() {
                return Err(Error::invalid(format!(
                    "cannot create index with name [{index}], because it matches with template [{name}] that \
                     creates data streams only, use create data stream api instead"
                )));
            }
            let mut design = self.compose(index, template)?;
            design.add(request)?;
            return Ok(design);
        }
        let mut design = Design::new(index);
        let legacy = self.legacy_matching(index, hidden);
        if legacy.is_empty() {
            design.add(request)?;
            return Ok(design);
        }
        let mut mappings = Map::new();
        for content in legacy.iter().map(|template| &template.content).chain([request]) {
            if let Some(settings) = &content.settings {
                settings::apply(&mut design.config, settings)?;
            }
            design.add_aliases(content)?;
            if let Some(content) = &content.mappings {
                // Written one way, so that the same field is found at the
                // same place.
                let known = &mut design.config.mapping;
                let over = Mapping::from_request_for(content, known)?;
                let Value::Object(mut over) = serde_json::to_value(over).map_err(Error::internal)? else {
                    continue;
                };
                merge::fill_in(&mut over, &mappings);
                mappings = over;
                *known = Mapping::from_request(&Value::Object(mappings.clone()))?;
            }
        }
        Ok(design)
    }

    /// The other templates that match some of the names that these patterns
    /// match, legacy ones first.
    pub fn overlapping(&self, name: Option<&str>, patterns: &[String]) -> Vec<(&String, &Vec<String>)> {
        let legacy = self.legacy.iter().map(|(name, template)| (name, &template.index_patterns));
        let others = self.index.iter().filter(|(other, _)| Some(other.as_str()) != name);
        legacy
            .chain(others.map(|(name, template)| (name, &template.index_patterns)))
            .filter(|(_, theirs)| overlap_any(patterns, theirs))
            .collect()
    }

    /// Adds an index template or replaces one, if it goes with the others.
    fn put_index(&mut self, name: &str, mut template: IndexTemplate, create: bool) -> Result<()> {
        check_name(name)?;
        check_patterns(name, &template.index_patterns)?;
        let known = self.index.get(name);
        if create && known.is_some() {
            return Err(Error::invalid(format!("index template [{name}] already exists")));
        }
        let hides = |content: &Content| {
            let mut design = Design::default();
            content.settings.as_ref().is_some_and(|settings| {
                settings::apply(&mut design.config, settings).is_ok()
                    && design.config.settings.contains_key("hidden")
            })
        };
        if matches_all(&template.index_patterns) && template.template.as_ref().is_some_and(hides) {
            let reason = "global composable templates may not specify the setting index.hidden".to_string();
            let reason = failed_validation(&[reason]);
            return Err(Problem::bad("action_request_validation_exception", reason).into());
        }
        let may_miss = template.ignore_missing_component_templates.as_deref().unwrap_or_default();
        let missing: Vec<&str> = template
            .composed_of
            .iter()
            .filter(|component| !self.component.contains_key(*component))
            .map(String::as_str)
            .collect();
        if missing.iter().any(|component| !may_miss.iter().any(|name| name == component)) {
            let what = match may_miss.is_empty() {
                true => format!("specifies component templates [{}] that do not exist", missing.join(", ")),
                false => {
                    let those: Vec<&str> = missing
                        .into_iter()
                        .filter(|name| !may_miss.iter().any(|other| other == name))
                        .collect();
                    format!(
                        "specifies a missing component templates [{}] that does not exist",
                        those.join(", ")
                    )
                }
            };
            return Err(invalid_template(name, format!("index template [{name}] {what}")));
        }
        let priority = template.priority.unwrap_or(0);
        let rivals: Vec<(&String, &Vec<String>)> = self
            .index
            .iter()
            .filter(|(other, theirs)| *other != name && theirs.priority.unwrap_or(0) == priority)
            .map(|(other, theirs)| (other, &theirs.index_patterns))
            .filter(|(_, theirs)| overlap_any(&template.index_patterns, theirs))
            .collect();
        if !rivals.is_empty() {
            let (names, patterns) = list_patterns(&rivals);
            return Err(Error::invalid(format!(
                "index template [{name}] has index patterns [{}] matching patterns from existing templates \
                 [{names}] with patterns ({patterns}) that have the same priority [{priority}], multiple index \
                 templates may not match during index creation, please use a different priority",
                template.index_patterns.join(", ")
            )));
        }
        template.modified_date_millis = now_ms();
        template.created_date_millis =
            known.map_or(template.modified_date_millis, |known| known.created_date_millis);
        self.index.insert(name.to_string(), template);
        Ok(())
    }

    fn put_component(&mut self, name: &str, mut template: ComponentTemplate, create: bool) -> Result<()> {
        check_name(name)?;
        let known = self.component.get(name);
        if create && known.is_some() {
            return Err(Error::invalid(format!("component template [{name}] already exists")));
        }
        template.modified_date_millis = now_ms();
        template.created_date_millis =
            known.map_or(template.modified_date_millis, |known| known.created_date_millis);
        self.component.insert(name.to_string(), template);
        Ok(())
    }

    fn put_legacy(&mut self, name: &str, template: LegacyTemplate, create: bool) -> Result<()> {
        check_name(name)?;
        check_patterns(name, &template.index_patterns)?;
        let known = self.legacy.get(name);
        if create && known.is_some() {
            return Err(Error::invalid(format!("index_template [{name}] already exists")));
        }
        let same = known.is_some_and(|known| known.index_patterns == template.index_patterns);
        let hidden_by: Vec<(&String, &Vec<String>)> = self
            .index
            .iter()
            .map(|(other, theirs)| (other, &theirs.index_patterns))
            .filter(|(_, theirs)| overlap_any(&template.index_patterns, theirs))
            .collect();
        if !hidden_by.is_empty() && !same && !matches_all(&template.index_patterns) {
            let (names, patterns) = list_patterns(&hidden_by);
            return Err(Error::invalid(format!(
                "legacy template [{name}] has index patterns [{}] matching patterns from existing composable \
                 templates [{names}] with patterns ({patterns}), use composable templates (/_index_template) \
                 instead",
                template.index_patterns.join(", ")
            )));
        }
        self.legacy.insert(name.to_string(), template);
        Ok(())
    }

    /// Takes away the component templates that `names` matches, unless one
    /// is in use.
    fn delete_components(&mut self, names: &str) -> Result<()> {
        let missing = |name| Problem::new(404, "resource_not_found_exception", name).into();
        let doomed = named(self.component.keys(), names, missing)?;
        let used: Vec<&str> = doomed
            .iter()
            .filter(|name| self.index.values().any(|template| template.needs(name)))
            .map(String::as_str)
            .collect();
        if !used.is_empty() {
            let users: Vec<&str> = self
                .index
                .iter()
                .filter(|(_, template)| used.iter().any(|name| template.needs(name)))
                .map(|(name, _)| name.as_str())
                .collect();
            return Err(Error::invalid(format!(
                "component templates [{}] cannot be removed as they are still in use by index templates [{}]",
                used.join(", "),
                users.join(", ")
            )));
        }
        self.component.retain(|name, _| !doomed.contains(name));
        Ok(())
    }
}

impl IndexTemplate {
    fn needs(&self, component: &str) -> bool {
        let is = |name: &String| name == component;
        self.composed_of.iter().any(is) && !self.ignore_missing_component_templates.iter().flatten().any(is)
    }
}

/// What the parts of a comma-separated list match. Each has to match
/// something, except for `*`.
fn named<'a>(
    known: impl Iterator<Item = &'a String> + Clone,
    names: &str,
    missing: impl Fn(String) -> Error,
) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for name in names.split(',') {
        let before = out.len();
        out.extend(known.clone().filter(|known| matches(name, known)).cloned());
        if out.len() == before && name != "*" {
            return Err(missing(name.to_string()));
        }
    }
    Ok(out)
}

fn no_such_template(name: String) -> Error {
    let reason = format!("index_template [{name}] missing");
    Problem::new(404, "index_template_missing_exception", reason).into()
}

pub(crate) fn problem(error: Error) -> Problem {
    match error {
        Error::Problem(problem) => *problem,
        error => Problem::bad("illegal_argument_exception", error.to_string()),
    }
}

impl Node {
    /// The templates as they are right now.
    pub async fn templates(&self) -> Result<Arc<Templates>> {
        self.metastore.registry().read(Duration::ZERO).await
    }

    /// Creates an index as asked for, with what the templates for its name
    /// add. If nobody has asked and documents are to be written to it,
    /// `automatic` says so.
    pub async fn create_from(
        &self,
        index: &str,
        request: &Content,
        automatic: bool,
    ) -> Result<Arc<Manifest>> {
        if automatic {
            let templates = self.templates().await?;
            self.check_automatic(&templates, index).await?;
            let template = templates.matching(index, false).map(|(_, template)| template);
            if template.is_some_and(|template| template.data_stream.is_some()) {
                return Err(only_creates());
            }
        }
        let design = self.design(index, request).await?;
        let created = self.create_index_with(design.config, design.aliases).await?;
        let place = format!("index [{}]", created.config.name);
        about_doubles(created.config.mapping.options.get(DYNAMIC_TEMPLATES), &place);
        Ok(created)
    }

    /// Refuses to create an index or a data stream because of documents that
    /// are written to it, if that is not wanted.
    pub(crate) async fn check_automatic(&self, templates: &Templates, name: &str) -> Result<()> {
        let template = templates.matching(name, false).map(|(_, template)| template);
        let allowed = template.and_then(|template| template.allow_auto_create);
        if let (Some(template), Some(false)) = (template, allowed) {
            let patterns = template.index_patterns.join(", ");
            let what = format!("composable template [{patterns}] forbids index auto creation");
            return Err(Error::NotFound(format!("index [{what}]")));
        }
        self.require_creation(name, allowed).await
    }

    /// What creating an index leads to. A name with a date in it is kept for
    /// the names of those that follow.
    pub(crate) async fn design(&self, name: &str, request: &Content) -> Result<Design> {
        let index = date_name(name, now_ms())?;
        let mut design = self.templates().await?.design(&index, request)?;
        if index != name {
            design.config.settings.insert("provided_name".into(), name.into());
        }
        Ok(design)
    }

    /// Refuses a design that no index could be made from.
    pub(crate) fn check_design(&self, design: &Design, scripts: &Arc<StoredScripts>) -> Result<()> {
        let mut config = design.config.clone();
        ruskdb_split::complete(&mut config);
        config.validate()?;
        settings::check_analysis(&config)?;
        ruskdb_split::DocMapper::check(&config)?;
        ruskdb_split::DocMapper::check_analyzers(&config)?;
        self.check_aliases_with(&config, &design.aliases, scripts)
    }

    fn check_template(
        &self,
        all: &Templates,
        name: &str,
        template: &IndexTemplate,
        scripts: &Arc<StoredScripts>,
    ) -> Result<()> {
        let design = all.compose("template-check", template);
        if template.data_stream.is_none()
            && design.as_ref().is_ok_and(|design| !matches!(design.failure_options(), Ok(None)))
        {
            return Err(Error::invalid(format!(
                "index template [{name}] specifies data stream options that can only be used in combination with \
                 a data stream"
            )));
        }
        if template.data_stream.is_none() && design.as_ref().is_ok_and(|design| design.lifecycle.is_some()) {
            return Err(Error::invalid(format!(
                "index template [{name}] specifies lifecycle configuration that can only be used in combination \
                 with a data stream"
            )));
        }
        let checked = design.and_then(|mut design| {
            if let Some(lifecycle) = design.lifecycle()? {
                check(&lifecycle).map_err(Error::invalid)?;
                if thins_out(Some(&lifecycle), design.config.mode()) {
                    return Err(Error::invalid("[downsampling] of time series is not supported yet"));
                }
            }
            if template.data_stream.is_some() {
                prepare(&mut design.config, None)?;
            }
            self.check_design(&design, scripts)
        });
        checked.map_err(|cause| {
            let with = match template.composed_of.is_empty() {
                true => String::new(),
                false => format!(" with component templates [{}]", template.composed_of.join(", ")),
            };
            let reason = format!("composable template [{name}] template after composition{with} is invalid");
            Problem::bad("illegal_argument_exception", reason).because(problem(cause)).into()
        })
    }

    /// Refuses contents that are wrong on their own. The filters of aliases
    /// may be about fields of other parts and have to wait.
    fn check_content(&self, content: &Content) -> Result<()> {
        let mut design = Design::new("template-check");
        design.add(content)?;
        design.aliases.keys().try_for_each(|alias| validate_alias_name(alias))
    }

    /// The same for what goes with component templates. Its mappings may only
    /// be right together with theirs.
    fn check_part(&self, content: &Content) -> Result<()> {
        self.check_content(&Content { mappings: None, ..content.clone() })
    }

    pub async fn put_index_template(&self, name: &str, template: IndexTemplate, create: bool) -> Result<()> {
        if let Some(content) = &template.template {
            self.check_part(content).map_err(|error| match error {
                // The name of the template helps more than what kind of
                // mistake it was.
                Error::InvalidRequest(reason) => invalid_template(name, failed_validation(&[reason])),
                error => error,
            })?;
        }
        let (streams, scripts) =
            tokio::try_join!(self.metastore.streams(Duration::ZERO), self.stored_scripts())?;
        let edit = |all: &mut Templates| {
            let before = all.clone();
            all.put_index(name, template.clone(), create)?;
            self.check_template(all, name, &all.index[name], &scripts)?;
            all.check_orphans(&before, name, &streams)
        };
        self.metastore.registry().update(edit).await?;
        template.index_patterns.iter().for_each(|pattern| about_dots(pattern));
        let doubles = template.template.as_ref().and_then(Content::dynamic_templates);
        about_doubles(doubles, &format!("template [{name}]"));
        Ok(())
    }

    pub async fn put_component_template(
        &self,
        name: &str,
        template: ComponentTemplate,
        create: bool,
    ) -> Result<()> {
        self.check_content(&template.template)?;
        let scripts = self.stored_scripts().await?;
        let edit = |all: &mut Templates| {
            all.put_component(name, template.clone(), create)?;
            // Whoever uses it still has to make sense.
            for (user, template) in
                all.index.iter().filter(|(_, user)| user.composed_of.iter().any(|c| c == name))
            {
                self.check_template(all, user, template, &scripts).map_err(|cause| {
                    let reason = format!(
                        "updating component template [{name}] results in invalid composable template [{user}] \
                         after templates are merged"
                    );
                    Error::from(Problem::bad("illegal_argument_exception", reason).because(problem(cause)))
                })?;
            }
            Ok(())
        };
        self.metastore.registry().update(edit).await?;
        about_doubles(template.template.dynamic_templates(), &format!("template [{name}]"));
        Ok(())
    }

    pub async fn put_legacy_template(
        &self,
        name: &str,
        template: LegacyTemplate,
        create: bool,
    ) -> Result<()> {
        self.check_content(&template.content)?;
        let edit = |all: &mut Templates| all.put_legacy(name, template.clone(), create);
        self.metastore.registry().update(edit).await
    }

    pub async fn delete_index_templates(&self, names: &str) -> Result<()> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let edit = |all: &mut Templates| {
            let doomed = named(all.index.keys(), names, no_such_template)?;
            let before = all.clone();
            all.index.retain(|name, _| !doomed.contains(name));
            let orphans = all.orphans(&before, &streams);
            if orphans.is_empty() {
                return Ok(());
            }
            Err(Error::invalid(format!(
                "unable to remove composable templates [{}] as they are in use by a data streams [{}]",
                doomed.join(", "),
                orphans.join(", ")
            )))
        };
        self.metastore.registry().update(edit).await
    }

    pub async fn delete_component_templates(&self, names: &str) -> Result<()> {
        self.metastore.registry().update(|all: &mut Templates| all.delete_components(names)).await
    }

    pub async fn delete_legacy_templates(&self, names: &str) -> Result<()> {
        let edit = |all: &mut Templates| {
            let doomed = named(all.legacy.keys(), names, no_such_template)?;
            all.legacy.retain(|name, _| !doomed.contains(name));
            Ok(())
        };
        self.metastore.registry().update(edit).await
    }

    /// What `all` would hold with one more index template, checked as if it
    /// were to stay.
    pub async fn with_template(
        &self,
        before: &Templates,
        name: &str,
        template: IndexTemplate,
    ) -> Result<Templates> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let mut all = before.clone();
        if let Some(content) = &template.template {
            self.check_part(content)?;
        }
        all.put_index(name, template, false)?;
        self.check_template(&all, name, &all.index[name], &self.stored_scripts().await?)?;
        all.check_orphans(before, name, &streams)?;
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_patterns() {
        for (a, b, expected) in [
            ("a*", "ab*", true),
            ("a*", "b*", false),
            ("a*", "*b", true),
            ("a*b", "a*c", false),
            ("ab", "ab", true),
            ("ab", "a", false),
            ("*", "", true),
            ("a*c", "abc", true),
            ("a*c", "ac", true),
            ("*x*", "a*b", true),
            ("a*b*c", "a*cd", false),
            ("**", "q", true),
        ] {
            assert_eq!(overlap(a, b), expected, "{a} {b}");
            assert_eq!(overlap(b, a), expected, "{b} {a}");
        }
    }

    /// As in Elasticsearch 9.6.
    #[test]
    fn options_are_put_over_each_other() {
        let store = |of: Value| json!({ "failure_store": of });
        let kept = |time: Value| json!({ "enabled": true, "data_retention": time });
        let all = store(json!({ "enabled": true, "lifecycle": kept(json!("10d")) }));
        let without_time = store(json!({ "lifecycle": null }));
        let undecided = store(json!({ "enabled": null }));
        for (parts, expected) in [
            (vec![&without_time], Some(json!({}))),
            (vec![&Value::Null], None),
            (vec![&all, &Value::Null], None),
            (vec![&all, &store(Value::Null)], Some(json!({}))),
            (vec![&all, &without_time], Some(store(json!({ "enabled": true })))),
            (vec![&all, &undecided], Some(store(json!({ "lifecycle": kept(json!("10d")) })))),
            (vec![&all, &without_time, &undecided], Some(json!({}))),
            (vec![&undecided, &all], Some(all.clone())),
            (
                vec![&all, &store(json!({ "lifecycle": { "enabled": false } }))],
                Some(store(
                    json!({ "enabled": true, "lifecycle": { "enabled": false, "data_retention": "10d" } }),
                )),
            ),
            (
                vec![&all, &store(json!({ "lifecycle": kept(Value::Null) }))],
                Some(store(json!({ "enabled": true, "lifecycle": kept(Value::Null) }))),
            ),
        ] {
            let mut found = None;
            parts.iter().for_each(|part| put_over(&mut found, part));
            assert_eq!(found, expected, "{parts:?}");
        }
    }

    /// Against trying every short name.
    #[test]
    fn overlapping_patterns_share_a_name() {
        let words = |letters: &[char], longest: usize| {
            let mut all = vec![String::new()];
            let mut last = all.clone();
            for _ in 0..longest {
                last = last.iter().flat_map(|w| letters.iter().map(move |c| format!("{w}{c}"))).collect();
                all.extend(last.clone());
            }
            all
        };
        let names = words(&['a', 'b'], 6);
        let patterns = words(&['a', 'b', '*'], 3);
        for a in &patterns {
            for b in &patterns {
                let shared = names.iter().any(|name| matches(a, name) && matches(b, name));
                assert_eq!(overlap(a, b), shared, "[{a}] [{b}]");
            }
        }
    }
}
