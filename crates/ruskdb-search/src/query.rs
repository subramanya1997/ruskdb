//! Elasticsearch query DSL to tantivy queries.

use std::ops::Bound;

use ruskdb_common::{Error, FieldType, Result};
use ruskdb_split::{DocMapper, parse_date_micros};
use serde_json::{Map, Value};
use tantivy::query::{
    AllQuery, BooleanQuery, ConstScoreQuery, EmptyQuery, ExistsQuery, FuzzyTermQuery, Occur, PhraseQuery,
    Query, QueryParser, RangeQuery, TermQuery, TermSetQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::{TextAnalyzer, TokenizerManager};
use tantivy::{DateTime, Term};

/// Builds queries for one index. Cheap to share; build once per mapping.
pub struct QueryBuilder {
    mapper: DocMapper,
    tokenizers: TokenizerManager,
    analyzer: TextAnalyzer,
}

/// How many edits a `match` term may be away from an indexed term.
#[derive(Clone, Copy)]
enum Fuzziness {
    Exact,
    Fixed(u8),
    Auto,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidRequest(msg.into())
}

/// A query clause is an object with exactly one key: `{"match": {...}}`.
fn single_entry<'a>(value: &'a Value, what: &str) -> Result<(&'a str, &'a Value)> {
    match value.as_object() {
        Some(object) if object.len() == 1 => {
            let (key, value) = object.iter().next().expect("length checked");
            Ok((key.as_str(), value))
        }
        _ => Err(bad(format!("[{what}] must be an object with exactly one key, got {value}"))),
    }
}

/// A clause body split into its field, its main value, and any options.
type FieldClause<'a> = (&'a str, &'a Value, Option<&'a Map<String, Value>>);

/// `{"field": "short form"}` or `{"field": {"<key>": value, ...options}}`.
fn field_and_body<'a>(body: &'a Value, clause: &str, key: &str) -> Result<FieldClause<'a>> {
    let (field, value) = single_entry(body, clause)?;
    match value {
        Value::Object(options) => {
            let inner =
                options.get(key).ok_or_else(|| bad(format!("[{clause}] on [{field}] requires [{key}]")))?;
            Ok((field, inner, Some(options)))
        }
        other => Ok((field, other, None)),
    }
}

fn scalar_text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(bad(format!("expected a scalar value, got {other}"))),
    }
}

impl QueryBuilder {
    pub fn new(mapper: DocMapper) -> Self {
        let tokenizers = TokenizerManager::default();
        let analyzer = tokenizers.get("default").expect("tantivy registers a default tokenizer");
        Self { mapper, tokenizers, analyzer }
    }

    pub fn mapper(&self) -> &DocMapper {
        &self.mapper
    }

    pub fn tokenizers(&self) -> &TokenizerManager {
        &self.tokenizers
    }

    fn field(&self, name: &str) -> Result<(Field, FieldType)> {
        self.mapper.field(name).ok_or_else(|| bad(format!("no mapping found for field [{name}]")))
    }

    pub(crate) fn tokens(&self, text: &str) -> Vec<(usize, String)> {
        let mut analyzer = self.analyzer.clone();
        let mut stream = analyzer.token_stream(text);
        let mut out = Vec::new();
        while let Some(token) = stream.next() {
            out.push((token.position, token.text.clone()));
        }
        out
    }

    /// An exact-value term for a field, coerced to the field's type.
    fn term(&self, name: &str, value: &Value) -> Result<Term> {
        let (field, field_type) = self.field(name)?;
        let invalid = || bad(format!("value {value} is not valid for field [{name}]"));
        Ok(match field_type {
            FieldType::Text | FieldType::Keyword => Term::from_field_text(field, &scalar_text(value)?),
            FieldType::Long => {
                let n = value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(invalid)?;
                Term::from_field_i64(field, n)
            }
            FieldType::Double => {
                let n = value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(invalid)?;
                Term::from_field_f64(field, n)
            }
            FieldType::Boolean => {
                let b = value
                    .as_bool()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(invalid)?;
                Term::from_field_bool(field, b)
            }
            FieldType::Date => {
                let micros = parse_date_micros(value).ok_or_else(invalid)?;
                // Full precision: date terms in the inverted index are
                // truncated to seconds, so dates are always matched through
                // range queries on the column instead (see `exact`).
                Term::from_field_date(field, DateTime::from_timestamp_micros(micros))
            }
        })
    }

    /// A query matching documents whose field equals `value` exactly.
    fn exact(&self, name: &str, value: &Value) -> Result<Box<dyn Query>> {
        let term = self.term(name, value)?;
        Ok(match self.field(name)?.1 {
            FieldType::Date => {
                Box::new(RangeQuery::new(Bound::Included(term.clone()), Bound::Included(term)))
            }
            _ => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
        })
    }

