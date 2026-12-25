//! Elasticsearch query DSL to tantivy queries.

use std::ops::Bound;

use ruskdb_analysis::{Expansion, Piece};
use ruskdb_common::{Error, FieldType, Problem, Result};
use ruskdb_split::{DocMapper, ID_FIELD, Scalar, ip_text, parse_date_micros, parse_ip};
use serde_json::{Map, Value};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, EmptyQuery, ExistsQuery,
    FuzzyTermQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, QueryParser, RangeQuery, RegexQuery,
    TermQuery, TermSetQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::{TextAnalyzer, TokenizerManager};
use tantivy::{DateTime, Term};

use crate::limits::{Budget, check_regexp_length, parse_query_string};

/// Builds queries for one index. Cheap to share; build once per mapping.
pub struct QueryBuilder {
    mapper: DocMapper,
    /// For text fields that name no analyzer of their own.
    analyzer: TextAnalyzer,
}

/// How many edits a `match` term may be away from an indexed term.
#[derive(Clone, Copy)]
pub(crate) enum Fuzziness {
    Exact,
    Fixed(u8),
    Auto,
}

impl Fuzziness {
    pub(crate) fn parse(value: Option<&Value>, clause: &str) -> Result<Self> {
        Ok(match value {
            None | Some(Value::Null) => Fuzziness::Exact,
            Some(Value::String(auto)) if auto.eq_ignore_ascii_case("auto") => Fuzziness::Auto,
            Some(other) => match other.as_u64().or_else(|| other.as_str().and_then(|s| s.parse().ok())) {
                Some(edits @ 0..=2) => Fuzziness::Fixed(edits as u8),
                _ => return Err(bad(format!("[{clause}] fuzziness must be 0, 1, 2 or AUTO, got {other}"))),
            },
        })
    }

    /// Edits allowed for one word.
    pub(crate) fn edits(self, word: &str) -> u8 {
        match self {
            Fuzziness::Exact => 0,
            Fuzziness::Fixed(edits) => edits,
            // Elasticsearch's AUTO: short words must match exactly.
            Fuzziness::Auto => match word.chars().count() {
                0..=2 => 0,
                3..=5 => 1,
                _ => 2,
            },
        }
    }
}

/// `minimum_should_match`: a count of words, or a share of them.
#[derive(Clone, Copy)]
enum Minimum {
    Count(usize),
    Percent(usize),
}

impl Minimum {
    fn parse(value: Option<&Value>) -> Result<Option<Self>> {
        let invalid =
            |v: &Value| bad(format!("[minimum_should_match] must be a count or a percentage, got {v}"));
        Ok(match value {
            None | Some(Value::Null) => None,
            Some(v) => Some(match (v.as_u64(), v.as_str()) {
                (Some(n), _) => Minimum::Count(n as usize),
                (_, Some(text)) => match text.strip_suffix('%') {
                    Some(percent) => Minimum::Percent(percent.trim().parse().map_err(|_| invalid(v))?),
                    None => Minimum::Count(text.trim().parse().map_err(|_| invalid(v))?),
                },
                _ => return Err(invalid(v)),
            }),
        })
    }

    fn required(self, clauses: usize) -> usize {
        match self {
            Minimum::Count(n) => n.min(clauses),
            Minimum::Percent(percent) => clauses * percent.min(100) / 100,
        }
    }
}

/// Options `match` and `multi_match` share.
struct MatchOptions {
    conjunction: bool,
    fuzziness: Fuzziness,
    minimum: Option<Minimum>,
}

impl MatchOptions {
    fn parse(options: Option<&Map<String, Value>>, clause: &str) -> Result<Self> {
        let get = |key: &str| options.and_then(|o| o.get(key));
        let conjunction = match get("operator").and_then(Value::as_str) {
            None => false,
            Some(op) if op.eq_ignore_ascii_case("or") => false,
            Some(op) if op.eq_ignore_ascii_case("and") => true,
            Some(op) => return Err(bad(format!("[{clause}] operator must be and/or, got [{op}]"))),
        };
        Ok(Self {
            conjunction,
            fuzziness: Fuzziness::parse(get("fuzziness"), clause)?,
            minimum: Minimum::parse(get("minimum_should_match"))?,
        })
    }
}

/// The `boost` option of a clause, if it has one.
fn boost_of(options: Option<&Map<String, Value>>) -> Result<Option<f32>> {
    match options.and_then(|o| o.get("boost")) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .filter(|boost| *boost >= 0.0)
            .map(|boost| Some(boost as f32))
            .ok_or_else(|| bad(format!("[boost] must be a non-negative number, got {v}"))),
    }
}

fn boosted(query: Box<dyn Query>, boost: Option<f32>) -> Box<dyn Query> {
    match boost {
        Some(boost) if boost != 1.0 => Box::new(BoostQuery::new(query, boost)),
        _ => query,
    }
}

/// Appends `text` to a regular expression as a literal.
fn push_literal(pattern: &mut String, text: &str, case_insensitive: bool) {
    for c in text.chars() {
        let (lower, upper) = (c.to_lowercase().to_string(), c.to_uppercase().to_string());
        if case_insensitive && lower != upper && lower.chars().count() == 1 && upper.chars().count() == 1 {
            pattern.push_str(&format!("[{lower}{upper}]"));
        } else if c.is_ascii_punctuation() {
            pattern.push('\\');
            pattern.push(c);
        } else {
            pattern.push(c);
        }
    }
}

