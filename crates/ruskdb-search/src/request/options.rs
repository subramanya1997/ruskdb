//! What a search may ask for besides a query, a page and an order.

use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
use serde_json::{Map, Value};

use ruskdb_script::Asked;

use super::parse::{flag, float, int, object, parsing, token, unknown_key, x_content};
use super::{SearchRequest, SourceFilter, TrackTotal};

/// A field to return values of: a name, which may have wildcards, and how to
/// write what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldAsked {
    pub name: String,
    pub format: Option<String>,
    /// Whether to return what is not in the mapping as well.
    pub include_unmapped: bool,
}

/// `fields` and `docvalue_fields`: names, or objects with a name.
pub(super) fn fields_asked(key: &str, value: &Value) -> Result<Vec<FieldAsked>> {
    let Value::Array(items) = value else { return Err(unknown_key(key, value)) };
    items
        .iter()
        .map(|item| match item {
            Value::Object(options) => {
                let mut asked = FieldAsked { name: String::new(), format: None, include_unmapped: false };
                for (option, value) in options {
                    match (option.as_str(), value) {
                        ("field", Value::String(name)) => asked.name = name.clone(),
                        ("format", Value::String(format)) => asked.format = Some(format.clone()),
                        ("format", Value::Null) => {}
                        ("include_unmapped", value) => asked.include_unmapped = flag(option, value)?,
                        _ => return Err(x_content(format!("[{key}] unknown field [{option}]"))),
                    }
                }
                match asked.name.is_empty() {
                    true => Err(Error::invalid("Required [field]")),
                    false => Ok(asked),
                }
            }
            Value::Array(_) | Value::Null => Err(unknown_key(key, item)),
            name => Ok(named(&ruskdb_common::java_text(name))),
        })
        .collect()
}

/// A field whose values a script makes for each hit.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptField {
    pub name: String,
    pub script: Asked,
    /// Leave the field out where the script fails.
    pub ignore_failure: bool,
}

/// What stands under `script` where a string will do.
pub(crate) fn script(value: &Value) -> Result<Asked> {
    match value {
        Value::String(_) | Value::Object(_) => Ok(Asked::read(value)?),
        _ => Err(x_content("[script] Expected START_OBJECT but was: END_OBJECT")),
    }
}

/// `script_fields`: by the names they are to have.
pub(super) fn script_fields(fields: &Map<String, Value>) -> Result<Vec<ScriptField>> {
    let read = |(name, spec): (&String, &Value)| {
        let Value::Object(options) = spec else {
            let found = token(spec);
            return Err(parsing(format!("Expected [START_OBJECT] in [{name}] but found [{found}]")));
        };
        let (mut asked, mut ignore_failure) = (None, false);
        for (option, value) in options {
            match option.as_str() {
                "script" => asked = Some(script(value)?),
                "ignore_failure" => ignore_failure = flag(option, value)?,
                _ => return Err(unknown_key(option, value)),
            }
        }
        let script = asked.ok_or_else(|| parsing(format!("Script field [{name}] requires a [script]")))?;
        Ok(ScriptField { name: name.clone(), script, ignore_failure })
    };
    fields.iter().map(read).collect()
}

pub(super) fn named(name: &str) -> FieldAsked {
    FieldAsked { name: name.to_string(), format: None, include_unmapped: false }
}

/// How the score of a second query goes together with the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScoreMode {
    Total,
    Multiply,
    Avg,
    Max,
    Min,
}

/// Scores the best hits again with a query that would be too slow for all.
#[derive(Debug, Clone, PartialEq)]
pub struct Rescore {
    pub window: usize,
    pub by: Rescorer,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rescorer {
    Query {
        query: Value,
        query_weight: f32,
        rescore_weight: f32,
        mode: ScoreMode,
    },
    /// The scores are what a script says.
    Script(Asked),
}

impl Rescore {
    fn from_json(value: &Value) -> Result<Self> {
        let Value::Object(options) = value else { return Err(unknown_key("rescore", value)) };
        let mut window = 10;
        let mut given = None;
        for (option, value) in options {
            match option.as_str() {
                "window_size" => {
                    window = usize::try_from(int(option, value)?)
                        .map_err(|_| Error::invalid("[window_size] must not be negative"))?;
                }
                "query" => given = Some(Rescorer::by_query(value)?),
                "script" => given = Some(Rescorer::by_script(value)?),
                "learning_to_rank" => {
                    return Err(Error::invalid(format!("rescoring by [{option}] is not supported yet")));
                }
                _ => {
                    let reason = format!("unknown field [{option}]");
                    return Err(Problem::bad("named_object_not_found_exception", reason).into());
                }
            }
        }
        Ok(Self { window, by: given.ok_or_else(|| parsing("missing rescore type"))? })
    }

