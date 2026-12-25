//! Reading what a search says about vectors.

use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_vector::Similarity;
use serde_json::{Map, Value};

use super::{Given, Knn, Known};
use crate::query::{Options, illegal, is_not_yet, not_yet, unreadable};
use crate::request::InnerHits;
use crate::request::parse::{token, x_content};

/// The most candidates there may be.
const MAX_CANDIDATES: usize = 10_000;
/// Sections a search may have. Each takes a search of its own.
const MAX_SECTIONS: usize = 100;

/// A document that has the vector to look for.
#[derive(Debug, Clone, PartialEq)]
pub struct Lookup {
    pub index: String,
    pub id: String,
    pub path: String,
    pub routing: Option<String>,
}

const OPTIONS: &[&str] = &[
    "boost",
    "_name",
    "field",
    "filter",
    "k",
    "num_candidates",
    "query_vector",
    "query_vector_builder",
    "rescore_vector",
    "similarity",
    "visit_percentage",
];

/// An error in the value of an option.
fn in_option(of: &str, option: &str, cause: Problem) -> Error {
    let reason = format!("[{of}] failed to parse field [{option}]");
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

fn wrong_kind(of: &str, option: &str, value: &Value) -> Error {
    x_content(format!("[{of}] {option} doesn't support values of type: {}", token(value)))
}

/// An error that comes up once all options are read.
fn not_built(what: &str, why: impl Into<String>) -> Error {
    let reason = format!("Failed to build [{what}] after last required field arrived");
    let cause = Problem::bad("illegal_argument_exception", why);
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

/// The options of an object, which has to be one.
fn options<'a>(
    what: &'a str,
    body: &'a Value,
    known: &[&str],
) -> Result<(Options<'a>, &'a Map<String, Value>)> {
    let Value::Object(map) = body else {
        return Err(x_content(format!("[{what}] Expected START_OBJECT but was: {}", token(body))));
    };
    for (key, value) in map {
        if !known.contains(&key.as_str()) {
            return Err(x_content(format!("[{what}] unknown field [{key}]")));
        }
        if value.is_null() {
            return Err(wrong_kind(what, key, value));
        }
    }
    Ok((Options::of(what, map), map))
}

fn count(options: &Options<'_>, name: &str) -> Result<Option<i64>> {
    Ok(options.whole(name)?.map(i64::from))
}

impl Knn {
    /// The `knn` clause of a query.
    pub(crate) fn clause(body: &Value) -> Result<Self> {
        let (options, _) = options("knn", body, OPTIONS)?;
        let failed = |why: &str| not_built("knn", why);
        let knn = Self::read(&options, &failed)?;
        let given = (options.has("query_vector"), options.has("query_vector_builder"));
        match given {
            (true, true) => {
                Err(failed("only one of [query_vector] and [query_vector_builder] must be provided"))
            }
            (false, false) => Err(failed("either [query_vector] or [query_vector_builder] must be provided")),
            _ => Ok(knn),
        }
    }

    /// The `knn` sections of a search: one, or a list of them.
    pub(crate) fn sections(value: &Value) -> Result<Vec<Self>> {
        let sections = match value {
            Value::Array(sections) => &sections[..],
            section => std::slice::from_ref(section),
        };
        if sections.len() > MAX_SECTIONS {
            return Err(illegal(format!("[knn] must be a list of at most {MAX_SECTIONS} searches")));
        }
        sections.iter().map(Self::section).collect()
    }

    fn section(body: &Value) -> Result<Self> {
        let (options, _) = options("knn", body, &[OPTIONS, &["inner_hits"]].concat())?;
        let mut knn = Self::read(&options, &|why| illegal(why))?;
        knn.inner_hits = options.get("inner_hits").map(read_inner_hits).transpose()?;
        match (options.has("query_vector"), options.has("query_vector_builder")) {
            (true, true) => Err(illegal("cannot provide both [query_vector_builder] and [query_vector]")),
            (false, false) => {
                Err(illegal("either [query_vector_builder] or [query_vector] must be provided"))
            }
            _ => Ok(knn),
        }
    }

    /// A `knn` retriever, which has to say how many documents it wants.
    pub(crate) fn retriever(body: &Map<String, Value>) -> Result<Self> {
        if body.contains_key("min_score") {
            return Err(not_yet("[min_score] of a [knn] retriever"));
        }
        for (option, value) in body {
            if option == "boost" || !OPTIONS.contains(&option.as_str()) {
                return Err(x_content(format!("[knn] unknown field [{option}]")));
            }
            if value.is_null() {
                return Err(wrong_kind("knn", option, value));
            }
        }
        let options = Options::of("knn", body);
        let missing = ["field", "k"].into_iter().filter(|name| !options.has(name)).collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(illegal(format!("Required [{}]", missing.join(", "))));
        }
        let mut knn = Self::read(&options, &|why| illegal(why))?;
        match (options.has("query_vector"), options.has("query_vector_builder")) {
            (true, true) => Err(not_built(
                "knn",
                "only one of [query_vector] and [query_vector_builder] must be provided",
            )),
            (false, false) => {
                Err(not_built("knn", "either [query_vector] or [query_vector_builder] must be provided"))
            }
            _ => knn.settle(0).map(|()| knn),
        }
    }

    /// What has been found already, as a section.
    /// What is known already, if there is nothing left to look for.
    pub(crate) fn known(&self) -> Option<&Known> {
        match &self.vector {
            Given::Known(known) => Some(known),
            _ => None,
        }
    }

    pub(crate) fn of_known(known: Known) -> Self {
        Self {
            field: String::new(),
            vector: Given::Known(Arc::new(known)),
            k: None,
            candidates: None,
            filter: Vec::new(),
            similarity: None,
            oversample: None,
            visit: None,
            boost: 1.0,
            name: None,
            inner_hits: None,
        }
    }

    /// Settles what a section does not say, for a search that returns so
    /// many hits.
    pub(crate) fn settle(&mut self, size: usize) -> Result<()> {
        let k = self.k.unwrap_or(size);
        if k == 0 {
            return Err(illegal("[k] must be greater than 0"));
        }
        // One and a half times as many, rounded up.
        let candidates = self.candidates.unwrap_or((k.saturating_mul(3).div_ceil(2)).min(MAX_CANDIDATES));
        if candidates < k {
            return Err(illegal("[num_candidates] cannot be less than [k]"));
        }
        (self.k, self.candidates) = (Some(k), Some(candidates));
        Ok(())
    }

    fn read(options: &Options<'_>, failed: &dyn Fn(&str) -> Error) -> Result<Self> {
        let vector = options.get("query_vector");
        if let Some(vector) = vector {
            check_vector("knn", vector)?;
        }
        let lookup = options.get("query_vector_builder").map(|builder| read_builder("knn", builder));
        let vector = match (vector, lookup.transpose()?) {
            (None, Some(lookup)) => Given::Lookup(lookup),
            (vector, _) => Given::Vector(vector.cloned().unwrap_or_default()),
        };
        let oversample = options.get("rescore_vector").map(read_rescore).transpose()?;
        let filter = match options.get("filter") {
            None => Vec::new(),
            Some(Value::Array(filters)) => filters.clone(),
            Some(filter @ Value::Object(_)) => vec![filter.clone()],
            Some(other) => return Err(wrong_kind("knn", "filter", other)),
        };
        let field = options.text("field")?.ok_or_else(|| illegal("Required [field]"))?;
        let k = count(options, "k")?;
        if k.is_some_and(|k| k < 1) {
            return Err(failed("[k] must be greater than 0"));
        }
        let candidates = count(options, "num_candidates")?;
        if candidates.is_some_and(|candidates| candidates < k.unwrap_or(0)) {
            return Err(failed("[num_candidates] cannot be less than [k]"));
        }
        if candidates.is_some_and(|candidates| candidates > MAX_CANDIDATES as i64) {
            return Err(failed(&format!("[num_candidates] cannot exceed [{MAX_CANDIDATES}]")));
        }
        let visit = options.float("visit_percentage")?;
        if visit.is_some_and(|share| !(0.0..=100.0).contains(&share)) {
            return Err(failed("[visit_percentage] must be between 0.0 and 100.0"));
        }
        Ok(Self {
            field,
            vector,
            k: k.map(|k| k as usize),
            candidates: candidates.map(|candidates| candidates as usize),
            filter,
            similarity: options.float("similarity")?,
            oversample,
            visit,
            boost: options.boost()?,
            name: options.name()?,
            inner_hits: None,
        })
    }
}

