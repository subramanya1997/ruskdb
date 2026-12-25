//! Retrievers: a search made of parts, each of which works on the best that
//! the one before it has found.

use std::borrow::Cow;

use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value, json};

use super::parse::{float, int, object, parsing, token, unknown_key, x_content};
use super::{Collapse, Rescore, SearchRequest};
use crate::fusion::{Merge, Normalizer};
use crate::knn::Knn;

/// Parts that may follow each other. Most take a search of their own.
const MAX_STEPS: usize = 16;
/// Parts there may be in all.
const MAX_PARTS: usize = 64;
/// Documents one `pinned` retriever may put first.
const MAX_PINNED: usize = 100;
/// How many of the best a part looks at if nothing is said.
const WINDOW: i64 = 10;
/// What `rrf` adds to each rank if nothing is said.
const RANK_CONSTANT: u32 = 60;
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
    pub(crate) source: Source,
    /// What the source is called, unless it is a `knn` retriever, which has
    /// it with the rest.
    name: Option<String>,
    pub(crate) steps: Vec<Step>,
}

/// What finds documents.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// What a `standard` or `knn` retriever says, as a search.
    Search(Box<SearchRequest>),
    /// An `rrf` or `linear` one: the lists of several others made into one.
    Fusion(Fusion),
}

#[derive(Debug, Clone)]
pub(crate) struct Fusion {
    pub merge: Merge,
    pub children: Vec<Child>,
    /// How many of the best of each child count, and how many are kept.
    pub window: usize,
    /// The score a document needs once the lists are one.
    pub least: Option<f32>,
}

#[derive(Debug, Clone)]
pub(crate) struct Child {
    pub retriever: Retriever,
    pub weight: f32,
    pub normalizer: Normalizer,
}