    /// What it looks for once more, unless it asks a script.
    pub fn query(&self) -> Option<&Value> {
        match &self.by {
            Rescorer::Query { query, .. } => Some(query),
            Rescorer::Script(_) => None,
        }
    }

    pub(super) fn list(value: &Value) -> Result<Vec<Self>> {
        /// Passes over the best hits one search may ask for.
        const MAX_PASSES: usize = 16;
        let passes: Vec<Self> = match value {
            Value::Array(items) => items.iter().map(Self::from_json).collect::<Result<_>>()?,
            single => vec![Self::from_json(single)?],
        };
        match passes.len() > MAX_PASSES {
            true => Err(Error::invalid(format!("[rescore] takes at most {MAX_PASSES} passes"))),
            false => Ok(passes),
        }
    }
}

impl Rescorer {
    fn by_script(value: &Value) -> Result<Self> {
        let mut asked = None;
        for (option, value) in object("script", value)? {
            asked = match (option.as_str(), value) {
                ("script", Value::Object(_)) => Some(script(value)?),
                ("script", _) => {
                    let found = token(value);
                    return Err(x_content(format!(
                        "[script] script doesn't support values of type: {found}"
                    )));
                }
                _ => return Err(x_content(format!("[script] unknown field [{option}]"))),
            };
        }
        let asked = asked.ok_or_else(|| Error::invalid("script_score: script must not be null"))?;
        Ok(Self::Script(asked))
    }

    fn by_query(value: &Value) -> Result<Self> {
        let (mut wanted, mut query_weight, mut rescore_weight) = (Value::Null, 1.0, 1.0);
        let mut mode = ScoreMode::Total;
        for (option, value) in object("query", value)? {
            match option.as_str() {
                "rescore_query" => wanted = value.clone(),
                "query_weight" => query_weight = float(option, value)?,
                "rescore_query_weight" => rescore_weight = float(option, value)?,
                "score_mode" => {
                    mode = match value.as_str().map(str::to_ascii_lowercase).as_deref() {
                        Some("total") => ScoreMode::Total,
                        Some("multiply") => ScoreMode::Multiply,
                        Some("avg") => ScoreMode::Avg,
                        Some("max") => ScoreMode::Max,
                        Some("min") => ScoreMode::Min,
                        _ => {
                            let cause = format!("illegal score_mode [{}]", ruskdb_common::java_text(value));
                            return Err(Problem::bad(
                                "x_content_parse_exception",
                                "[query] failed to parse field [score_mode]",
                            )
                            .because(Problem::bad("illegal_argument_exception", cause))
                            .into());
                        }
                    }
                }
                _ => return Err(x_content(format!("[query] unknown field [{option}]"))),
            }
        }
        match wanted {
            Value::Null => Err(Error::invalid("rescore_query cannot be null")),
            query => Ok(Self::Query { query, query_weight, rescore_weight, mode }),
        }
    }
}

/// Some of the documents of a hit's group, or of a part of a hit.
#[derive(Debug, Clone)]
pub struct InnerHits {
    pub name: String,
    pub request: SearchRequest,
}

/// The most hits an `inner_hits` section may ask for, all pages included.
pub(crate) const MAX_INNER_HITS: usize = 100;

impl InnerHits {
    /// `None` for the name leaves naming to whoever asked.
    pub fn from_json(value: &Value) -> Result<(Option<String>, SearchRequest)> {
        let (name, request) = Self::read(value)?;
        request.check_inner_window(name.as_deref(), MAX_INNER_HITS as u64)?;
        Ok((name, request))
    }

    /// Those of nested objects, of which an index may allow more.
    pub fn of_objects(value: &Value) -> Result<(Option<String>, SearchRequest)> {
        let (name, request) = Self::read(value)?;
        let refused = |what: &str| {
            let why = format!("[{what}] in the [inner_hits] of [nested] is not supported yet");
            Problem::bad("illegal_argument_exception", why).into()
        };
        if request.collapse.is_some() {
            return Err(refused("collapse"));
        }
        if request.version || request.seq_no_primary_term {
            return Err(Error::invalid("nested documents are not assigned sequence numbers"));
        }
        Ok((name, request))
    }

