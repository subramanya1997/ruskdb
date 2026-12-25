//! Retrievers: a search made of parts, each of which works on the best that
//! the one before it has found.

use std::borrow::Cow;

use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value, json};

use super::parse::{float, int, object, parsing, token, unknown_key, x_content};
use super::{Collapse, Rescore, SearchRequest};
use crate::knn::Knn;

/// Parts one retriever may have. Most take a search of their own.
const MAX_STEPS: usize = 16;
/// Documents one `pinned` retriever may put first.
const MAX_PINNED: usize = 100;
/// How many of the best a part looks at if nothing is said.
const WINDOW: i64 = 10;
const KINDS: [&str; 10] = [
    "standard",
    "knn",
    "rescorer",
    "diversify",
    "pinned",
    "rrf",
    "linear",
    "rule",
    "text_similarity_reranker",
    "random_reranker",
];

/// What finds documents to begin with, and what then happens to the best of
/// them, one thing after the other.
#[derive(Debug, Clone)]
pub struct Retriever {
    /// What a `standard` or `knn` retriever says, as a search.
    pub(crate) base: Box<SearchRequest>,
    /// What a `standard` one is called. The other has it with the rest.
    name: Option<String>,
    pub(crate) steps: Vec<Step>,
}

#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub name: Option<String>,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub(crate) enum Action {
    /// Scores the best once more.
    Rescore(Vec<Rescore>),
    /// Leaves out what is much like something better.
    Diversify(Diversify),
    /// Puts certain documents first.
    Pin(Pin),
}

#[derive(Debug, Clone)]
pub(crate) struct Diversify {
    pub field: String,
    /// From 0, where only being different counts, to 1, where only being near
    /// the vector asked for does.
    lambda: Option<f32>,
    size: i64,
    window: i64,
    vector: Option<Value>,
}

#[derive(Debug, Clone)]
pub(crate) struct Pin {
    pub docs: Vec<Pinned>,
    pub window: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pinned {
    /// In whichever index, if none is given.
    pub index: Option<String>,
    pub id: String,
}

impl Diversify {
    pub fn lambda(&self) -> f32 {
        self.lambda.unwrap_or_default()
    }

    pub fn size(&self) -> usize {
        self.size.max(0) as usize
    }

    pub fn window(&self) -> usize {
        self.window.max(0) as usize
    }

    /// The vector asked for.
    pub fn vector(&self) -> Result<Option<Vec<f32>>> {
        let Some(vector) = &self.vector else { return Ok(None) };
        let numbers = vector.as_array().into_iter().flatten().map(|number| {
            let number = float("query_vector", number)?;
            match number.is_finite() {
                true => Ok(number),
                false => Err(Error::invalid("[diversify] the [query_vector] must have finite numbers only")),
            }
        });
        numbers.collect::<Result<_>>().map(Some)
    }

    fn check(&self, wrong: &mut Vec<Cow<'_, str>>) {
        let mut say = |what: String| wrong.push(format!("[diversify] {what}").into());
        let (size, window) = (self.size, self.window);
        if size < 1 {
            say(format!("MMR result diversification [size] of {size} must be greater than zero"));
        } else if size > window {
            say(format!(
                "MMR result diversification [size] of {size} cannot be greater than the [rank_window_size] of \
                 {window}"
            ));
        }
        if !self.lambda.is_some_and(|lambda| (0.0..=1.0).contains(&lambda)) {
            let given = self.lambda.map_or("null".to_string(), |lambda| format!("{lambda:?}"));
            say(format!(
                "MMR result diversification must have a [lambda] between 0.0 and 1.0. The value provided was \
                 {given}"
            ));
        }
        if self.vector.as_ref().is_some_and(Value::is_string) {
            say("retriever cannot have a [query_vector] that is string encoded".into());
        }
    }
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Rescore(_) => "rescorer",
            Action::Diversify(_) => "diversify",
            Action::Pin(_) => "pinned",
        }
    }

    /// How many of the best it looks at.
    pub fn window(&self) -> usize {
        match self {
            Action::Rescore(passes) => window(passes),
            Action::Diversify(diversify) => diversify.window(),
            Action::Pin(pin) => pin.window,
        }
    }
}