/// `*` is any run of characters, `?` any one, `\` makes the next literal.
fn wildcard_pattern(wildcard: &str, case_insensitive: bool) -> String {
    let mut pattern = String::new();
    let mut chars = wildcard.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '\\' => {
                if let Some(next) = chars.next() {
                    push_literal(&mut pattern, next.encode_utf8(&mut [0; 4]), case_insensitive);
                }
            }
            other => push_literal(&mut pattern, other.encode_utf8(&mut [0; 4]), case_insensitive),
        }
    }
    pattern
}

/// True when `name` matches `pattern`, where `*` stands for any characters.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else { return false };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidRequest(msg.into())
}

/// A query clause is an object with exactly one key: `{"match": {...}}`.
pub(crate) fn single_entry<'a>(value: &'a Value, what: &str) -> Result<(&'a str, &'a Value)> {
    match value.as_object() {
        Some(object) if object.len() == 1 => {
            let (key, value) = object.iter().next().expect("length checked");
            Ok((key.as_str(), value))
        }
        _ => Err(bad(format!("[{what}] must be an object with exactly one key, got {value}"))),
    }
}

/// A clause body split into its field, its main value, and any options.
pub(crate) type FieldClause<'a> = (&'a str, &'a Value, Option<&'a Map<String, Value>>);

/// `{"field": "short form"}` or `{"field": {"<key>": value, ...options}}`.
pub(crate) fn field_and_body<'a>(body: &'a Value, clause: &str, key: &str) -> Result<FieldClause<'a>> {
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

pub(crate) fn scalar_text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(bad(format!("expected a scalar value, got {other}"))),
    }
}

/// The kind of the error for a field that is not mapped. It does not get
/// out: such a field matches nothing.
const UNMAPPED: &str = "unmapped_field";

/// The error for a value that a field of this type cannot have.
fn unfit(name: &str, why: String) -> Error {
    let cause = Problem::bad("illegal_argument_exception", why.clone());
    Problem::bad("query_shard_exception", format!("failed to create query: {why}"))
        .because(cause)
        .with("field", name)
        .into()
}

fn scalar_term(field: Field, scalar: Scalar) -> Term {
    match scalar {
        Scalar::Text(text) => Term::from_field_text(field, &text),
        Scalar::Long(n) => Term::from_field_i64(field, n),
        Scalar::UnsignedLong(n) => Term::from_field_u64(field, n),
        Scalar::Double(n) => Term::from_field_f64(field, n),
        Scalar::Boolean(b) => Term::from_field_bool(field, b),
        Scalar::Date(nanos) => Term::from_field_date(field, DateTime::from_timestamp_nanos(nanos)),
        Scalar::Ip(ip) => Term::from_field_ip_addr(field, ip),
    }
}

/// The first and last address of a network such as `10.0.0.0/8`.
fn network(text: &str) -> Option<(String, String)> {
    let (address, bits) = text.split_once('/')?;
    let (ip, bits) = (parse_ip(address)?, bits.parse::<u32>().ok()?);
    // IPv4 addresses are held inside IPv6.
    let bits = if address.contains(':') { bits } else { bits.checked_add(96)? };
    let host = u128::MAX.checked_shr(bits).unwrap_or(0);
    let ip = u128::from(ip);
    (bits <= 128).then(|| (ip_text((ip & !host).into()), ip_text((ip | host).into())))
}

fn is_network(value: &Value) -> bool {
    value.as_str().is_some_and(|text| text.contains('/') && network(text).is_some())
}

impl QueryBuilder {
    pub fn new(mapper: DocMapper) -> Self {
        let analyzer = mapper.tokenizers().get("default").expect("tantivy registers a default tokenizer");
        Self { mapper, analyzer }
    }

    pub fn mapper(&self) -> &DocMapper {
        &self.mapper
    }

    /// Tantivy's tokenizers plus this index's analyzers.
    pub fn tokenizers(&self) -> &TokenizerManager {
        self.mapper.tokenizers()
    }

    fn field(&self, name: &str) -> Result<(Field, FieldType)> {
        self.mapper
            .field(name)
            .ok_or_else(|| Problem::bad(UNMAPPED, format!("no mapping found for field [{name}]")).into())
    }

    /// Each token of a value of field `name`, as it was indexed, with the
    /// byte range it came from.
    pub(crate) fn token_spans(&self, name: &str, text: &str) -> Vec<(usize, usize, String)> {
        if let Some(analyzer) = self.mapper.index_analyzer(name) {
            return analyzer.words(text).into_iter().map(|t| (t.start, t.end, t.text)).collect();
        }
        let mut analyzer = self.analyzer.clone();
        let mut stream = analyzer.token_stream(text);
        let mut out = Vec::new();
        while let Some(token) = stream.next() {
            out.push((token.offset_from, token.offset_to, token.text.clone()));
        }
        out
    }

