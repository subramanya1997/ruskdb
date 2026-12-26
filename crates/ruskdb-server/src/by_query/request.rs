//! What an operation is to do, read from the URL and the body.

use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_metastore::Expand;
use ruskdb_script::Asked;
use ruskdb_search::request::{self, StoredFields, time_value};
use ruskdb_search::{Params, SearchRequest, TrackTotal};
use serde_json::{Map, Value};

use crate::api::check_pipeline;
use crate::streams::Goal;

/// Documents in a page, unless the request says otherwise.
pub(super) const PAGE: usize = 1000;
/// Slices one operation may be split into.
const MAX_SLICES: u32 = 1024;

/// What to do with the documents that are found.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    Delete,
    /// Write them again as they are, which indexes them by the mapping there
    /// is now.
    Update,
    Copy(Target),
}

/// Where copies go, and how.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Target {
    pub index: String,
    pub require_alias: bool,
    /// Leave alone what is there already.
    pub create: bool,
    /// Copies keep their version, and replace only what has a lower one, or
    /// the same if this says so.
    pub external: Option<bool>,
    pub routing: Routing,
}

impl Target {
    pub fn goal(&self) -> Goal {
        Goal { require_alias: self.require_alias, ..Goal::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Routing {
    Keep,
    Discard,
    Set(String),
}

/// How many copies of the data have to be there before something is written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Copies {
    All,
    AtLeast(u64),
}

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub kind: Kind,
    /// The indexes to look in, as an expression.
    pub indexes: String,
    pub expand: Expand,
    /// What to look for. Its size is that of a page.
    pub search: SearchRequest,
    /// Matches of each index to go no further than.
    pub first: Option<u64>,
    pub options: Options,
    /// Whether an index may be created for the copies.
    pub may_create: bool,
    /// What makes other documents of those that are found.
    pub script: Option<Asked>,
    /// Whether the versions they have are of concern to it.
    pub tells_versions: bool,
    /// The pipeline to run over what is written, in place of the one that
    /// the index has.
    pub pipeline: Option<String>,
}

/// What all operations can be told.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Options {
    pub max_docs: Option<u64>,
    /// Go on although documents have been changed meanwhile.
    pub proceed: bool,
    /// `None` leaves the number to the indexes.
    pub slices: Option<u32>,
    /// Documents per second; infinite if there is no limit.
    pub per_second: f32,
    pub copies: Copies,
    /// For the copies, as it was given.
    pub timeout: String,
    pub wait: bool,
}

/// Options in the URL of every operation.
pub(super) const COMMON: &[&str] = &[
    "max_docs",
    "refresh",
    "requests_per_second",
    "scroll",
    "slices",
    "timeout",
    "wait_for_active_shards",
    "wait_for_completion",
];

fn max_docs(n: i64) -> Result<u64> {
    u64::try_from(n)
        .map_err(|_| Error::invalid(format!("[max_docs] parameter cannot be negative, found [{n}]")))
}

/// Whether to go on after conflicts.
pub(super) fn proceeds(conflicts: &str) -> Result<bool> {
    match conflicts {
        "proceed" => Ok(true),
        "abort" => Ok(false),
        other => {
            let reason = format!("conflicts may only be \"proceed\" or \"abort\" but was [{other}]");
            Err(Error::invalid(reason))
        }
    }
}

fn no_number(text: &str) -> Problem {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\""))
}

/// How many documents may be done per second.
pub(crate) fn per_second(text: &str) -> Result<f32> {
    const REASON: &str =
        "[requests_per_second] must be a float greater than 0. Use -1 to disable throttling.";
    match text.trim().parse::<f32>() {
        Ok(-1.0) => Ok(f32::INFINITY),
        Ok(n) if n > 0.0 => Ok(n),
        Ok(_) => Err(Error::invalid(REASON)),
        Err(_) => Err(Problem::bad("illegal_argument_exception", REASON).because(no_number(text)).into()),
    }
}

fn slices(text: &str) -> Result<Option<u32>> {
    let reason = format!("[slices] must be a positive integer or the string \"auto\", but was [{text}]");
    let slices = match text.parse::<i32>() {
        _ if text == "auto" => return Ok(None),
        Ok(n) if n > 0 => n.unsigned_abs(),
        Ok(_) => return Err(Error::invalid(reason)),
        Err(_) => {
            let problem = Problem::bad("illegal_argument_exception", reason);
            return Err(problem.because(no_number(text)).into());
        }
    };
    match slices > MAX_SLICES {
        true => Err(Error::invalid(format!(
            "The number of slices [{slices}] is too large. It must be less than [{MAX_SLICES}]."
        ))),
        false => Ok(Some(slices)),
    }
}