/// How many documents come out of a number of passes.
pub(crate) fn window(passes: &[Rescore]) -> usize {
    passes.iter().map(|pass| pass.window).min().unwrap_or(0)
}

impl Retriever {
    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let Value::Object(clauses) = value else { return Err(unknown_key("retriever", value)) };
        let Some((kind, body)) = clauses.iter().next() else {
            return Err(parsing("retriever malformed, empty clause found"));
        };
        let feature = match kind.as_str() {
            "standard" | "knn" | "rescorer" | "diversify" | "pinned" => None,
            "rrf" => Some(super::RRF),
            "linear" => Some("linear retriever"),
            "rule" => Some("Query Rules"),
            "text_similarity_reranker" => Some("text_similarity_reranker"),
            "random_reranker" => {
                return Err(Error::invalid(format!("the retriever [{kind}] is not supported yet")));
            }
            _ => {
                let cause = format!("unknown field [{kind}]");
                let cause = Problem::bad("named_object_not_found_exception", cause);
                let reason = format!("unknown retriever [{kind}]");
                return Err(Problem::bad("parsing_exception", reason).because(cause).into());
            }
        };
        if let Some(feature) = feature {
            return Err(super::unlicensed(feature));
        }
        let Value::Object(body) = body else {
            let reason = format!("[{kind}] retriever malformed, no [START_OBJECT] after retriever name");
            return Err(parsing(reason));
        };
        let retriever = match kind.as_str() {
            "standard" => standard(body)?,
            "knn" => nearest(body)?,
            "rescorer" => rescorer(body)?,
            "diversify" => diversify(body)?,
            _ => pinned(body)?,
        };
        match clauses.len() {
            1 => Ok(retriever),
            _ => {
                let reason = "malformed retriever, expected [END_OBJECT] but found [FIELD_NAME]";
                Err(parsing(format!("[{kind}] {reason}")))
            }
        }
    }

    /// One within another, whose errors are told as those of an option.
    fn child(value: &Value) -> Result<Self> {
        let kind = value.as_object().and_then(|clauses| clauses.keys().next());
        let kind = kind.map_or("retriever", String::as_str);
        let read = match KINDS.contains(&kind) {
            true => Self::from_json(value),
            false => {
                let reason = format!("unknown field [{kind}]");
                Err(Problem::bad("named_object_not_found_exception", reason).into())
            }
        };
        read.map_err(|error| failed("retriever", kind, error))
    }

    /// How many documents are left at the end, which is the size of a page if
    /// nothing else is asked for. `None` if there may be any number.
    pub(super) fn size(&self) -> Option<usize> {
        self.steps.last().map(|step| step.action.window())
    }

    /// What the part that finds documents is called in a request, and the
    /// name it was given there.
    pub(crate) fn base_kind(&self) -> &'static str {
        if self.base.knn.is_empty() { "standard" } else { "knn" }
    }

    pub(crate) fn base_name(&self) -> Option<&String> {
        self.name.as_ref().or_else(|| self.base.knn.first()?.name.as_ref())
    }

    /// The passes of all parts that score documents once more.
    pub(crate) fn passes(&mut self) -> impl Iterator<Item = &mut Rescore> {
        let passes = self.steps.iter_mut().filter_map(|step| match &mut step.action {
            Action::Rescore(passes) => Some(passes),
            _ => None,
        });
        passes.flatten()
    }

    /// Has only documents found in the first place that match these too.
    fn narrow(&mut self, filters: Vec<Value>) {
        if filters.is_empty() {
            return;
        }
        if let Some(knn) = self.base.knn.first_mut() {
            knn.filter.extend(filters);
            return;
        }
        let mut clauses = json!({ "filter": filters });
        if let Some(query) = self.base.query.take() {
            clauses["must"] = json!([query]);
        }
        self.base.query = Some(json!({ "bool": clauses }));
    }

    /// Adds a part, which works on what this one finds.
    fn then(mut self, name: Option<String>, action: Action) -> Result<Self> {
        for (is_there, option) in [
            (self.base.search_after.is_some(), "search_after"),
            (self.base.terminate_after.is_some(), "terminate_after"),
        ] {
            if is_there {
                let reason = format!("[{option}] cannot be used in children of compound retrievers");
                return Err(Error::invalid(reason));
            }
        }
        if self.steps.len() == MAX_STEPS {
            return Err(Error::invalid(format!("retrievers may be nested [{MAX_STEPS}] deep at most")));
        }
        self.steps.push(Step { name, action });
        Ok(self)
    }

    /// What is wrong with it as a part of `request`.
    pub(super) fn check(&self, request: &SearchRequest, wrong: &mut Vec<Cow<'_, str>>) {
        let besides: Vec<&str> = [
            (request.query.is_some(), "query"),
            (!request.knn.is_empty(), "knn"),
            (request.search_after.is_some(), "search_after"),
            (request.terminate_after.is_some(), "terminate_after"),
            (!request.sort.is_empty() || request.sorts_by_score, "sort"),
            (!request.rescore.is_empty(), "rescore"),
        ]
        .into_iter()
        .filter_map(|(is_there, option)| is_there.then_some(option))
        .collect();
        if !besides.is_empty() {
            wrong.push(format!("cannot specify [retriever] and [{}]", besides.join(", ")).into());
        }
        let mut before = None;
        for step in &self.steps {
            let mut within = None;
            match &step.action {
                Action::Rescore(passes) => {
                    let window = window(passes);
                    if let Some(before) = before.filter(|before| window > *before) {
                        let why = format!(
                            "[rescorer] requires [window_size: {window}] to be smaller than or equal to its sub \
                             retriever's rescorer [window_size: {before}]"
                        );
                        wrong.push(why.into());
                    }
                    within = Some(window);
                }
                Action::Diversify(diversify) => diversify.check(wrong),
                Action::Pin(_) => {}
            }
            before = within;
        }
        let Some(last) = self.steps.last() else { return };
        let (kind, size, window) = (last.action.kind(), request.size, last.action.window());
        let option = match &last.action {
            Action::Rescore(_) => Some("window_size"),
            Action::Pin(_) => Some("rank_window_size"),
            Action::Diversify(_) => None,
        };
        if let Some(option) = option.filter(|_| window < size) {
            let needs = format!("[{option}: {window}] be greater than or equal to [size: {size}]");
            wrong.push(format!("[{kind}] requires {needs}").into());
        }
        if request.scroll.is_some() {
            wrong.push(format!("cannot specify [{kind}] and [scroll]").into());
        }
        let mut groups = request.collapse.iter().chain(&self.base.collapse);
        let has_groups = groups.any(|collapse| !collapse.inner_hits.is_empty());
        for (is_there, option) in
            [(!request.indices_boost.is_empty(), "indices_boost"), (has_groups, "inner_hits")]
        {
            if is_there {
                wrong.push(format!("[{option}] with a [{kind}] retriever is not supported yet").into());
            }
        }
    }
}