    /// How to count the matches of `dsl` most cheaply. Only shapes whose
    /// count is exactly derivable from index statistics get a special plan.
    pub(crate) fn count_plan(&self, dsl: &Value) -> crate::leaf::CountPlan {
        use crate::leaf::{CountPlan, Separate};
        let single_pass = CountPlan::Query { separate: Separate::Never };
        let Ok((kind, body)) = single_entry(dsl, "query") else { return single_pass };
        match kind {
            // A term's document frequency is its count. (Dates are matched
            // through the column, not a term.)
            "term" => {
                let Ok((name, value, _)) = field_and_body(body, "term", "value") else {
                    return single_pass;
                };
                match (self.field(name), self.term(name, value)) {
                    (Ok((_, FieldType::Date)), _) | (Err(_), _) | (_, Err(_)) => single_pass,
                    (Ok(_), Ok(term)) => CountPlan::Term(term),
                }
            }
            "match" => {
                let Ok((name, value, options)) = field_and_body(body, "match", "query") else {
                    return single_pass;
                };
                let conjunction = options
                    .and_then(|o| o.get("operator"))
                    .and_then(Value::as_str)
                    .is_some_and(|op| op.eq_ignore_ascii_case("and"));
                let plain = options.is_none_or(|o| o.get("fuzziness").is_none_or(Value::is_null));
                let tokens = match self.field(name) {
                    Ok((field, FieldType::Text)) => {
                        let tokens = scalar_text(value).map(|t| self.tokens(&t)).unwrap_or_default();
                        if let ([(_, only)], true) = (&tokens[..], plain) {
                            return CountPlan::Term(Term::from_field_text(field, only));
                        }
                        tokens.len()
                    }
                    Ok((_, FieldType::Date)) | Err(_) => 1,
                    Ok(_) => match self.term(name, value) {
                        Ok(term) => return CountPlan::Term(term),
                        Err(_) => 1,
                    },
                };
                // One term is counted for free; a union of terms lets the
                // top hits skip most postings. An intersection does neither.
                let separate = if tokens <= 1 || !conjunction { Separate::Always } else { Separate::Never };
                CountPlan::Query { separate }
            }
            // Unions of terms, like `match` with several words.
            "match_bool_prefix" => CountPlan::Query { separate: Separate::Always },
            "match_phrase" => {
                let slop = field_and_body(body, "match_phrase", "query")
                    .ok()
                    .and_then(|(_, _, options)| options?.get("slop")?.as_u64());
                match slop.unwrap_or(0) {
                    0 => CountPlan::Query { separate: Separate::WhenCapped },
                    _ => single_pass,
                }
            }
            "terms" => {
                let Ok((name, Value::Array(values))) = single_entry(body, "terms") else {
                    return single_pass;
                };
                match self.field(name) {
                    // Dates are matched through the column, and text is
                    // tokenized, so neither has one dictionary term per value.
                    Ok((_, FieldType::Date | FieldType::Text)) | Err(_) => return single_pass,
                    Ok(_) => {}
                }
                let Ok(mut terms) = values.iter().map(|v| self.term(name, v)).collect::<Result<Vec<_>>>()
                else {
                    return single_pass;
                };
                // Frequencies of the same term must not be added twice.
                terms.sort();
                terms.dedup();
                CountPlan::TermSum { field: name.to_string(), terms }
            }
            _ => single_pass,
        }
    }