impl Fusion {
    pub fn kind(&self) -> &'static str {
        match self.merge {
            Merge::Ranks { .. } => "rrf",
            Merge::Scores => "linear",
        }
    }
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
    /// The name or an alias of the indexes to look in, all if there is none.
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

    /// The option that says so.
    fn window_option(&self) -> &'static str {
        match self {
            Action::Rescore(_) => "window_size",
            Action::Diversify(_) | Action::Pin(_) => "rank_window_size",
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
        match kind.as_str() {
            "standard" | "knn" | "rescorer" | "diversify" | "pinned" | "rrf" | "linear" => {}
            "rule" | "text_similarity_reranker" | "random_reranker" => {
                return Err(Error::invalid(format!("the retriever [{kind}] is not supported yet")));
            }
            _ => {
                let cause = format!("unknown field [{kind}]");
                let cause = Problem::bad("named_object_not_found_exception", cause);
                let reason = format!("unknown retriever [{kind}]");
                return Err(Problem::bad("parsing_exception", reason).because(cause).into());
            }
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
            "pinned" => pinned(body)?,
            _ => fusion(kind, body)?,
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

    /// What the source is called in a request, and the name it was given
    /// there.
    pub(crate) fn source_kind(&self) -> &'static str {
        match &self.source {
            Source::Search(base) if base.knn.is_empty() => "standard",
            Source::Search(_) => "knn",
            Source::Fusion(fusion) => fusion.kind(),
        }
    }

    pub(crate) fn source_name(&self) -> Option<&String> {
        let of_knn = || self.search()?.knn.first()?.name.as_ref();
        self.name.as_ref().or_else(of_knn)
    }

    /// What the whole of it is called.
    pub(crate) fn kind(&self) -> &'static str {
        self.steps.last().map_or(self.source_kind(), |step| step.action.kind())
    }

    /// The source, if it is a search.
    fn search(&self) -> Option<&SearchRequest> {
        match &self.source {
            Source::Search(base) => Some(base),
            Source::Fusion(_) => None,
        }
    }

    /// It and all that are within its source.
    fn all(&self) -> Vec<&Self> {
        let mut all = vec![self];
        let mut at = 0;
        while let Some(next) = all.get(at) {
            if let Source::Fusion(fusion) = &next.source {
                all.extend(fusion.children.iter().map(|child| &child.retriever));
            }
            at += 1;
        }
        all
    }

    /// The searches it begins with, and the passes of all parts that score
    /// documents once more.
    pub(crate) fn searches(&mut self) -> (Vec<&mut SearchRequest>, Vec<&mut Rescore>) {
        let (mut searches, mut passes) = (Vec::new(), Vec::new());
        let mut left = vec![self];
        while let Some(Self { source, steps, .. }) = left.pop() {
            match source {
                Source::Search(base) => searches.push(&mut **base),
                Source::Fusion(fusion) => {
                    left.extend(fusion.children.iter_mut().rev().map(|child| &mut child.retriever));
                }
            }
            for step in steps {
                if let Action::Rescore(some) = &mut step.action {
                    passes.extend(some);
                }
            }
        }
        (searches, passes)
    }

    /// Has only documents found in the first place that match these too.
    fn narrow(&mut self, filters: &[Value]) {
        if filters.is_empty() {
            return;
        }
        let base = match &mut self.source {
            Source::Search(base) => base,
            Source::Fusion(fusion) => {
                fusion.children.iter_mut().for_each(|child| child.retriever.narrow(filters));
                return;
            }
        };
        if let Some(knn) = base.knn.first_mut() {
            knn.filter.extend_from_slice(filters);
            return;
        }
        let mut clauses = json!({ "filter": filters });
        if let Some(query) = base.query.take() {
            clauses["must"] = json!([query]);
        }
        base.query = Some(json!({ "bool": clauses }));
    }

    /// Refuses one that cannot be a part of another.
    fn check_child(&self) -> Result<()> {
        let Some(base) = self.search() else { return Ok(()) };
        for (is_there, option) in [
            (base.search_after.is_some(), "search_after"),
            (base.terminate_after.is_some(), "terminate_after"),
        ] {
            if is_there {
                let reason = format!("[{option}] cannot be used in children of compound retrievers");
                return Err(Error::invalid(reason));
            }
        }
        Ok(())
    }

    /// Adds a part, which works on what this one finds.
    fn then(mut self, name: Option<String>, action: Action) -> Result<Self> {
        self.check_child()?;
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
        let all = self.all();
        all.iter().for_each(|one| one.check_steps(wrong));
        let (window, option) = match (self.steps.last().map(|step| &step.action), &self.source) {
            (Some(last), _) => {
                let limits = !matches!(last, Action::Diversify(_));
                (last.window(), limits.then(|| last.window_option()))
            }
            (None, Source::Fusion(fusion)) => (fusion.window, Some("rank_window_size")),
            (None, Source::Search(_)) => return,
        };
        let (kind, size) = (self.kind(), request.size);
        if let Some(option) = option.filter(|_| window < size) {
            let needs = format!("[{option}: {window}] be greater than or equal to [size: {size}]");
            wrong.push(format!("[{kind}] requires {needs}").into());
        }
        if request.scroll.is_some() {
            wrong.push(format!("cannot specify [{kind}] and [scroll]").into());
        }
        let within = all.iter().filter_map(|one| one.search()?.collapse.as_ref());
        let has_groups = request.collapse.iter().chain(within).any(|groups| !groups.inner_hits.is_empty());
        for (is_there, option) in
            [(!request.indices_boost.is_empty(), "indices_boost"), (has_groups, "inner_hits")]
        {
            if is_there {
                wrong.push(format!("[{option}] with a [{kind}] retriever is not supported yet").into());
            }
        }
    }

    /// What is wrong with the parts that follow the source.
    fn check_steps(&self, wrong: &mut Vec<Cow<'_, str>>) {
        // Windows below one that diversifies may be of any size, as they may
        // in Elasticsearch.
        let any_below = self.steps.iter().rposition(|step| matches!(step.action, Action::Diversify(_)));
        let mut before = match &self.source {
            Source::Search(_) => None,
            Source::Fusion(fusion) => Some((fusion.kind(), "rank_window_size", fusion.window)),
        };
        for (at, Step { action, .. }) in self.steps.iter().enumerate() {
            let (kind, option, window) = (action.kind(), action.window_option(), action.window());
            match action {
                Action::Rescore(_) if any_below.is_none_or(|below| at > below) => {
                    if let Some((child, of_child, before)) = before.filter(|(.., before)| window > *before) {
                        let why = format!(
                            "[{kind}] requires [{option}: {window}] to be smaller than or equal to its sub \
                             retriever's {child} [{of_child}: {before}]"
                        );
                        wrong.push(why.into());
                    }
                }
                Action::Diversify(diversify) => diversify.check(wrong),
                Action::Rescore(_) | Action::Pin(_) => {}
            }
            before = Some((kind, option, window));
        }
    }
}