impl Options {
    /// `in_body` is what the body says about `max_docs`.
    pub(super) fn read(params: &Params, in_body: Option<i64>, proceed: bool) -> Result<Self> {
        params.flag("refresh")?;
        if let Some(text) = params.get("scroll") {
            time_value("scroll", text)?;
        }
        let timeout = params.get("timeout").unwrap_or("1m");
        time_value("timeout", timeout)?;
        let copies = match params.get("wait_for_active_shards") {
            None => Copies::AtLeast(1),
            Some("all") => Copies::All,
            Some(n) => Copies::AtLeast(
                n.parse().map_err(|_| Error::invalid(format!("cannot parse ActiveShardCount[{n}]")))?,
            ),
        };
        let slices = params.get("slices").map_or(Ok(Some(1)), slices)?;
        let in_url = params.int("max_docs")?;
        let max_docs = match (in_body.map(max_docs).transpose()?, in_url.map(max_docs).transpose()?) {
            (Some(one), Some(other)) if one != other => {
                let reason = format!("[max_docs] set to two different values [{one}] and [{other}]");
                return Err(Error::invalid(reason));
            }
            (one, other) => one.or(other),
        };
        if max_docs.is_some_and(|most| most < u64::from(slices.unwrap_or(1))) {
            return Err(Error::invalid("[max_docs] should be >= [slices]"));
        }
        Ok(Self {
            max_docs,
            proceed,
            slices,
            per_second: params.get("requests_per_second").map_or(Ok(f32::INFINITY), per_second)?,
            copies,
            timeout: timeout.to_string(),
            wait: params.flag("wait_for_completion")?.unwrap_or(true),
        })
    }
}

/// The number that a body says is the most.
pub(super) fn max_docs_in(body: &mut Map<String, Value>) -> Result<Option<i64>> {
    match body.remove("max_docs") {
        None => Ok(None),
        Some(Value::Number(n)) if n.is_i64() => Ok(n.as_i64()),
        Some(other) => {
            let text = java_text(&other);
            text.trim().parse().map(Some).map_err(|_| no_number(&text).into())
        }
    }
}

/// The script of an update. Mistakes in it are told in other words than
/// elsewhere.
fn read_script(given: &Value) -> Result<Option<Asked>> {
    let unreadable = |reason: String| Err(Problem::bad("parse_exception", reason).into());
    let members = match given {
        Value::Null => return Ok(None),
        Value::String(_) => return Ok(Some(Asked::read(given)?)),
        Value::Object(members) => members,
        _ => return Err(Error::invalid("Script value should be a String or a Map")),
    };
    for (name, value) in members {
        let (fits, kind) = match name.as_str() {
            "source" | "inline" | "id" | "stored" | "lang" => (value.is_string(), "String"),
            "params" | "options" => (value.is_object(), "Map"),
            _ => return unreadable(format!("Unsupported field [{name}]")),
        };
        if !fits {
            return unreadable(format!("Value must be of type {kind}: [{name}]"));
        }
    }
    let has = |names: [&str; 2]| names.iter().any(|name| members.contains_key(*name));
    match (has(["source", "inline"]), has(["id", "stored"])) {
        (false, false) => unreadable("Expected one of [source] or [id] fields, but found none".into()),
        (false, true) if members.contains_key("lang") => {
            Err(Error::invalid("[lang] cannot be specified for stored scripts"))
        }
        _ => Ok(Some(Asked::read(given)?)),
    }
}