    fn read(value: &Value) -> Result<(Option<String>, SearchRequest)> {
        let mut name = None;
        let mut request = SearchRequest { size: 3, track_total: TrackTotal::Exact, ..Default::default() };
        for (option, value) in object("inner_hits", value)? {
            match option.as_str() {
                "name" => match value {
                    Value::String(given) => name = Some(given.clone()),
                    _ => return Err(x_content("[inner_hits] name must be text")),
                },
                // The rest is a search like any other, but for these.
                "from"
                | "size"
                | "sort"
                | "_source"
                | "fields"
                | "docvalue_fields"
                | "stored_fields"
                | "highlight"
                | "explain"
                | "version"
                | "script_fields"
                | "seq_no_primary_term"
                | "track_scores" => {
                    request.read(option, value)?;
                }
                "collapse" => request.collapse = Some(Collapse::nested(value)?),
                // Whoever asks has found out whether it is mapped.
                "ignore_unmapped" if value.is_boolean() => {}
                _ => return Err(x_content(format!("[inner_hits] unknown field [{option}]"))),
            }
        }
        Ok((name, request))
    }
}

impl SearchRequest {
    /// Refuses more hits within a hit than an index allows.
    pub(crate) fn check_inner_window(&self, name: Option<&str>, limit: u64) -> Result<()> {
        let window = self.from.saturating_add(self.size);
        if window as u64 <= limit {
            return Ok(());
        }
        Err(Error::invalid(format!(
            "Inner result window is too large, the inner hit definition's [{}]'s from + size must be less than or \
             equal to: [{limit}] but was [{window}]. This limit can be set by changing the \
             [index.max_inner_result_window] index level setting.",
            name.unwrap_or_default(),
        )))
    }
}

/// One hit for each value of a field: the best.
#[derive(Debug, Clone)]
pub struct Collapse {
    /// Empty if none was given.
    pub field: String,
    pub inner_hits: Vec<InnerHits>,
}

impl Collapse {
    fn nested(value: &Value) -> Result<Self> {
        let collapse = Self::from_json(value)?;
        if !collapse.inner_hits.is_empty() {
            return Err(Error::invalid(
                "cannot use [inner_hits] in the [collapse] of [inner_hits]: only one level is supported",
            ));
        }
        Ok(collapse)
    }

    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let Value::Object(options) = value else { return Err(unknown_key("collapse", value)) };
        let failed = |option: &str, why: Error| -> Error {
            let cause = match why {
                Error::Problem(problem) => *problem,
                other => Problem::bad("illegal_argument_exception", other.to_string()),
            };
            Problem::bad("x_content_parse_exception", format!("[collapse] failed to parse field [{option}]"))
                .because(cause)
                .into()
        };
        let mut collapse = Self { field: String::new(), inner_hits: Vec::new() };
        for (option, value) in options {
            match (option.as_str(), value) {
                ("field", Value::String(name)) => collapse.field = name.clone(),
                ("max_concurrent_group_searches", value) => {
                    // How many run at once is up to the node.
                    if int(option, value)? < 0 {
                        let why = "maxConcurrentGroupRequests` must be positive";
                        return Err(failed(option, Error::invalid(why)));
                    }
                }
                ("inner_hits", value) => {
                    let sections = match value {
                        Value::Array(items) => items.iter().collect(),
                        single => vec![single],
                    };
                    for section in sections {
                        let (name, request) =
                            InnerHits::from_json(section).map_err(|why| failed(option, why))?;
                        let name = name.ok_or_else(|| {
                            let why = "inner_hits must have a [name]; set the [name] field in the inner_hits \
                                       definition";
                            failed(option, Error::invalid(why))
                        })?;
                        if collapse.inner_hits.len() == MAX_INNER_SECTIONS {
                            let why = format!("at most {MAX_INNER_SECTIONS} [inner_hits] are supported");
                            return Err(failed(option, Error::invalid(why)));
                        }
                        // Of several of one name, the last one counts.
                        collapse.inner_hits.retain(|known| known.name != name);
                        collapse.inner_hits.push(InnerHits { name, request });
                    }
                }
                _ => return Err(x_content(format!("[collapse] unknown field [{option}]"))),
            }
        }
        Ok(collapse)
    }
}

/// `inner_hits` sections one `collapse` may have.
const MAX_INNER_SECTIONS: usize = 16;

/// One of `max` parts of the documents, by their id or a number they hold.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    pub field: Option<String>,
    pub id: u32,
    pub max: u32,
}