impl SearchRequest {
    /// The request with a retriever that only finds documents in the place of
    /// the sections that would do the same.
    pub(crate) fn unwrapped(&self) -> Cow<'_, Self> {
        let Some(retriever) = self.retriever.as_ref().filter(|retriever| retriever.steps.is_empty()) else {
            return Cow::Borrowed(self);
        };
        let base = &retriever.base;
        let query = match &retriever.name {
            None => base.query.clone(),
            Some(name) => {
                let query = base.query.clone().unwrap_or_else(|| json!({ "match_all": {} }));
                Some(json!({ "bool": { "must": [query], "_name": name } }))
            }
        };
        Cow::Owned(Self {
            retriever: None,
            query,
            knn: base.knn.clone(),
            sort: base.sort.clone(),
            sorts_by_score: base.sorts_by_score,
            search_after: base.search_after.clone(),
            terminate_after: base.terminate_after,
            min_score: base.min_score.or(self.min_score),
            collapse: base.collapse.clone().or_else(|| self.collapse.clone()),
            ..self.clone()
        })
    }
}

/// What is wrong with a request, if that is what an error is about.
fn problem(error: Error) -> Result<Problem> {
    match error {
        Error::Problem(problem) => Ok(*problem),
        Error::InvalidRequest(reason) => Ok(Problem::bad("illegal_argument_exception", reason)),
        other => Err(other),
    }
}