/// What a search comes to that goes through all it finds: the rest of it
/// makes no difference to that, though it has to be right.
pub(super) fn all_found(asked: SearchRequest, wrong: &mut Vec<String>) -> Result<SearchRequest> {
    let scrolled = SearchRequest { scroll: Some(None), slice: None, ..asked.clone() };
    if asked.from > 0 {
        wrong.push("using [from] is not allowed in a scroll context".into());
        wrong.push("from is not supported in this context".into());
    } else if wrong.is_empty() {
        scrolled.validate()?;
    }
    if !matches!(asked.stored_fields, None | Some(StoredFields::Named { source: true, .. })) {
        wrong.push("stored_fields is not supported in this context".into());
    }
    if asked.retriever.is_some() {
        wrong.push("retriever is not supported in this context".into());
    }
    Ok(SearchRequest {
        query: asked.query,
        knn: asked.knn,
        post_filter: asked.post_filter,
        min_score: asked.min_score,
        indices_boost: asked.indices_boost,
        sort: asked.sort,
        slice: asked.slice.map(|mut slice| {
            // The other slices are asked for on their own, when documents may
            // have been moved. Only what they are called stays the same.
            if slice.field.as_deref().is_none_or(|field| field == "_seq_no") {
                slice.field = Some("_id".into());
            }
            slice
        }),
        timeout: asked.timeout,
        routing: asked.routing,
        groups: asked.groups,
        size: asked.size,
        include_source: asked.include_source,
        source_filter: asked.source_filter,
        about: true,
        track_total: TrackTotal::Exact,
        scroll: Some(None),
        ..SearchRequest::default()
    })
}

impl Request {
    /// Whether copies have to be written in the order of their documents:
    /// somebody has chosen one, and the last with an id is the one that stays.
    pub fn is_in_order(&self) -> bool {
        matches!(self.kind, Kind::Copy(_)) && !self.search.sort.is_empty()
    }