impl Slice {
    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let failed = |option: &str, why: &str| -> Error {
            Problem::bad("x_content_parse_exception", format!("[slice] failed to parse field [{option}]"))
                .because(Problem::bad("illegal_argument_exception", why))
                .into()
        };
        let Value::Object(options) = value else { return Err(unknown_key("slice", value)) };
        let (mut field, mut id, mut max) = (None, None, None);
        for (option, value) in options {
            match (option.as_str(), value) {
                ("field", Value::String(name)) => field = Some(name.clone()),
                ("id", value) => {
                    let given = u32::try_from(int(option, value)?);
                    id = Some(given.map_err(|_| failed("id", "id must be greater than or equal to 0"))?);
                }
                ("max", value) => {
                    let given = u32::try_from(int(option, value)?).ok().filter(|max| *max > 1);
                    max = Some(given.ok_or_else(|| failed("max", "max must be greater than 1"))?);
                }
                _ => return Err(x_content(format!("[slice] unknown field [{option}]"))),
            }
        }
        let (Some(id), Some(max)) = (id, max) else {
            return Err(Error::invalid("[slice] requires [id] and [max]"));
        };
        match id < max {
            true => Ok(Self { field, id, max }),
            false => Err(failed("max", "max must be greater than id")),
        }
    }
}

/// `[{"index-*": 2.0}]`: what the scores of an index count for.
pub(super) fn indices_boost(value: &Value) -> Result<Vec<(String, f32)>> {
    let Value::Array(items) = value else { return Err(unknown_key("indices_boost", value)) };
    let mut boosts = Vec::new();
    for item in items {
        let Value::Object(boost) = item else {
            return Err(parsing(format!(
                "Expected [START_OBJECT] in [indices_boost] but found [{}]",
                token(item)
            )));
        };
        for (name, boost) in boost {
            match boost.as_f64() {
                Some(factor) => boosts.push((name.clone(), factor as f32)),
                None => {
                    return Err(parsing(format!(
                        "Expected [VALUE_NUMBER] in [indices_boost] but found [{}]",
                        token(boost)
                    )));
                }
            }
        }
    }
    Ok(boosts)
}

/// Which stored fields to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredFields {
    /// These, by names or patterns. The source is left out unless it is one
    /// of them.
    Named { source: bool, names: Vec<String> },
    /// `_none_`: not even the id.
    None,
}

impl StoredFields {
    pub(super) fn of(names: &[String]) -> Result<Self> {
        if names.iter().any(|name| name == "_none_") {
            return match names.len() {
                1 => Ok(Self::None),
                _ => Err(Error::invalid("cannot combine _none_ with other fields")),
            };
        }
        let (source, names): (Vec<_>, Vec<_>) = names.iter().cloned().partition(|name| name == "_source");
        Ok(Self::Named { source: !source.is_empty(), names })
    }
}

/// The search is to see an index as it was: see [`crate::context`].
#[derive(Debug, Clone, PartialEq)]
pub struct PointInTime {
    pub id: String,
    pub keep_alive: Option<Duration>,
}

impl PointInTime {
    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let Value::Object(options) = value else { return Err(unknown_key("pit", value)) };
        let mut pit = Self { id: String::new(), keep_alive: None };
        for (option, value) in options {
            match (option.as_str(), value) {
                ("id", Value::String(id)) => pit.id = id.clone(),
                ("keep_alive", Value::String(time)) => {
                    pit.keep_alive = super::parse::time_value("keep_alive", time)?;
                }
                _ => return Err(x_content(format!("[pit] unknown field [{option}]"))),
            }
        }
        match pit.id.is_empty() {
            true => Err(Error::invalid("Required [id]")),
            false => Ok(pit),
        }
    }
}

/// What `_source` says: all, nothing, or a choice of fields.
pub(super) fn source(value: &Value) -> Result<(bool, Option<SourceFilter>)> {
    match value {
        Value::Bool(include) => Ok((*include, None)),
        Value::Null => Err(unknown_key("_source", value)),
        other => {
            // Where fields are named, a flag may be given as text.
            let mut filter = SourceFilter::from_json(other)?;
            let vectors = other.as_object().and_then(|options| options.get("exclude_vectors"));
            if vectors.is_some() {
                return Err(Error::invalid("[exclude_vectors] is not supported yet"));
            }
            filter.includes.retain(|name| !name.is_empty());
            Ok((true, Some(filter).filter(|f| !f.includes.is_empty() || !f.excludes.is_empty())))
        }
    }
}