/// An error in the value of an option.
fn failed(kind: &str, option: &str, cause: Error) -> Error {
    let reason = format!("[{kind}] failed to parse field [{option}]");
    match problem(cause) {
        Ok(cause) => Problem::bad("x_content_parse_exception", reason).because(cause).into(),
        Err(other) => other,
    }
}

/// The same error the way some retrievers tell it: as one of parsing, with
/// itself as the cause.
fn once_more(error: Error) -> Error {
    match problem(error) {
        Ok(cause) if cause.kind != "parsing_exception" => {
            Problem::bad("parsing_exception", cause.reason.clone()).because(cause).into()
        }
        Ok(problem) => problem.into(),
        Err(other) => other,
    }
}

fn not_built(kind: &str, why: impl Into<String>) -> Error {
    let reason = format!("Failed to build [{kind}] after last required field arrived");
    let cause = Problem::bad("illegal_argument_exception", why);
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

fn unknown(kind: &str, option: &str) -> Error {
    x_content(format!("[{kind}] unknown field [{option}]"))
}

fn wrong_type(kind: &str, option: &str, value: &Value) -> Error {
    x_content(format!("[{kind}] {option} doesn't support values of type: {}", token(value)))
}

/// Refuses a value that is not of one of the types an option may have.
fn check_type(kind: &str, option: &str, value: &Value) -> Result<()> {
    let fits = match option {
        "query" | "collapse" | "retriever" => value.is_object(),
        "filter" | "sort" | "rescore" => value.is_object() || value.is_array(),
        "search_after" | "docs" => value.is_array(),
        "_name" | "type" | "field" => value.is_string(),
        "query_vector" => value.is_array() || value.is_string(),
        "ids" => !value.is_object() && !value.is_null(),
        _ => value.is_number() || value.is_string(),
    };
    if fits { Ok(()) } else { Err(wrong_type(kind, option, value)) }
}

fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        single => vec![single.clone()],
    }
}

/// Elasticsearch takes this option here, and it changes nothing.
fn no_least_score(kind: &str) -> Error {
    Error::invalid(format!("[min_score] of a [{kind}] retriever is not supported yet"))
}

fn standard(body: &Map<String, Value>) -> Result<Retriever> {
    const KIND: &str = "standard";
    const OPTIONS: &[&str] =
        &["query", "filter", "sort", "search_after", "min_score", "terminate_after", "collapse", "_name"];
    let mut base = SearchRequest::default();
    let (mut filters, mut name) = (Vec::new(), None);
    for (option, value) in body {
        if !OPTIONS.contains(&option.as_str()) {
            return Err(unknown(KIND, option));
        }
        check_type(KIND, option, value)?;
        match option.as_str() {
            "filter" => filters = list(value),
            "_name" => name = value.as_str().map(str::to_string),
            "collapse" => base.collapse = Some(Collapse::from_json(value)?),
            _ => base.read(option, value).map_err(|error| match error {
                Error::Problem(problem) if problem.kind == "number_format_exception" => {
                    failed(KIND, option, Error::Problem(problem))
                }
                other => other,
            })?,
        }
    }
    let mut retriever = Retriever { base: Box::new(base), name, steps: Vec::new() };
    retriever.narrow(filters);
    Ok(retriever)
}

fn nearest(body: &Map<String, Value>) -> Result<Retriever> {
    let base = SearchRequest { knn: vec![Knn::retriever(body)?], ..SearchRequest::default() };
    Ok(Retriever { base: Box::new(base), name: None, steps: Vec::new() })
}

/// What retrievers have in common that work on what another one finds.
#[derive(Default)]
struct Common {
    child: Option<Retriever>,
    filters: Vec<Value>,
    name: Option<String>,
}