    /// The fields a `fields` list names, with their boosts. `name^2` sets a
    /// boost and `*` matches any characters; with no list, every text field.
    /// Names that are not mapped are ignored, as in Elasticsearch.
    pub(crate) fn expand_fields(&self, spec: Option<&Value>) -> Result<Vec<(String, f32)>> {
        let all_text = || {
            let top_level_text = self.mapper.fields().filter(|(_, t, sub)| *t == FieldType::Text && !sub);
            top_level_text.map(|(n, ..)| (n.to_string(), 1.0))
        };
        let items = match spec {
            None | Some(Value::Null) => return Ok(all_text().collect()),
            Some(Value::Array(items)) => items.clone(),
            Some(single @ Value::String(_)) => vec![single.clone()],
            Some(other) => return Err(bad(format!("[fields] must be a list of field names, got {other}"))),
        };
        let mut out: Vec<(String, f32)> = Vec::new();
        for item in &items {
            let text =
                item.as_str().ok_or_else(|| bad(format!("[fields] entries must be strings, got {item}")))?;
            let (pattern, boost) = match text.rsplit_once('^') {
                Some((name, boost)) => {
                    (name, boost.parse::<f32>().map_err(|_| bad(format!("invalid boost in field [{text}]")))?)
                }
                None => (text, 1.0),
            };
            let before = out.len();
            if pattern.contains('*') {
                let matching = self.mapper.fields().filter(|(n, ..)| glob_matches(pattern, n));
                out.extend(matching.map(|(n, ..)| (n.to_string(), boost)));
            } else if self.mapper.field(pattern).is_some() {
                out.push((pattern.to_string(), boost));
            }
            // A field named twice keeps its first boost.
            let (seen, added) = out.split_at(before);
            let keep: Vec<(String, f32)> =
                added.iter().filter(|(n, _)| !seen.iter().any(|(s, _)| s == n)).cloned().collect();
            out.truncate(before);
            out.extend(keep);
        }
        Ok(out)
    }

    /// The words of a query on field `name`, with their positions.
    pub(crate) fn tokens(&self, name: &str, text: &str) -> Vec<(usize, String)> {
        if let Some(analyzer) = self.mapper.search_analyzer(name) {
            return analyzer.words(text).into_iter().map(|t| (t.position, t.text)).collect();
        }
        let mut analyzer = self.analyzer.clone();
        let mut stream = analyzer.token_stream(text);
        let mut out = Vec::new();
        while let Some(token) = stream.next() {
            out.push((token.position, token.text.clone()));
        }
        out
    }

    /// The words of a query on field `name`, with the alternatives the
    /// field's synonyms allow.
    pub(crate) fn pieces(&self, name: &str, text: &str) -> Vec<Piece> {
        match self.mapper.search_analyzer(name) {
            Some(analyzer) => analyzer.analyze_query(text),
            None => {
                let tokens = self.tokens(name, text).into_iter();
                tokens.map(|(position, text)| Piece::Word { position, text }).collect()
            }
        }
    }

    /// A keyword value as it is indexed.
    fn keyword(&self, name: &str, text: String) -> String {
        match self.mapper.normalizer(name) {
            Some(normalizer) => normalizer.normalize(&text),
            None => text,
        }
    }

    /// What to look for to find `value`. `None` if no document can have it.
    fn term(&self, name: &str, value: &Value) -> Result<Option<Term>> {
        let (field, field_type) = self.field(name)?;
        match field_type {
            FieldType::Text => return Ok(Some(Term::from_field_text(field, &scalar_text(value)?))),
            FieldType::Keyword => {
                return Ok(Some(Term::from_field_text(field, &self.keyword(name, scalar_text(value)?))));
            }
            _ => {}
        }
        let mapped = self.mapper.mapped(name).expect("others than keywords are mapped");
        let wanted = mapped.wanted(value).map_err(|why| unfit(name, why))?;
        Ok(wanted.map(|scalar| scalar_term(field, scalar)))
    }

    /// A query matching documents whose field equals `value` exactly.
    fn exact(&self, name: &str, value: &Value) -> Result<Box<dyn Query>> {
        if let (Some((_, FieldType::Ip)), Some(text)) = (self.mapper.field(name), value.as_str())
            && let Some((first, last)) = network(text)
        {
            return self.between(name, Bound::Included(&first.into()), Bound::Included(&last.into()));
        }
        Ok(match self.term(name, value)? {
            None => Box::new(EmptyQuery),
            Some(term) if self.in_dictionary(name)? => {
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
            }
            Some(term) => Box::new(RangeQuery::new(Bound::Included(term.clone()), Bound::Included(term))),
        })
    }

    /// Whether the values of a field can be looked up. If not, they are found
    /// by going through the column, or not at all, which is an error.
    fn in_dictionary(&self, name: &str) -> Result<bool> {
        let Some(mapped) = self.mapper.mapped(name) else { return Ok(true) };
        if !mapped.indexed && !mapped.fast {
            return Err(Problem::bad(
                "query_shard_exception",
                format!(
                    "failed to create query: Cannot search on field [{name}] since it is not indexed nor has doc \
                     values."
                ),
            )
            .into());
        }
        // Terms of dates are cut to seconds, so only their column will do.
        Ok(mapped.indexed && mapped.field_type != FieldType::Date)
    }