impl SearchRequest {
    /// The request with a retriever that only finds documents in the place of
    /// the sections that would do the same.
    pub(crate) fn unwrapped(&self) -> Cow<'_, Self> {
        let retriever = self.retriever.as_ref().filter(|retriever| retriever.steps.is_empty());
        let Some((retriever, base)) = retriever.and_then(|retriever| Some((retriever, retriever.search()?)))
        else {
            return Cow::Borrowed(self);
        };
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
    let mut retriever = Retriever { source: Source::Search(Box::new(base)), name, steps: Vec::new() };
    retriever.narrow(&filters);
    Ok(retriever)
}

fn nearest(body: &Map<String, Value>) -> Result<Retriever> {
    let base = SearchRequest { knn: vec![Knn::retriever(body)?], ..SearchRequest::default() };
    Ok(Retriever { source: Source::Search(Box::new(base)), name: None, steps: Vec::new() })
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
        child.narrow(&self.filters);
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
            size: size.unwrap_or(window.min(WINDOW)),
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
    let search = child.search().filter(|_| child.steps.is_empty());
    if search.is_some_and(|search| !search.knn.is_empty()) {
        return Err(Error::invalid("pinned retriever requires retriever with associated query"));
    }
    if search.is_some_and(|search| !search.sort.is_empty()) {
        return Err(Error::invalid(format!("[{KIND}] retriever only supports sorting by score")));
    }
    common.build(Action::Pin(Pin { docs, window }))
}

/// An `rrf` or `linear` retriever.
fn fusion(kind: &str, body: &Map<String, Value>) -> Result<Retriever> {
    let by_rank = kind == "rrf";
    let mut constant = RANK_CONSTANT;
    let (mut children, mut query, mut fields) = (None, None, None);
    let (mut filters, mut name, mut window, mut least) = (Vec::new(), None, WINDOW, None);
    // Those of the children go before this one, wherever it stands.
    let normalizer = match body.get("normalizer").filter(|_| !by_rank) {
        Some(name) => Some(normalizer(kind, name)?),
        None => None,
    };
    for (option, value) in body {
        let in_option = |error| failed(kind, option, error);
        match (option.as_str(), value) {
            ("retrievers", Value::Array(items)) => {
                let read = |item| child_of(kind, normalizer.unwrap_or_default(), item).map_err(in_option);
                children = Some(items.iter().map(read).collect::<Result<Vec<_>>>()?);
            }
            ("query", Value::String(text)) => query = Some(text),
            ("fields", Value::Array(names)) if names.iter().all(Value::is_string) => fields = Some(names),
            ("rank_constant", Value::Number(_) | Value::String(_)) if by_rank => {
                let given = int(option, value).map_err(in_option)?;
                constant = u32::try_from(given).ok().filter(|constant| *constant > 0).ok_or_else(|| {
                    Error::invalid(format!(
                        "[{kind}] [rank_constant] must be at least [1], but was [{given}]"
                    ))
                })?;
            }
            ("rank_window_size", Value::Number(_) | Value::String(_)) => {
                window = int(option, value).map_err(in_option)?;
            }
            ("min_score", Value::Number(_) | Value::String(_)) => {
                least = Some(float(option, value).map_err(in_option)?);
            }
            ("filter", Value::Object(_) | Value::Array(_)) => filters = list(value),
            ("_name", Value::String(text)) => name = Some(text.clone()),
            ("normalizer", _) if !by_rank => {}
            (
                "retrievers" | "query" | "fields" | "rank_window_size" | "min_score" | "filter" | "_name",
                _,
            ) => {
                return Err(wrong_type(kind, option, value));
            }
            ("rank_constant", _) if by_rank => return Err(wrong_type(kind, option, value)),
            _ => return Err(unknown(kind, option)),
        }
    }
    let window = usize::try_from(window).ok().filter(|window| *window > 0).ok_or_else(|| {
        Error::invalid(format!("[{kind}] [rank_window_size] must be at least [1], but was [{window}]"))
    })?;
    let children = match (children, query) {
        (Some(_), Some(_)) => {
            return Err(Error::invalid(format!("[{kind}] takes either [query] or [retrievers], not both")));
        }
        (Some(children), None) if !children.is_empty() => match fields {
            None => children,
            Some(_) => return Err(Error::invalid(format!("[{kind}] takes [fields] only with a [query]"))),
        },
        (_, None) => return Err(Error::invalid(format!("[{kind}] needs [retrievers] or a [query]"))),
        (None, Some(_)) if !by_rank && normalizer.is_none() => {
            return Err(Error::invalid(format!("[{kind}] with a [query] needs a [normalizer]")));
        }
        (None, Some(text)) => vec![Child {
            retriever: in_fields(kind, text, fields)?,
            weight: 1.0,
            normalizer: normalizer.unwrap_or_default(),
        }],
    };
    let merge = if by_rank { Merge::Ranks { constant } } else { Merge::Scores };
    let source = Source::Fusion(Fusion { merge, children, window, least });
    let mut retriever = Retriever { source, name, steps: Vec::new() };
    let parts: usize = retriever.all().iter().map(|one| 1 + one.steps.len()).sum();
    if parts > MAX_PARTS {
        return Err(Error::invalid(format!("a retriever may have [{MAX_PARTS}] parts at most")));
    }
    retriever.narrow(&filters);
    Ok(retriever)
}