impl Common {
    /// Takes in an option, if it is one of these.
    fn read(&mut self, kind: &str, option: &str, value: &Value) -> Result<bool> {
        if !["retriever", "filter", "_name", "min_score"].contains(&option) {
            return Ok(false);
        }
        check_type(kind, option, value)?;
        match option {
            "retriever" => {
                let child = Retriever::child(value).map_err(|error| failed(kind, option, error))?;
                self.child = Some(child);
            }
            "filter" => self.filters = list(value),
            "_name" => self.name = value.as_str().map(str::to_string),
            _ => return Err(no_least_score(kind)),
        }
        Ok(true)
    }

    /// Refuses one without an option that it cannot do without.
    fn require(&self, others: &[(&str, bool)]) -> Result<&Retriever> {
        let all = std::iter::once(("retriever", self.child.is_some())).chain(others.iter().copied());
        let missing: Vec<&str> = all.filter(|(_, is_there)| !is_there).map(|(option, _)| option).collect();
        let child = self.child.as_ref().filter(|_| missing.is_empty());
        child.ok_or_else(|| Error::invalid(format!("Required [{}]", missing.join(", "))))
    }

    /// The whole of it, given what it does.
    fn build(self, action: Action) -> Result<Retriever> {
        let mut child = self.child.ok_or_else(|| Error::internal("a retriever that works on nothing"))?;
        child.narrow(self.filters);
        child.then(self.name, action)
    }
}

fn rescorer(body: &Map<String, Value>) -> Result<Retriever> {
    const KIND: &str = "rescorer";
    let (mut common, mut passes) = (Common::default(), None);
    for (option, value) in body {
        if common.read(KIND, option, value).map_err(once_more)? {
            continue;
        }
        if option != "rescore" {
            return Err(once_more(unknown(KIND, option)));
        }
        check_type(KIND, option, value).map_err(once_more)?;
        passes = Some(Rescore::list(value).map_err(|error| once_more(failed(KIND, option, error)))?);
    }
    common.require(&[("rescore", passes.is_some())]).map_err(once_more)?;
    match passes.unwrap_or_default() {
        none if none.is_empty() => Err(once_more(not_built(KIND, "Missing rescore definition"))),
        passes => common.build(Action::Rescore(passes)),
    }
}

fn diversify(body: &Map<String, Value>) -> Result<Retriever> {
    const KIND: &str = "diversify";
    let mut common = Common::default();
    let (mut kind, mut field) = (None, None);
    let (mut lambda, mut size, mut window, mut vector) = (None, None, WINDOW, None);
    for (option, value) in body {
        if common.read(KIND, option, value)? {
            continue;
        }
        match option.as_str() {
            "type" | "field" | "lambda" | "size" | "rank_window_size" | "query_vector" => {
                check_type(KIND, option, value)?;
            }
            "query_vector_builder" => {
                return Err(Error::invalid(format!(
                    "[{option}] of a [{KIND}] retriever is not supported yet"
                )));
            }
            _ => return Err(unknown(KIND, option)),
        }
        let in_option = |error| failed(KIND, option, error);
        match option.as_str() {
            "type" => kind = value.as_str(),
            "field" => field = value.as_str().map(str::to_string),
            "lambda" => lambda = Some(float(option, value).map_err(in_option)?),
            "size" => size = Some(int(option, value).map_err(in_option)?),
            "rank_window_size" => window = int(option, value).map_err(in_option)?,
            _ => vector = Some(value.clone()),
        }
    }
    common.require(&[("type", kind.is_some()), ("field", field.is_some())])?;
    match kind {
        Some("mmr") => common.build(Action::Diversify(Diversify {
            field: field.unwrap_or_default(),
            lambda,
            size: size.unwrap_or(window),
            window,
            vector,
        })),
        other => {
            let other = other.unwrap_or_default();
            Err(not_built(KIND, format!("unknown result diversification type [{other}]")))
        }
    }
}