/// Refuses what is not to be understood. It is read once it is known which
/// objects it is about.
fn read_inner_hits(asked: &Value) -> Result<Value> {
    if !asked.is_object() {
        return Err(wrong_kind("knn", "inner_hits", asked));
    }
    match InnerHits::of_objects(asked) {
        Ok(_) => Ok(asked.clone()),
        Err(Error::Problem(cause)) if !is_not_yet(&cause) => Err(in_option("knn", "inner_hits", *cause)),
        Err(error) => Err(error),
    }
}

/// Refuses what cannot be a vector of any kind.
fn check_vector(clause: &str, vector: &Value) -> Result<()> {
    let nested = |item: &Value| {
        let reason = format!("Type [{}] not supported for query vector", token(item));
        in_option(clause, "query_vector", Problem::bad("parsing_exception", reason))
    };
    match vector {
        Value::Number(_) | Value::String(_) => Ok(()),
        Value::Array(items) => {
            match items.iter().find(|item| !matches!(item, Value::Number(_) | Value::String(_))) {
                Some(item) => Err(nested(item)),
                None => Ok(()),
            }
        }
        other => Err(wrong_kind(clause, "query_vector", other)),
    }
}

fn read_builder(clause: &str, builder: &Value) -> Result<Lookup> {
    let fails = |cause: Problem| in_option(clause, "query_vector_builder", cause);
    let mut entries = builder.as_object().into_iter().flatten();
    let (kind, body) = match (entries.next(), entries.next()) {
        (Some((kind, body)), None) => (kind.as_str(), body),
        _ => ("query_vector_builder", &Value::Null),
    };
    match kind {
        "lookup" => read_lookup(body).map_err(|error| match error {
            Error::Problem(cause) => {
                let reason = "[query_vector_builder] failed to parse field [lookup]";
                fails(Problem::bad("x_content_parse_exception", reason).because(*cause))
            }
            other => other,
        }),
        "text_embedding" => Err(not_yet("[query_vector_builder] of the kind [text_embedding]")),
        unknown => {
            let reason = format!("[query_vector_builder] failed to parse field [{unknown}]");
            let cause =
                Problem::bad("named_object_not_found_exception", format!("unknown field [{unknown}]"));
            Err(fails(Problem::bad("x_content_parse_exception", reason).because(cause)))
        }
    }
}