    /// `_delete_by_query` or `_update_by_query`.
    pub fn read(
        kind: Kind,
        path: &str,
        indexes: &str,
        expand: Expand,
        params: &Params,
        body: Value,
    ) -> Result<Self> {
        const OWN: &[&str] = &["conflicts", "scroll_size", "search_timeout"];
        let update: &[&str] = if kind == Kind::Update { &["pipeline"] } else { &[] };
        if params.get("size").is_some() {
            return Err(Error::invalid("invalid parameter [size], use [max_docs] instead"));
        }
        params.allow(path, &[Params::INDICES, Params::URI_QUERY, Params::SEARCH, COMMON, OWN, update])?;
        let useless: Vec<&str> =
            Params::URI_QUERY.iter().copied().filter(|name| params.get(name).is_some()).collect();
        if !useless.is_empty() && params.get("q").is_none() {
            return Err(Error::invalid(format!(
                "request [{path}] contains parameters [{}] but missing query string parameter 'q'.",
                useless.join(", ")
            )));
        }
        let (mut max, mut conflicts, mut sized, mut script) = (None, None, false, None);
        let mut search = match body {
            Value::Object(mut body) => {
                max = max_docs_in(&mut body)?;
                conflicts = body.remove("conflicts").map(|given| java_text(&given));
                sized = body.contains_key("size");
                if kind == Kind::Update {
                    script = body.remove("script").as_ref().map(read_script).transpose()?.flatten();
                }
                SearchRequest::from_json(&Value::Object(body))?
            }
            other => SearchRequest::from_json(&other)?,
        };
        let conflicts = params.get("conflicts").or(conflicts.as_deref()).unwrap_or("abort");
        let options = Options::read(params, max, proceeds(conflicts)?)?;
        if let Some(size) = params.int("scroll_size")? {
            search.size = usize::try_from(size).map_err(|_| {
                Error::invalid(format!("[size] parameter cannot be negative, found [{size}]"))
            })?;
        } else if !sized {
            search.size = PAGE;
        }
        // The same names mean other things there.
        let renamed = |name: &str| match name {
            "scroll" | "size" => None,
            "timeout" => params.get("search_timeout"),
            name => params.get(name),
        };
        let names = Params::URI_QUERY.iter().chain(Params::SEARCH);
        let given = names.filter_map(|name| Some((name.to_string(), renamed(name)?.to_string())));
        search.apply(&Params::new(given))?;

        let mut wrong = Vec::new();
        if kind == Kind::Delete && search.query.is_none() {
            wrong.push("query is missing".into());
        }
        // Names of indexes have no colon, unless there is a date in them or
        // `::failures` after them.
        let is_remote = |name: &&str| {
            name.split_once(':').is_some_and(|(_, rest)| !rest.starts_with(':')) && !name.contains('<')
        };
        let elsewhere: Vec<&str> = indexes.split(',').filter(is_remote).collect();
        if !elsewhere.is_empty() {
            wrong.push(format!(
                "Cross-cluster calls are not supported in this context but remote indices were requested: [{}]",
                elsewhere.join(", ")
            ));
        }
        if search.slice.is_some() && options.slices.is_some_and(|slices| slices > 1) {
            wrong.push("can't specify both manual and automatic slicing at the same time".into());
        }
        let (first, tells_versions) = (search.terminate_after, search.version);
        let pipeline = params.get("pipeline").map(str::to_string);
        check_pipeline(pipeline.as_deref(), &mut wrong);
        let mut search = all_found(search, &mut wrong)?;
        request::invalid(&wrong)?;
        if kind == Kind::Delete {
            (search.include_source, search.source_filter) = (false, None);
        }
        let (indexes, may_create) = (indexes.to_string(), false);
        Ok(Self {
            kind,
            indexes,
            expand,
            search,
            first,
            options,
            may_create,
            script,
            tells_versions,
            pipeline,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(kind: Kind, url: &[(&str, &str)], body: Value) -> Result<Request> {
        let params = Params::new(url.iter().map(|(name, value)| (name.to_string(), value.to_string())));
        Request::read(kind, "/a/_x", "a", Expand::DOCUMENTS, &params, body)
    }

    #[test]
    fn options_from_the_url_and_the_body() {
        let all = json!({ "query": { "match_all": {} } });
        let plain = read(Kind::Delete, &[], all.clone()).unwrap();
        assert_eq!((plain.search.size, plain.options.slices, plain.options.max_docs), (1000, Some(1), None));
        assert!(!plain.search.include_source && plain.options.wait && !plain.options.proceed);
        let url = [("scroll_size", "7"), ("slices", "3"), ("max_docs", "5"), ("conflicts", "proceed")];
        let asked = read(Kind::Delete, &url, all.clone()).unwrap();
        assert_eq!((asked.search.size, asked.options.slices, asked.options.max_docs), (7, Some(3), Some(5)));
        assert!(asked.options.proceed);

        let slice = json!({ "slice": { "id": 0, "max": 2 }, "size": 3, "max_docs": "4" });
        let asked = read(Kind::Update, &[], slice).unwrap();
        assert_eq!(asked.search.slice.unwrap().field.as_deref(), Some("_id"));
        let by_place = json!({ "slice": { "field": "_seq_no", "id": 0, "max": 2 } });
        let by_place = read(Kind::Update, &[], by_place).unwrap();
        assert_eq!(by_place.search.slice.unwrap().field.as_deref(), Some("_id"));
        assert_eq!((asked.search.size, asked.options.max_docs), (3, Some(4)));

        let refused =
            |kind, url: &[(&str, &str)], body: &Value| read(kind, url, body.clone()).unwrap_err().to_string();
        for (url, body, why) in [
            (&[][..], &json!({}), "query is missing"),
            (&[("max_docs", "1"), ("slices", "2")], &all, "[max_docs] should be >= [slices]"),
            (&[("slices", "99999999")], &all, "too large"),
            (&[("requests_per_second", "NaN")], &all, "must be a float greater than 0"),
            (&[("size", "1")], &all, "use [max_docs] instead"),
            (&[("df", "a")], &all, "missing query string parameter 'q'"),
            (&[("scroll_size", "0")], &all, "[size] cannot be [0]"),
            (&[("pipeline", "p")], &all, "unrecognized parameter: [pipeline]"),
        ] {
            let found = refused(Kind::Delete, url, body);
            assert!(found.contains(why), "{found}");
        }
        let script = json!({ "script": { "source": "ctx.op = 'noop'" }, "version": true });
        let asked = read(Kind::Update, &[], script).unwrap();
        assert!(asked.script.is_some() && asked.tells_versions);
        for (script, why) in [
            (json!(7), "should be a String or a Map"),
            (json!({}), "Expected one of [source] or [id]"),
            (json!({ "source": "1", "x": 1 }), "Unsupported field [x]"),
            (json!({ "source": 1 }), "must be of type String: [source]"),
            (json!({ "id": "a", "lang": "painless" }), "[lang] cannot be specified"),
        ] {
            let found = refused(Kind::Update, &[], &json!({ "script": script }));
            assert!(found.contains(why), "{found}");
        }
        let wrong = refused(Kind::Update, &[("pipeline", "")], &json!({}));
        assert!(wrong.contains("1: pipeline cannot be an empty string;"), "{wrong}");
        assert_eq!(read(Kind::Update, &[("pipeline", "p")], json!({})).unwrap().pipeline.unwrap(), "p");
    }
}