/// `{"retriever": {..}, "weight": 2}`, and for `rrf` a retriever by itself.
fn child_of(kind: &str, normalizer_of_all: Normalizer, value: &Value) -> Result<Child> {
    let Value::Object(body) = value else { return Err(wrong_type(kind, "retrievers", value)) };
    let mut child = Child {
        retriever: match body.get("retriever") {
            Some(retriever) => Retriever::child(retriever)?,
            None if kind == "rrf" && !body.contains_key("weight") => Retriever::child(value)?,
            None => return Err(Error::invalid("Required [retriever]")),
        },
        weight: 1.0,
        normalizer: normalizer_of_all,
    };
    child.retriever.check_child()?;
    if !body.contains_key("retriever") {
        return Ok(child);
    }
    for (option, value) in body {
        match (option.as_str(), value) {
            ("retriever", _) => {}
            ("weight", Value::Number(_) | Value::String(_)) => {
                child.weight = float(option, value).map_err(|error| failed(kind, option, error))?;
                if !(child.weight.is_finite() && child.weight >= 0.0) {
                    let given = java_text(value);
                    let reason = format!("[{kind}] [weight] must be a number not below 0, but was [{given}]");
                    return Err(Error::invalid(reason));
                }
            }
            ("weight", _) => return Err(wrong_type(kind, option, value)),
            ("normalizer", _) if kind == "linear" => child.normalizer = normalizer(kind, value)?,
            _ => return Err(unknown(kind, option)),
        }
    }
    Ok(child)
}

fn normalizer(kind: &str, value: &Value) -> Result<Normalizer> {
    let Value::String(name) = value else { return Err(wrong_type(kind, "normalizer", value)) };
    Normalizer::named(name).ok_or_else(|| {
        let known = Normalizer::NAMES.map(|(name, _)| name).join(", ");
        Error::invalid(format!("[{kind}] unknown normalizer [{name}], there are [{known}]"))
    })
}