    /// Values from `lower` to `upper`.
    fn between(&self, name: &str, lower: Bound<&Value>, upper: Bound<&Value>) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.field(name)?;
        self.in_dictionary(name)?;
        let bound = |bound: Bound<&Value>, is_upper: bool| -> Result<Option<Bound<Term>>> {
            let (value, inclusive) = match bound {
                Bound::Unbounded => return Ok(Some(Bound::Unbounded)),
                Bound::Included(value) => (value, true),
                Bound::Excluded(value) => (value, false),
            };
            if value.is_null() {
                return Ok(Some(Bound::Unbounded));
            }
            let term = match (field_type, self.mapper.mapped(name)) {
                (FieldType::Text, _) => {
                    Some(Term::from_field_text(field, &scalar_text(value)?.to_lowercase()))
                }
                (FieldType::Long | FieldType::UnsignedLong, Some(mapped)) => {
                    let whole = mapped.whole_bound(value, inclusive, is_upper);
                    let whole = whole.map_err(|why| unfit(name, why))?;
                    return Ok(whole.map(|scalar| Bound::Included(scalar_term(field, scalar))));
                }
                _ => self.term(name, value)?,
            };
            Ok(term.map(|term| if inclusive { Bound::Included(term) } else { Bound::Excluded(term) }))
        };
        Ok(match (bound(lower, false)?, bound(upper, true)?) {
            (Some(Bound::Unbounded), Some(Bound::Unbounded)) => self.exists(name)?,
            (Some(lower), Some(upper)) => Box::new(RangeQuery::new(lower, upper)),
            _ => Box::new(EmptyQuery),
        })
    }

    /// Documents with any value in a field, or in any field of an object.
    fn exists(&self, name: &str) -> Result<Box<dyn Query>> {
        if name == ID_FIELD {
            return Ok(Box::new(AllQuery));
        }
        let mut each: Vec<Box<dyn Query>> = Vec::new();
        if self.mapper.mapped(name).is_none() && self.mapper.field(name).is_some() {
            each.push(Box::new(ExistsQuery::new(name.to_string(), false)));
        }
        for field in self.mapper.within(name) {
            each.push(match (field.fast, self.mapper.system_fields()) {
                (true, _) => Box::new(ExistsQuery::new(field.name.clone(), false)),
                (false, Some(system)) => {
                    let listed = Term::from_field_text(system.field_names, &field.stored_as);
                    Box::new(TermQuery::new(listed, IndexRecordOption::Basic))
                }
                (false, None) => {
                    return Err(bad(format!(
                        "[exists] on field [{}] needs an index created by a later version; use a keyword field",
                        field.name
                    )));
                }
            });
        }
        Ok(match each.len() {
            0 => Box::new(EmptyQuery),
            1 => each.pop().expect("length checked"),
            _ => Box::new(BooleanQuery::union(each)),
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
                match (self.in_dictionary(name), self.term(name, value)) {
                    (Ok(true), Ok(Some(term))) if !is_network(value) => CountPlan::Term(term),
                    _ => single_pass,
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
                        let pieces = scalar_text(value).map(|t| self.pieces(name, &t)).unwrap_or_default();
                        let as_indexed = self.mapper.index_expansion(name).is_none();
                        if let ([Piece::Word { text, .. }], true, true) = (&pieces[..], plain, as_indexed) {
                            return CountPlan::Term(Term::from_field_text(field, text));
                        }
                        pieces.len()
                    }
                    Err(_) => 1,
                    Ok(_) => match (self.in_dictionary(name), self.term(name, value)) {
                        (Ok(true), Ok(Some(term))) if !is_network(value) => return CountPlan::Term(term),
                        _ => 1,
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
                // Text is tokenized, so it has no one term per value.
                match (self.field(name), self.in_dictionary(name)) {
                    (Ok((_, FieldType::Text)), _) | (Err(_), _) => return single_pass,
                    (Ok(_), Ok(true)) if !values.iter().any(is_network) => {}
                    _ => return single_pass,
                }
                let terms = values.iter().filter_map(|v| self.term(name, v).transpose());
                let Ok(mut terms) = terms.collect::<Result<Vec<_>>>() else { return single_pass };
                // Frequencies of the same term must not be added twice.
                terms.sort();
                terms.dedup();
                CountPlan::TermSum { field: name.to_string(), terms }
            }
            _ => single_pass,
        }
    }

    pub fn build(&self, dsl: &Value) -> Result<Box<dyn Query>> {
        self.clause(dsl, &Budget::new())
    }

    fn clause(&self, dsl: &Value, budget: &Budget) -> Result<Box<dyn Query>> {
        let (kind, body) = single_entry(dsl, "query")?;
        match self.clause_of(kind, body, budget) {
            // No document has a value in a field that is not mapped.
            Err(Error::Problem(problem)) if problem.kind == UNMAPPED => Ok(Box::new(EmptyQuery)),
            result => result,
        }
    }

    fn clause_of(&self, kind: &str, body: &Value, budget: &Budget) -> Result<Box<dyn Query>> {
        match kind {
            "match_all" => Ok(Box::new(AllQuery)),
            "match_none" => Ok(Box::new(EmptyQuery)),
            "match" => self.match_query(body, "match", false),
            // Search as you type: the last word matches as a prefix.
            "match_bool_prefix" => self.match_query(body, "match_bool_prefix", true),
            "match_phrase" => {
                let (name, value, options) = field_and_body(body, "match_phrase", "query")?;
                let slop = options.and_then(|o| o.get("slop")).and_then(Value::as_u64).unwrap_or(0) as u32;
                Ok(boosted(self.phrase_field(name, value, slop)?, boost_of(options)?))
            }
            "match_phrase_prefix" => {
                let (name, value, options) = field_and_body(body, "match_phrase_prefix", "query")?;
                let expansions = options.and_then(|o| o.get("max_expansions")).and_then(Value::as_u64);
                Ok(boosted(self.phrase_prefix_field(name, value, expansions)?, boost_of(options)?))
            }
            "multi_match" => self.multi_match(body),
            "dis_max" => {
                let queries = match body.get("queries") {
                    Some(Value::Array(items)) => {
                        items.iter().map(|q| self.clause(q, budget)).collect::<Result<Vec<_>>>()?
                    }
                    _ => return Err(bad("[dis_max] requires a [queries] array")),
                };
                let tie_breaker = body.get("tie_breaker").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let query: Box<dyn Query> = match queries.len() {
                    0 => Box::new(EmptyQuery),
                    _ => Box::new(DisjunctionMaxQuery::with_tie_breaker(queries, tie_breaker)),
                };
                Ok(boosted(query, boost_of(body.as_object())?))
            }
            "constant_score" => {
                let filter = body.get("filter").ok_or_else(|| bad("[constant_score] requires a [filter]"))?;
                let boost = boost_of(body.as_object())?.unwrap_or(1.0);
                Ok(Box::new(ConstScoreQuery::new(self.clause(filter, budget)?, boost)))
            }
            "term" => {
                let (field, value, options) = field_and_body(body, "term", "value")?;
                Ok(boosted(self.exact(field, value)?, boost_of(options)?))
            }
            "prefix" => {
                let (name, value, options) = field_and_body(body, "prefix", "value")?;
                let mut pattern = String::new();
                push_literal(&mut pattern, &self.automaton_text(name, value)?, case_insensitive(options));
                pattern.push_str(".*");
                Ok(boosted(self.regex(name, &pattern, budget)?, boost_of(options)?))
            }
            "wildcard" => {
                let (name, body) = single_entry(body, "wildcard")?;
                let (value, options) = match body {
                    Value::Object(options) => (
                        options
                            .get("value")
                            .or_else(|| options.get("wildcard"))
                            .ok_or_else(|| bad(format!("[wildcard] on [{name}] requires [value]")))?,
                        Some(options),
                    ),
                    other => (other, None),
                };
                let pattern = wildcard_pattern(&self.automaton_text(name, value)?, case_insensitive(options));
                Ok(boosted(self.regex(name, &pattern, budget)?, boost_of(options)?))
            }
            "regexp" => {
                let (name, value, options) = field_and_body(body, "regexp", "value")?;
                let pattern = scalar_text(value)?;
                check_regexp_length(&pattern)?;
                Ok(boosted(self.regex(name, &pattern, budget)?, boost_of(options)?))
            }
            "fuzzy" => {
                let (name, value, options) = field_and_body(body, "fuzzy", "value")?;
                let (field, _) = self.field(name)?;
                let text = self.automaton_text(name, value)?;
                // Elasticsearch's default for this clause is AUTO.
                let fuzziness = match options.and_then(|o| o.get("fuzziness")) {
                    None => Fuzziness::Auto,
                    some => Fuzziness::parse(some, "fuzzy")?,
                };
                let term = Term::from_field_text(field, &text);
                let query = crate::fuzzy::ScoredFuzzyQuery::new(term, fuzziness.edits(&text));
                Ok(boosted(Box::new(query), boost_of(options)?))
            }
            "terms" => {
                let (field, values) = single_entry(body, "terms")?;
                let values = values
                    .as_array()
                    .ok_or_else(|| bad(format!("[terms] on [{field}] requires an array")))?;
                self.field(field)?;
                if !self.in_dictionary(field)? || values.iter().any(is_network) {
                    let each = values.iter().map(|v| self.exact(field, v)).collect::<Result<Vec<_>>>()?;
                    return Ok(Box::new(BooleanQuery::union(each)));
                }
                let terms = values.iter().filter_map(|v| self.term(field, v).transpose());
                Ok(Box::new(TermSetQuery::new(terms.collect::<Result<Vec<_>>>()?)))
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
                self.exists(name)
            }
            "bool" => self.bool_query(body, budget),
            "query_string" | "simple_query_string" => self.query_string(body),
            other => Err(bad(format!("unsupported query type [{other}]"))),
        }
    }

    fn match_query(&self, body: &Value, clause: &str, prefix_last: bool) -> Result<Box<dyn Query>> {
        let (name, value, options) = field_and_body(body, clause, "query")?;
        let query = self.match_field(name, value, &MatchOptions::parse(options, clause)?, prefix_last)?;
        Ok(boosted(query, boost_of(options)?))
    }

    /// The words of `value` on one field: any of them, or all with `and`.
    fn match_field(
        &self,
        name: &str,
        value: &Value,
        options: &MatchOptions,
        prefix_last: bool,
    ) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.field(name)?;
        if field_type != FieldType::Text {
            return self.exact(name, value);
        }
        let occur = if options.conjunction { Occur::Must } else { Occur::Should };
        // Tokens an analyzer puts in the same place (a word and the phrases
        // or prefixes that start with it) are one step of the query.
        let mut steps: Vec<Vec<Piece>> = Vec::new();
        let mut previous = None;
        for piece in self.pieces(name, &scalar_text(value)?) {
            let position = match &piece {
                Piece::Word { position, .. } | Piece::Any { position, .. } => *position,
            };
            match steps.last_mut() {
                Some(step) if previous == Some(position) => step.push(piece),
                _ => steps.push(vec![piece]),
            }
            previous = Some(position);
        }
        let last = steps.len().saturating_sub(1);
        let term = |text: &str| Term::from_field_text(field, text);
        let index_expansion = self.mapper.index_expansion(name);
        let search_expansion = self.mapper.search_expansion(name);
        // Phrases of adjacent typed words, for analyzers that make them.
        // The index holds words and positions, so a phrase token is found
        // as those words side by side.
        let phrases = |min: usize, max: usize| -> Vec<Box<dyn Query>> {
            let mut out: Vec<Box<dyn Query>> = Vec::new();
            let mut run: Vec<(usize, &str)> = Vec::new();
            let mut flush = |run: &mut Vec<(usize, &str)>| {
                for start in 0..run.len() {
                    for size in min.max(2)..=max.min(run.len() - start) {
                        let terms = run[start..start + size].iter().enumerate();
                        let terms: Vec<(usize, Term)> =
                            terms.map(|(at, (_, text))| (at, term(text))).collect();
                        out.push(Box::new(crate::phrase::PrunedPhraseQuery::new(terms)));
                    }
                }
                run.clear();
            };
            for step in &steps {
                match &step[..] {
                    [Piece::Word { position, text }]
                        if run.last().is_none_or(|(p, _)| p + 1 == *position) =>
                    {
                        run.push((*position, text));
                    }
                    [Piece::Word { position, text }] => {
                        flush(&mut run);
                        run.push((*position, text));
                    }
                    _ => flush(&mut run),
                }
            }
            flush(&mut run);
            out
        };
        // Indexed as phrases only: the typed words count only side by side.
        if let Some(Expansion::Shingle { min, max, unigrams: false }) = index_expansion {
            let wanted = match search_expansion {
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }) => {
                    phrases(min.max(typed_min), max.min(typed_max))
                }
                _ => Vec::new(),
            };
            return Ok(match wanted.len() {
                0 => Box::new(EmptyQuery),
                _ => Box::new(BooleanQuery::new(wanted.into_iter().map(|q| (occur, q)).collect())),
            });
        }
        // One word on its own is best as tantivy's term query, which skips
        // postings by their best score. Among several, the lookup of where
        // each word's postings are is what costs, and that is remembered.
        let alone = steps.len() == 1;
        let word = |text: &str| -> Box<dyn Query> {
            match alone {
                true => Box::new(TermQuery::new(term(text), IndexRecordOption::WithFreqs)),
                false => crate::term::CachedTermQuery::boxed(term(text), IndexRecordOption::WithFreqs),
            }
        };
        // One piece on its own. `first` is false for the extra tokens of a
        // step, which are never typed text and so are matched as they are.
        let single = |piece: &Piece, first: bool, is_last: bool| -> Box<dyn Query> {
            match piece {
                // The field's documents were analyzed into prefixes of each
                // word. They are not stored: a word matches when the typed
                // text is a prefix of it, of a length the analyzer makes.
                Piece::Word { text, .. } if matches!(index_expansion, Some(Expansion::Prefix { .. })) => {
                    let Some(Expansion::Prefix { min, max }) = index_expansion else { unreachable!() };
                    let length = text.chars().count();
                    let typed: Option<String> = match search_expansion {
                        // The query is cut into prefixes too, so sharing
                        // the shortest one is enough.
                        Some(Expansion::Prefix { min: typed_min, .. }) => {
                            let shortest = min.max(typed_min);
                            (length >= shortest).then(|| text.chars().take(shortest).collect())
                        }
                        _ => (min..=max).contains(&length).then(|| text.clone()),
                    };
                    match typed {
                        Some(prefix) => Box::new(crate::fuzzy::ScoredFuzzyQuery::prefix(term(&prefix))),
                        None => Box::new(EmptyQuery),
                    }
                }
                Piece::Word { text, .. } => {
                    let edits = if first { options.fuzziness.edits(text) } else { 0 };
                    match (first && prefix_last && is_last, edits) {
                        (true, _) => Box::new(FuzzyTermQuery::new_prefix(term(text), edits, true)),
                        (false, 0) => word(text),
                        // Near misses score like the words they turn out to
                        // be, a little lower per edit, so exact matches
                        // rank first.
                        (false, _) => Box::new(crate::fuzzy::ScoredFuzzyQuery::new(term(text), edits)),
                    }
                }
                // Synonyms: the best of the ways to say it. One of several
                // words must appear as a phrase.
                Piece::Any { alternatives, .. } => {
                    let each = alternatives.iter().map(|words| match &words[..] {
                        [(_, only)] => word(only),
                        words => {
                            let terms = words.iter().map(|(at, w)| (*at, term(w)));
                            Box::new(crate::phrase::PrunedPhraseQuery::new(terms.collect())) as Box<dyn Query>
                        }
                    });
                    Box::new(DisjunctionMaxQuery::new(each.collect()))
                }
            }
        };
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let is_last = index == last;
                let plain: Vec<Term> = step
                    .iter()
                    .filter_map(|piece| match piece {
                        Piece::Word { text, .. } => Some(term(text)),
                        Piece::Any { .. } => None,
                    })
                    .collect();
                let query: Box<dyn Query> = match &step[..] {
                    [only] => single(only, true, is_last),
                    // All plain tokens: scored together as one word, so a
                    // rare phrase is not mistaken for a rare word.
                    _ if plain.len() == step.len() => {
                        let together: Box<dyn Query> = Box::new(crate::fuzzy::SameWordQuery::new(plain));
                        let typed = single(&step[0], true, is_last);
                        match (options.fuzziness.edits(step_text(&step[0])), prefix_last && is_last) {
                            (0, false) => together,
                            _ => Box::new(DisjunctionMaxQuery::new(vec![together, typed])),
                        }
                    }
                    step => {
                        let each = step.iter().enumerate().map(|(i, piece)| single(piece, i == 0, is_last));
                        Box::new(DisjunctionMaxQuery::new(each.collect()))
                    }
                };
                (occur, query)
            })
            .collect();
        let required = match options.minimum {
            Some(minimum) if !options.conjunction => minimum.required(clauses.len()),
            _ => 0,
        };
        let matching: Box<dyn Query> = match clauses.len() {
            // Text that analyzes to nothing matches nothing, as in Elasticsearch.
            0 => return Ok(Box::new(EmptyQuery)),
            1 => clauses.pop().expect("length checked").1,
            _ if required > 1 => Box::new(BooleanQuery::with_minimum_required_clauses(clauses, required)),
            _ => Box::new(BooleanQuery::new(clauses)),
        };
        // Indexed as words and phrases, and searched the same way: typed
        // words that stand side by side in a document count for more, as
        // their phrase tokens would have. They select nothing on their own.
        let adjacent = match (index_expansion, search_expansion) {
            (
                Some(Expansion::Shingle { min, max, unigrams: true }),
                Some(Expansion::Shingle { min: typed_min, max: typed_max, .. }),
            ) => phrases(min.max(typed_min), max.min(typed_max)),
            _ => Vec::new(),
        };
        if adjacent.is_empty() {
            return Ok(matching);
        }
        let mut all: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, matching)];
        all.extend(adjacent.into_iter().map(|phrase| {
            (Occur::Should, Box::new(BoostQuery::new(phrase, ADJACENT_WORDS_BOOST)) as Box<dyn Query>)
        }));
        Ok(Box::new(BooleanQuery::new(all)))
    }

    /// The words of `value` next to each other, at most `slop` moves apart.
    fn phrase_field(&self, name: &str, value: &Value, slop: u32) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.field(name)?;
        if field_type != FieldType::Text {
            return self.exact(name, value);
        }
        let mut terms: Vec<(usize, Term)> = self
            .tokens(name, &scalar_text(value)?)
            .into_iter()
            .map(|(position, text)| (position, Term::from_field_text(field, &text)))
            .collect();
        // An analyzer may give several tokens for one word (a part number
        // and its pieces). A phrase is of words: keep the first of each.
        terms.dedup_by_key(|(position, _)| *position);
        Ok(match terms.len() {
            0 => Box::new(EmptyQuery),
            1 => {
                Box::new(TermQuery::new(terms.pop().expect("length checked").1, IndexRecordOption::WithFreqs))
            }
            _ if slop == 0 => Box::new(crate::phrase::PrunedPhraseQuery::new(terms)),
            _ => Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop)),
        })
    }

    /// A phrase whose last word is a prefix: "ball va" finds "ball valve".
    fn phrase_prefix_field(
        &self,
        name: &str,
        value: &Value,
        expansions: Option<u64>,
    ) -> Result<Box<dyn Query>> {
        let (field, field_type) = self.field(name)?;
        if field_type != FieldType::Text {
            return Err(bad(format!("[match_phrase_prefix] needs a text field, [{name}] is not one")));
        }
        let mut terms: Vec<(usize, Term)> = self
            .tokens(name, &scalar_text(value)?)
            .into_iter()
            .map(|(position, text)| (position, Term::from_field_text(field, &text)))
            .collect();
        Ok(match terms.len() {
            0 => Box::new(EmptyQuery),
            1 => Box::new(FuzzyTermQuery::new_prefix(terms.pop().expect("length checked").1, 0, true)),
            _ => {
                let mut query = PhrasePrefixQuery::new_with_offset(terms);
                if let Some(expansions) = expansions {
                    query.set_max_expansions(expansions.min(u32::MAX as u64) as u32);
                }
                Box::new(query)
            }
        })
    }

    /// One text searched in several fields. `best_fields` (the default)
    /// scores a document by its best field plus `tie_breaker` times the
    /// others; `most_fields` and `cross_fields` add the fields up.
    /// `cross_fields` is treated as `most_fields`: words are not blended
    /// across fields.
    fn multi_match(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = body.as_object().ok_or_else(|| bad("[multi_match] must be an object"))?;
        let value = options.get("query").ok_or_else(|| bad("[multi_match] requires [query]"))?;
        let kind = options.get("type").and_then(Value::as_str).unwrap_or("best_fields");
        let match_options = MatchOptions::parse(Some(options), "multi_match")?;
        let slop = options.get("slop").and_then(Value::as_u64).unwrap_or(0) as u32;
        let expansions = options.get("max_expansions").and_then(Value::as_u64);
        let mut queries: Vec<Box<dyn Query>> = Vec::new();
        for (name, boost) in self.expand_fields(options.get("fields"))? {
            let text_field = self.field(&name)?.1 == FieldType::Text;
            let query = match kind {
                "best_fields" | "most_fields" | "cross_fields" => {
                    self.match_field(&name, value, &match_options, false)
                }
                "bool_prefix" => self.match_field(&name, value, &match_options, true),
                "phrase" => self.phrase_field(&name, value, slop),
                "phrase_prefix" if text_field => self.phrase_prefix_field(&name, value, expansions),
                "phrase_prefix" => continue,
                other => return Err(bad(format!("[multi_match] type [{other}] is not supported"))),
            };
            match query {
                Ok(query) => queries.push(boosted(query, Some(boost))),
                // The text is not a valid value for this field (a word in
                // a number field): the field cannot match, so leave it out.
                Err(_) if !text_field => {}
                Err(e) => return Err(e),
            }
        }
        let tie_breaker = options.get("tie_breaker").and_then(Value::as_f64).map(|t| t as f32);
        let query: Box<dyn Query> = match (queries.len(), kind) {
            (0, _) => Box::new(EmptyQuery),
            (1, _) => queries.pop().expect("length checked"),
            (_, "most_fields" | "cross_fields" | "bool_prefix") => Box::new(BooleanQuery::union(queries)),
            _ => Box::new(DisjunctionMaxQuery::with_tie_breaker(queries, tie_breaker.unwrap_or(0.0))),
        };
        Ok(boosted(query, boost_of(Some(options))?))
    }

    /// The text of a prefix, wildcard or fuzzy clause. These are not
    /// analyzed; text fields hold lowercase words, so the text is lowercased.
    fn automaton_text(&self, name: &str, value: &Value) -> Result<String> {
        let text = scalar_text(value)?;
        Ok(match self.field(name)?.1 {
            FieldType::Text => text.to_lowercase(),
            FieldType::Keyword => self.keyword(name, text),
            _ => return Err(bad(format!("field [{name}] must be text or keyword for this query"))),
        })
    }

    fn regex(&self, name: &str, pattern: &str, budget: &Budget) -> Result<Box<dyn Query>> {
        let (field, _) = self.field(name)?;
        budget.spend_on(pattern)?;
        let query = RegexQuery::from_pattern(pattern, field)
            .map_err(|e| bad(format!("invalid pattern for field [{name}]: {e}")))?;
        Ok(Box::new(query))
    }

    fn range(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, bounds) = single_entry(body, "range")?;
        let bounds = bounds
            .as_object()
            .ok_or_else(|| bad(format!("[range] on [{name}] requires an object of bounds")))?;
        let mut lower = Bound::Unbounded;
        let mut upper = Bound::Unbounded;
        for (key, value) in bounds {
            match key.as_str() {
                "gte" => lower = Bound::Included(value),
                "gt" => lower = Bound::Excluded(value),
                "lte" => upper = Bound::Included(value),
                "lt" => upper = Bound::Excluded(value),
                "format" | "time_zone" | "boost" => {}
                other => return Err(bad(format!("[range] does not support [{other}]"))),
            }
        }
        self.between(name, lower, upper)
    }

    fn bool_query(&self, body: &Value, budget: &Budget) -> Result<Box<dyn Query>> {
        let body = body.as_object().ok_or_else(|| bad("[bool] must be an object"))?;
        let clauses_of = |key: &str| -> Result<Vec<Box<dyn Query>>> {
            match body.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items.iter().map(|q| self.clause(q, budget)).collect(),
                Some(single) => Ok(vec![self.clause(single, budget)?]),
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

        let minimum = Minimum::parse(body.get("minimum_should_match"))?.map(|m| m.required(num_should));
        let query: Box<dyn Query> = match minimum {
            Some(n) if num_should > 0 => Box::new(BooleanQuery::with_minimum_required_clauses(clauses, n)),
            _ => Box::new(BooleanQuery::new(clauses)),
        };
        Ok(boosted(query, boost_of(Some(body))?))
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
        let mut parser = QueryParser::new(self.mapper.schema().clone(), defaults, self.tokenizers().clone());
        if body
            .get("default_operator")
            .and_then(Value::as_str)
            .is_some_and(|op| op.eq_ignore_ascii_case("and"))
        {
            parser.set_conjunction_by_default();
        }
        parser
            .build_query_from_user_input_ast(parse_query_string(text)?)
            .map_err(|e| bad(format!("failed to parse query_string: {e}")))
    }
}

/// How much two typed words standing side by side in a document add to
/// its score, as a share of the phrase's own score.
const ADJACENT_WORDS_BOOST: f32 = 0.2;

/// The text of a piece, when it is a single word.
fn step_text(piece: &Piece) -> &str {
    match piece {
        Piece::Word { text, .. } => text,
        Piece::Any { .. } => "",
    }
}

fn case_insensitive(options: Option<&Map<String, Value>>) -> bool {
    options.and_then(|o| o.get("case_insensitive")).and_then(Value::as_bool).unwrap_or(false)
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