    pub fn build(&self, dsl: &Value) -> Result<Box<dyn Query>> {
        let (kind, body) = single_entry(dsl, "query")?;
        match kind {
            "match_all" => Ok(Box::new(AllQuery)),
            "match_none" => Ok(Box::new(EmptyQuery)),
            "match" => self.match_query(body, "match", false),
            // Search as you type: the last word matches as a prefix.
            "match_bool_prefix" => self.match_query(body, "match_bool_prefix", true),
            "match_phrase" => self.match_phrase(body),
            "term" => {
                let (field, value, _) = field_and_body(body, "term", "value")?;
                self.exact(field, value)
            }
            "terms" => {
                let (field, values) = single_entry(body, "terms")?;
                let values = values
                    .as_array()
                    .ok_or_else(|| bad(format!("[terms] on [{field}] requires an array")))?;
                if self.field(field)?.1 == FieldType::Date {
                    let each = values.iter().map(|v| self.exact(field, v)).collect::<Result<Vec<_>>>()?;
                    return Ok(Box::new(BooleanQuery::union(each)));
                }
                let terms = values.iter().map(|v| self.term(field, v)).collect::<Result<Vec<_>>>()?;
                Ok(Box::new(TermSetQuery::new(terms)))
            }
            "ids" => {
                let values = body
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("[ids] requires a [values] array"))?;
                let id = self.mapper.id_field();
                let terms = values
                    .iter()
                    .map(|v| scalar_text(v).map(|s| Term::from_field_text(id, &s)))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Box::new(TermSetQuery::new(terms)))
            }
            "range" => self.range(body),
            "exists" => {
                let name = body
                    .get("field")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("[exists] requires a [field] string"))?;
                let (_, field_type) = self.field(name)?;
                if field_type == FieldType::Text {
                    return Err(bad(format!(
                        "[exists] is not supported on text field [{name}]; use a keyword field"
                    )));
                }
                Ok(Box::new(ExistsQuery::new(name.to_string(), false)))
            }
            "bool" => self.bool_query(body),
            "query_string" | "simple_query_string" => self.query_string(body),
            other => Err(bad(format!("unsupported query type [{other}]"))),
        }
    }

    fn match_query(&self, body: &Value, clause: &str, prefix_last: bool) -> Result<Box<dyn Query>> {
        let (name, value, options) = field_and_body(body, clause, "query")?;
        let (field, field_type) = self.field(name)?;
        if field_type != FieldType::Text {
            return self.exact(name, value);
        }
        let conjunction = match options.and_then(|o| o.get("operator")).and_then(Value::as_str) {
            None => false,
            Some(op) if op.eq_ignore_ascii_case("or") => false,
            Some(op) if op.eq_ignore_ascii_case("and") => true,
            Some(op) => return Err(bad(format!("[match] operator must be and/or, got [{op}]"))),
        };
        let occur = if conjunction { Occur::Must } else { Occur::Should };
        let fuzziness = match options.and_then(|o| o.get("fuzziness")) {
            None | Some(Value::Null) => Fuzziness::Exact,
            Some(Value::String(auto)) if auto.eq_ignore_ascii_case("auto") => Fuzziness::Auto,
            Some(other) => match other.as_u64().or_else(|| other.as_str().and_then(|s| s.parse().ok())) {
                Some(edits @ 0..=2) => Fuzziness::Fixed(edits as u8),
                _ => return Err(bad(format!("[match] fuzziness must be 0, 1, 2 or AUTO, got {other}"))),
            },
        };
        let tokens = self.tokens(&scalar_text(value)?);
        let last = tokens.len().saturating_sub(1);
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = tokens
            .into_iter()
            .enumerate()
            .map(|(position, (_, text))| {
                let term = Term::from_field_text(field, &text);
                let edits = match fuzziness {
                    Fuzziness::Exact => 0,
                    Fuzziness::Fixed(edits) => edits,
                    // Elasticsearch's AUTO: short words must match exactly.
                    Fuzziness::Auto => match text.chars().count() {
                        0..=2 => 0,
                        3..=5 => 1,
                        _ => 2,
                    },
                };
                let query: Box<dyn Query> = match (prefix_last && position == last, edits) {
                    (true, _) => Box::new(FuzzyTermQuery::new_prefix(term, edits, true)),
                    (false, 0) => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
                    (false, _) => Box::new(FuzzyTermQuery::new(term, edits, true)),
                };
                (occur, query)
            })
            .collect();
        Ok(match clauses.len() {
            // Text that analyzes to nothing matches nothing, as in Elasticsearch.
            0 => Box::new(EmptyQuery),
            1 => clauses.pop().expect("length checked").1,
            _ => Box::new(BooleanQuery::new(clauses)),
        })
    }

    fn match_phrase(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, value, options) = field_and_body(body, "match_phrase", "query")?;
        let (field, field_type) = self.field(name)?;
        if field_type != FieldType::Text {
            return self.exact(name, value);
        }
        let slop = options.and_then(|o| o.get("slop")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let mut terms: Vec<(usize, Term)> = self
            .tokens(&scalar_text(value)?)
            .into_iter()
            .map(|(position, text)| (position, Term::from_field_text(field, &text)))
            .collect();
        Ok(match terms.len() {
            0 => Box::new(EmptyQuery),
            1 => {
                Box::new(TermQuery::new(terms.pop().expect("length checked").1, IndexRecordOption::WithFreqs))
            }
            _ if slop == 0 => Box::new(crate::phrase::PrunedPhraseQuery::new(terms)),
            _ => Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop)),
        })
    }

    fn range(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, bounds) = single_entry(body, "range")?;
        let bounds = bounds
            .as_object()
            .ok_or_else(|| bad(format!("[range] on [{name}] requires an object of bounds")))?;
        let (_, field_type) = self.field(name)?;
        if field_type == FieldType::Text {
            return Err(bad(format!("[range] is not supported on text field [{name}]")));
        }
        let mut lower = Bound::Unbounded;
        let mut upper = Bound::Unbounded;
        for (key, value) in bounds {
            match key.as_str() {
                "gte" => lower = Bound::Included(self.term(name, value)?),
                "gt" => lower = Bound::Excluded(self.term(name, value)?),
                "lte" => upper = Bound::Included(self.term(name, value)?),
                "lt" => upper = Bound::Excluded(self.term(name, value)?),
                "format" | "time_zone" | "boost" => {}
                other => return Err(bad(format!("[range] does not support [{other}]"))),
            }
        }
        Ok(Box::new(RangeQuery::new(lower, upper)))
    }

    fn bool_query(&self, body: &Value) -> Result<Box<dyn Query>> {
        let body = body.as_object().ok_or_else(|| bad("[bool] must be an object"))?;
        let clauses_of = |key: &str| -> Result<Vec<Box<dyn Query>>> {
            match body.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items.iter().map(|q| self.build(q)).collect(),
                Some(single) => Ok(vec![self.build(single)?]),
            }
        };
        for key in body.keys() {
            if !matches!(
                key.as_str(),
                "must" | "filter" | "should" | "must_not" | "minimum_should_match" | "boost"
            ) {
                return Err(bad(format!("[bool] does not support [{key}]")));
            }
        }
        let must = clauses_of("must")?;
        let filter = clauses_of("filter")?;
        let should = clauses_of("should")?;
        let must_not = clauses_of("must_not")?;

        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        clauses.extend(must.into_iter().map(|q| (Occur::Must, q)));
        // Filters select documents without contributing to the score.
        clauses.extend(
            filter
                .into_iter()
                .map(|q| (Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0)) as Box<dyn Query>)),
        );
        let has_positive = !clauses.is_empty();
        let num_should = should.len();
        clauses.extend(should.into_iter().map(|q| (Occur::Should, q)));
        if !has_positive && num_should == 0 {
            // Only exclusions (or nothing): start from every document.
            clauses.push((Occur::Must, Box::new(AllQuery)));
        }
        clauses.extend(must_not.into_iter().map(|q| (Occur::MustNot, q)));

        let minimum = match body.get("minimum_should_match") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(|| bad("[minimum_should_match] must be a non-negative integer"))?
                    as usize,
            ),
        };
        Ok(match minimum {
            Some(n) if num_should > 0 => Box::new(BooleanQuery::with_minimum_required_clauses(clauses, n)),
            _ => Box::new(BooleanQuery::new(clauses)),
        })
    }

    fn query_string(&self, body: &Value) -> Result<Box<dyn Query>> {
        let text = body
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("[query_string] requires a [query] string"))?;
        let mut names: Vec<&str> = Vec::new();
        if let Some(field) = body.get("default_field").and_then(Value::as_str) {
            names.push(field);
        }
        if let Some(fields) = body.get("fields").and_then(Value::as_array) {
            names.extend(fields.iter().filter_map(Value::as_str));
        }
        let defaults = if names.is_empty() {
            self.mapper.text_fields()
        } else {
            names.iter().map(|n| self.field(n).map(|(f, _)| f)).collect::<Result<Vec<_>>>()?
        };
        let mut parser = QueryParser::new(self.mapper.schema().clone(), defaults, self.tokenizers.clone());
        if body
            .get("default_operator")
            .and_then(Value::as_str)
            .is_some_and(|op| op.eq_ignore_ascii_case("and"))
        {
            parser.set_conjunction_by_default();
        }
        parser.parse_query(text).map_err(|e| bad(format!("failed to parse query_string [{text}]: {e}")))
    }
}