fn pinned(body: &Map<String, Value>) -> Result<Retriever> {
    const KIND: &str = "pinned";
    let mut common = Common::default();
    let (mut ids, mut docs, mut window) = (Vec::new(), Vec::new(), WINDOW);
    for (option, value) in body {
        if common.read(KIND, option, value).map_err(once_more)? {
            continue;
        }
        if !["ids", "docs", "rank_window_size"].contains(&option.as_str()) {
            return Err(once_more(unknown(KIND, option)));
        }
        check_type(KIND, option, value).map_err(once_more)?;
        let in_option = |error| once_more(failed(KIND, option, error));
        match option.as_str() {
            "ids" => ids = list(value).iter().map(any_index).collect::<Result<_>>().map_err(in_option)?,
            "docs" => {
                docs = list(value).iter().map(specified).collect::<Result<_>>().map_err(in_option)?;
            }
            _ => window = int(option, value).map_err(in_option)?,
        }
    }
    let Ok(window) = usize::try_from(window) else {
        let reason = format!("[{KIND}] [rank_window_size] must not be negative, but was [{window}]");
        return Err(Error::invalid(reason));
    };
    let child = common.require(&[]).map_err(once_more)?;
    let built = |why: &str| once_more(not_built(KIND, why));
    let docs = match (ids.is_empty(), docs.is_empty()) {
        (true, true) => {
            return Err(built("Either 'ids' or 'docs' must be provided and non-empty for pinned retriever"));
        }
        (false, false) => return Err(built("Both 'ids' and 'docs' cannot be specified at the same time")),
        (false, true) => ids,
        (true, false) => docs,
    };
    if docs.len() > MAX_PINNED {
        let given = docs.len();
        return Err(Error::invalid(format!("[{KIND}] Max of {MAX_PINNED} ids exceeded: {given} provided.")));
    }
    if let Some((_, twice)) = docs.iter().enumerate().find(|(at, doc)| docs[..*at].contains(doc)) {
        return Err(Error::invalid(format!("[{KIND}] duplicate id found in list: {}", twice.id)));
    }
    if child.steps.is_empty() && !child.base.knn.is_empty() {
        return Err(Error::invalid("pinned retriever requires retriever with associated query"));
    }
    if child.steps.is_empty() && !child.base.sort.is_empty() {
        return Err(Error::invalid(format!("[{KIND}] retriever only supports sorting by score")));
    }
    common.build(Action::Pin(Pin { docs, window }))
}

/// `"1"`
fn any_index(id: &Value) -> Result<Pinned> {
    match id {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(Pinned { index: None, id: java_text(id) }),
        _ => Err(Error::invalid(format!("Expected text but found {}", token(id)))),
    }
}