/// What finds a text in some fields, where the scores of the fields are added
/// up.
fn in_fields(kind: &str, text: &str, fields: Option<&Vec<Value>>) -> Result<Retriever> {
    let mut clause = json!({ "query": text, "type": "most_fields" });
    if let Some(fields) = fields {
        let mut names = fields.iter().filter_map(Value::as_str);
        if kind == "rrf"
            && let Some(name) = names.clone().find(|name| name.contains('^'))
        {
            return Err(Error::invalid(format!("[{kind}] takes no boosts of fields, but there is [{name}]")));
        }
        // A pattern may fit numbers and dates, too.
        if names.any(|name| name.contains('*')) {
            clause["lenient"] = json!(true);
        }
        clause["fields"] = json!(fields);
    }
    let query = Some(json!({ "multi_match": clause }));
    let base = SearchRequest { query, ..SearchRequest::default() };
    Ok(Retriever { source: Source::Search(Box::new(base)), name: None, steps: Vec::new() })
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
    if index.as_ref().is_some_and(|index: &String| index.contains('*')) {
        let reason = "Specified document index cannot contain wildcard expressions";
        return Err(failed(KIND, "_id", not_built(KIND, reason)));
    }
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

    /// What caused what caused the error.
    fn innermost(body: Value) -> String {
        match read(body).unwrap_err() {
            Error::Problem(told) => {
                let all = std::iter::successors(Some(&*told), |told| told.cause.as_deref());
                all.last().map(|told| told.reason.clone()).unwrap_or_default()
            }
            other => other.to_string(),
        }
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
        assert_eq!(retriever.search().unwrap().knn[0].filter, filters);
        let kinds: Vec<_> = retriever.steps.iter().map(|step| step.action.kind()).collect();
        assert_eq!(kinds, ["rescorer", "diversify"]);
        // There is no simpler way to say it.
        assert!(request.unwrapped().retriever.is_some());
        assert_eq!(request.size, 10);
        let request = read(json!({ "retriever": again(&json!({ "standard": {} }), 3) })).unwrap();
        assert_eq!(request.size, 3);
    }

    #[test]
    fn several_lists_become_one() {
        let text = json!({ "standard": { "query": { "match": { "text": "tea" } } } });
        let near = json!({ "knn": { "field": "v", "query_vector": [1, 2], "k": 4 } });
        let fused = |body: Value| {
            let request = read(json!({ "retriever": body, "size": 1 })).unwrap();
            let Source::Fusion(fusion) = &request.retriever.as_ref().unwrap().source else { panic!() };
            fusion.clone()
        };
        let mixed = fused(json!({ "rrf": {
            "retrievers": [text, { "retriever": near, "weight": 2 }], "filter": { "term": { "a": 1 } } } }));
        assert_eq!((mixed.merge, mixed.window), (Merge::Ranks { constant: 60 }, 10));
        assert_eq!(mixed.children.iter().map(|child| child.weight).collect::<Vec<_>>(), [1.0, 2.0]);
        // The filter reaches both.
        let filter = json!({ "term": { "a": 1 } });
        let searches: Vec<_> = mixed.children.iter().map(|child| child.retriever.search().unwrap()).collect();
        assert_eq!(searches[0].query.as_ref().unwrap()["bool"]["filter"], json!([filter]));
        assert_eq!(searches[1].knn[0].filter, [filter]);

        // What a child says itself goes before what is said for all.
        let children = json!([{ "retriever": text, "normalizer": "none" }, { "retriever": near }]);
        let weighed = fused(json!({ "linear": {
            "retrievers": children, "normalizer": "l2_norm", "rank_window_size": 3, "min_score": 0.5 } }));
        assert_eq!((weighed.merge, weighed.window, weighed.least), (Merge::Scores, 3, Some(0.5)));
        let normalizers: Vec<_> = weighed.children.iter().map(|child| child.normalizer).collect();
        assert_eq!(normalizers, [Normalizer::None, Normalizer::L2]);

        // A text sought in fields is one list.
        let in_fields = fused(json!({ "linear": {
            "query": "green tea", "fields": ["a^2", "b*"], "normalizer": "minmax" } }));
        let query = json!({ "multi_match": {
            "query": "green tea", "type": "most_fields", "fields": ["a^2", "b*"], "lenient": true } });
        assert_eq!(in_fields.children[0].retriever.search().unwrap().query, Some(query));

        // It is asked for a page of ten.
        let request =
            read(json!({ "retriever": { "rrf": { "retrievers": [text], "rank_window_size": 50 } } }));
        assert_eq!(request.unwrap().size, 10);

        let (one, two) = (json!([text]), json!([{ "retriever": text }]));
        let mut nested = json!({ "standard": {} });
        (0..40).for_each(|_| nested = json!({ "rrf": { "retrievers": [nested, { "standard": {} }] } }));
        for (body, why) in [
            (json!({ "rrf": {} }), "needs [retrievers] or a [query]"),
            (json!({ "rrf": { "retrievers": [] } }), "needs [retrievers] or a [query]"),
            (json!({ "rrf": { "retrievers": one, "query": "tea" } }), "either [query] or [retrievers]"),
            (json!({ "rrf": { "retrievers": one, "fields": ["a"] } }), "[fields] only with a [query]"),
            (json!({ "rrf": { "query": "tea", "fields": ["a^2"] } }), "no boosts of fields"),
            (json!({ "linear": { "query": "tea" } }), "needs a [normalizer]"),
            (json!({ "rrf": { "retrievers": one, "normalizer": "none" } }), "unknown field [normalizer]"),
            (json!({ "linear": { "retrievers": two, "rank_constant": 1 } }), "unknown field [rank_constant]"),
            (json!({ "linear": { "retrievers": two, "normalizer": "max" } }), "unknown normalizer [max]"),
            (json!({ "linear": { "retrievers": two, "normalizer": 1 } }), "doesn't support values of type"),
            (json!({ "rrf": { "retrievers": one, "rank_constant": 0 } }), "must be at least [1]"),
            (json!({ "rrf": { "retrievers": one, "rank_window_size": 0 } }), "must be at least [1]"),
            (
                json!({ "rrf": { "retrievers": one, "rank_window_size": 9 } }),
                "[rank_window_size: 9] be greater",
            ),
            (json!({ "rrf": { "retrievers": text } }), "retrievers doesn't support values of type"),
            (nested, "may have [64] parts at most"),
        ] {
            let told = innermost(json!({ "retriever": body }));
            assert!(told.contains(why), "{told} is not {why}");
        }
        for (child, why) in [
            (json!({ "retriever": text, "weight": -1 }), "[weight] must be a number not below 0"),
            (json!({ "retriever": text, "weight": "NaN" }), "[weight] must be a number not below 0"),
            (json!({ "retriever": text, "boost": 1 }), "unknown field [boost]"),
            (json!({ "weight": 1 }), "Required [retriever]"),
            (text.clone(), "Required [retriever]"),
            (
                json!({ "retriever": { "standard": { "terminate_after": 3 } } }),
                "[terminate_after] cannot be used",
            ),
        ] {
            let told = innermost(json!({ "retriever": { "linear": { "retrievers": [child] } } }));
            assert!(told.contains(why), "{told} is not {why}");
        }
    }

    #[test]
    fn a_window_is_no_larger_than_the_one_below() {
        let all = json!({ "standard": {} });
        let diverse = |child: &Value, window: usize| {
            json!({ "diversify": {
                "retriever": child, "type": "mmr", "field": "v", "lambda": 0.5, "rank_window_size": window } })
        };
        let pinned = |child: &Value, window: usize| json!({ "pinned": { "retriever": child, "ids": ["1"], "rank_window_size": window } });
        let merged = json!({ "rrf": { "retrievers": [all, all], "rank_window_size": 5 } });
        let wrong = again(&again(&all, 5), 10);
        for (retriever, child) in [
            (wrong.clone(), Some("rescorer [window_size: 5]")),
            (again(&wrong, 5), Some("rescorer [window_size: 5]")),
            (pinned(&wrong, 10), Some("rescorer [window_size: 5]")),
            (again(&pinned(&again(&all, 5), 5), 10), Some("pinned [rank_window_size: 5]")),
            (again(&diverse(&again(&all, 5), 5), 10), Some("diversify [rank_window_size: 5]")),
            (again(&merged, 10), Some("rrf [rank_window_size: 5]")),
            (pinned(&again(&all, 5), 10), None),
            (diverse(&wrong, 10), None),
            (pinned(&diverse(&wrong, 10), 10), None),
            (again(&diverse(&wrong, 10), 10), None),
        ] {
            let told =
                read(json!({ "retriever": retriever, "size": 3 })).err().map(|error| error.to_string());
            let expected = child.map(|child| format!("smaller than or equal to its sub retriever's {child}"));
            match (&told, &expected) {
                (Some(told), Some(expected)) => assert!(told.contains(expected), "{told}"),
                _ => assert_eq!(told, expected, "{retriever}"),
            }
        }
    }

    #[test]
    fn what_does_not_go_together_is_refused() {
        let all = json!({ "standard": {} });
        let why = reason(json!({ "retriever": all, "query": { "match_all": {} }, "sort": "a" }));
        assert!(why.contains("cannot specify [retriever] and [query, sort]"), "{why}");
        let why = reason(json!({ "retriever": again(&all, 5), "size": 10 }));
        assert!(why.contains("requires [window_size: 5] be greater than or equal to [size: 10]"), "{why}");
        let wildcard = json!({ "pinned": { "retriever": all, "docs": [{ "_index": "a*", "_id": "1" }] } });
        let why = innermost(json!({ "retriever": wildcard }));
        assert_eq!(why, "Specified document index cannot contain wildcard expressions");
        let after = json!({ "standard": { "terminate_after": 3 } });
        let why = reason(json!({ "retriever": again(&after, 10) }));
        assert!(why.contains("[terminate_after] cannot be used in children"), "{why}");
        let why = reason(json!({ "retriever": { "rule": { "retriever": all } } }));
        assert!(why.contains("the retriever [rule] is not supported yet"), "{why}");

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