/// The inclusive range of timestamps (microseconds) a query can match on
/// `timestamp_field`, derived from `range` clauses that every hit must
/// satisfy. Used to skip splits without opening them. Conservative: when
/// in doubt it returns an unbounded side.
pub fn time_bounds(dsl: &Value, timestamp_field: &str) -> (Option<i64>, Option<i64>) {
    let Ok((kind, body)) = single_entry(dsl, "query") else {
        return (None, None);
    };
    match kind {
        "range" => {
            let Some(bounds) = body.get(timestamp_field).and_then(Value::as_object) else {
                return (None, None);
            };
            let micros = |key: &str| bounds.get(key).and_then(parse_date_micros);
            // Exclusive bounds are treated as inclusive, which only ever
            // keeps a split that could have been skipped.
            (micros("gte").or(micros("gt")), micros("lte").or(micros("lt")))
        }
        "bool" => {
            let mut bounds: (Option<i64>, Option<i64>) = (None, None);
            for key in ["must", "filter"] {
                let clauses: Vec<&Value> = match body.get(key) {
                    Some(Value::Array(items)) => items.iter().collect(),
                    Some(Value::Null) | None => Vec::new(),
                    Some(single) => vec![single],
                };
                for clause in clauses {
                    let (lo, hi) = time_bounds(clause, timestamp_field);
                    bounds.0 = match (bounds.0, lo) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    bounds.1 = match (bounds.1, hi) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
            bounds
        }
        _ => (None, None),
    }
}