fn read_lookup(body: &Value) -> Result<Lookup> {
    let (options, _) = options("lookup", body, &["index", "id", "path", "routing"])?;
    let required = |name: &str| options.text(name)?.ok_or_else(|| illegal(format!("Required [{name}]")));
    Ok(Lookup {
        index: required("index")?,
        id: required("id")?,
        path: required("path")?,
        routing: options.text("routing")?,
    })
}

/// How many times more candidates to compare; none is not to compare again.
fn read_rescore(body: &Value) -> Result<f32> {
    let fails = |cause: Error| match cause {
        Error::Problem(cause) => in_option("knn", "rescore_vector", *cause),
        other => other,
    };
    let read = || {
        let (options, _) = options("rescore_vector", body, &["oversample"])?;
        let oversample = options.float("oversample")?.ok_or_else(|| illegal("Required [oversample]"))?;
        if oversample != 0.0 && oversample < 1.0 {
            return Err(match not_built("rescore_vector", "[oversample] must be >= 1.0 or 0") {
                Error::Problem(cause) => in_option("rescore_vector", "oversample", *cause),
                other => other,
            });
        }
        Ok(oversample)
    };
    read().map_err(fails)
}

/// A `dense_vector` clause: every document that has a vector, by how similar
/// that is.
pub(crate) struct ExactClause<'a> {
    pub field: String,
    pub vector: Value,
    pub similarity: Option<Similarity>,
    pub options: Options<'a>,
}