/// `{"_index": "a", "_id": "1"}`
fn specified(doc: &Value) -> Result<Pinned> {
    const KIND: &str = "specified_document";
    let (mut index, mut id) = (None, None);
    for (option, value) in object(KIND, doc)? {
        match (option.as_str(), value) {
            ("_index", Value::String(name)) => index = Some(name.clone()),
            ("_id", Value::String(_) | Value::Number(_)) => id = Some(java_text(value)),
            ("_index" | "_id", _) => return Err(wrong_type(KIND, option, value)),
            _ => return Err(unknown(KIND, option)),
        }
    }
    let id = id.ok_or_else(|| Error::invalid("Required [_id]"))?;
    Ok(Pinned { index, id })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: Value) -> Result<SearchRequest> {
        let request = SearchRequest::from_json(&body)?;
        request.validate()?;
        Ok(request)
    }

    fn reason(body: Value) -> String {
        read(body).unwrap_err().to_string()
    }

    fn again(child: &Value, window: usize) -> Value {
        let pass = json!({ "window_size": window, "query": { "rescore_query": { "match_all": {} } } });
        json!({ "rescorer": { "retriever": child, "rescore": pass } })
    }

    #[test]
    fn a_simple_retriever_stands_for_the_sections_of_a_search() {
        let request = read(json!({
            "retriever": { "standard": {
                "query": { "match": { "text": "tea" } }, "filter": { "term": { "sold": true } },
                "min_score": 0.5, "_name": "all"
            } },
            "min_score": 0.1, "size": 3
        }));
        let request = request.unwrap();
        let request = request.unwrapped();
        assert!(request.retriever.is_none());
        assert_eq!((request.min_score, request.size), (Some(0.5), 3));
        let filtered = json!({ "bool": {
            "must": [{ "match": { "text": "tea" } }], "filter": [{ "term": { "sold": true } }]
        } });
        assert_eq!(request.query, Some(json!({ "bool": { "must": [filtered], "_name": "all" } })));

        let nearest = json!({ "knn": { "field": "v", "query_vector": [1, 2], "k": 4 } });
        let request = read(json!({ "retriever": nearest })).unwrap();
        let request = request.unwrapped();
        assert_eq!((request.knn[0].k, request.knn[0].candidates), (Some(4), Some(6)));
        assert!(!request.is_match_all());
    }

    #[test]
    fn filters_reach_what_finds_documents() {
        let mut inner = again(&json!({ "knn": { "field": "v", "query_vector": [1, 2], "k": 4 } }), 20);
        inner["rescorer"]["filter"] = json!([{ "term": { "a": 1 } }]);
        let outer = json!({ "diversify": {
            "retriever": inner, "type": "mmr", "field": "v", "lambda": 0.5, "filter": { "term": { "b": 1 } }
        } });
        let request = read(json!({ "retriever": outer })).unwrap();
        let retriever = request.retriever.as_ref().unwrap();
        let filters = [json!({ "term": { "a": 1 } }), json!({ "term": { "b": 1 } })];
        assert_eq!(retriever.base.knn[0].filter, filters);
        let kinds: Vec<_> = retriever.steps.iter().map(|step| step.action.kind()).collect();
        assert_eq!(kinds, ["rescorer", "diversify"]);
        // There is no simpler way to say it.
        assert!(request.unwrapped().retriever.is_some());
        assert_eq!(request.size, 10);
        let request = read(json!({ "retriever": again(&json!({ "standard": {} }), 3) })).unwrap();
        assert_eq!(request.size, 3);
    }

    #[test]
    fn what_does_not_go_together_is_refused() {
        let all = json!({ "standard": {} });
        let why = reason(json!({ "retriever": all, "query": { "match_all": {} }, "sort": "a" }));
        assert!(why.contains("cannot specify [retriever] and [query, sort]"), "{why}");
        let why = reason(json!({ "retriever": again(&all, 5), "size": 10 }));
        assert!(why.contains("requires [window_size: 5] be greater than or equal to [size: 10]"), "{why}");
        let why = reason(json!({ "retriever": again(&again(&all, 10), 20) }));
        assert!(why.contains("its sub retriever's rescorer [window_size: 10]"), "{why}");
        let after = json!({ "standard": { "terminate_after": 3 } });
        let why = reason(json!({ "retriever": again(&after, 10) }));
        assert!(why.contains("[terminate_after] cannot be used in children"), "{why}");
        let why = reason(json!({ "retriever": { "rrf": { "retrievers": [all] } } }));
        assert!(why.contains("current license is non-compliant"), "{why}");

        // What is wrong within another is told as an option of that.
        let lacking = json!({ "knn": { "field": "v", "query_vector": [1, 2] } });
        let Err(Error::Problem(told)) = read(json!({ "retriever": again(&lacking, 3) })) else { panic!() };
        let told: Vec<_> = std::iter::successors(Some(&*told), |told| told.cause.as_deref()).collect();
        let reasons: Vec<_> = told.iter().map(|told| told.reason.as_str()).collect();
        let outer = "[rescorer] failed to parse field [retriever]";
        assert_eq!(reasons, [outer, outer, "[retriever] failed to parse field [knn]", "Required [k]"]);
        assert_eq!(told[3].kind, "illegal_argument_exception");

        let deep = (0..=MAX_STEPS).fold(all.clone(), |inner, _| again(&inner, 10));
        assert!(read(json!({ "retriever": deep })).is_err());
        let ids: Vec<String> = (0..=MAX_PINNED).map(|n| n.to_string()).collect();
        let why = reason(json!({ "retriever": { "pinned": { "retriever": all, "ids": ids } } }));
        assert!(why.contains("Max of 100 ids"), "{why}");
        for (lambda, size) in [(1.5, 3), (-0.1, 3), (0.5, 0), (0.5, 11)] {
            let body = json!({ "diversify": {
                "retriever": all, "type": "mmr", "field": "v", "lambda": lambda, "size": size
            } });
            assert!(reason(json!({ "retriever": body })).contains("[diversify] MMR"), "{lambda} {size}");
        }
    }
}