impl<'a> ExactClause<'a> {
    pub fn read(body: &'a Value) -> Result<Self> {
        const CLAUSE: &str = "dense_vector";
        let known = [
            "boost",
            "_name",
            "field",
            "query_vector",
            "query_vector_builder",
            "similarity_function",
            "quantized",
        ];
        let (options, _) = options(CLAUSE, body, &known)?;
        let field = options.text("field")?.ok_or_else(|| illegal("Required [field]"))?;
        let similarity =
            match options.text("similarity_function")? {
                None => None,
                Some(name) => Some(Similarity::parse(&name).ok_or_else(|| {
                    not_built(CLAUSE, format!("Unknown [similarity_function] value [{name}]"))
                })?),
            };
        if options.flag("quantized", false)? && similarity.is_some() {
            let why = "[dense_vector] [similarity_function] cannot be used when [quantized] is true";
            return Err(not_built(CLAUSE, why));
        }
        let vector = match (options.get("query_vector"), options.get("query_vector_builder")) {
            (Some(vector), None) => vector,
            (None, Some(builder)) => {
                read_builder(CLAUSE, builder)?;
                return Err(unreadable("[query_vector_builder] stands where nothing can be looked up"));
            }
            _ => {
                let why = "[dense_vector] requires either [query_vector] or [query_vector_builder]";
                return Err(not_built(CLAUSE, why));
            }
        };
        check_vector(CLAUSE, vector)?;
        Ok(Self { field, vector: vector.clone(), similarity, options })
    }
}

/// Whether this is a clause that says where its vector is to come from.
fn looks_up(clause: &str, body: &Value) -> bool {
    matches!(clause, "knn" | "dense_vector")
        && body.get("query_vector_builder").is_some()
        && body.get("query_vector").is_none()
}

/// Whether a query, or the body of a search, takes a vector from a document.
/// That may be one of an index the search is not about.
pub(crate) fn asks_lookup(dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => object.iter().any(|(key, body)| match body {
            // There may be several sections.
            Value::Array(items) => items.iter().any(|item| looks_up(key, item) || asks_lookup(item)),
            body => looks_up(key, body) || asks_lookup(body),
        }),
        Value::Array(items) => items.iter().any(asks_lookup),
        _ => false,
    }
}

type Lookups<'a> = Vec<(&'a mut Map<String, Value>, Lookup)>;

/// The places in a query, or the body of a search, where a vector is to be
/// taken from a document, and which document that is.
pub(crate) fn lookups(dsl: &mut Value) -> Result<Lookups<'_>> {
    let mut found = Vec::new();
    collect(dsl, &mut found)?;
    Ok(found)
}

fn collect<'a>(dsl: &'a mut Value, found: &mut Lookups<'a>) -> Result<()> {
    match dsl {
        Value::Object(object) => object.iter_mut().try_for_each(|(key, body)| match body {
            Value::Array(items) => items.iter_mut().try_for_each(|item| collect_at(key, item, found)),
            body => collect_at(key, body, found),
        }),
        Value::Array(items) => items.iter_mut().try_for_each(|item| collect(item, found)),
        _ => Ok(()),
    }
}

fn collect_at<'a>(key: &str, body: &'a mut Value, found: &mut Lookups<'a>) -> Result<()> {
    if !looks_up(key, body) {
        return collect(body, found);
    }
    if let Value::Object(body) = body {
        let lookup = read_builder(key, &body["query_vector_builder"])?;
        found.push((body, lookup));
    }
    Ok(())
}
