//! Clauses that look for values as they are, without analyzing them.

use std::collections::HashSet;
use std::ops::{Bound, RangeBounds};

use ruskdb_common::{DOC_COUNT, Error, FieldType, Kind, Part, Problem, Result, glob};
use ruskdb_split::{ID_FIELD, MappedField, Scalar, ip_text, parse_ip, value_range};
use serde_json::{Map, Value};
use tantivy::query::{
    AllQuery, EmptyQuery, ExistsQuery, InvertedIndexRangeQuery, Query, RangeQuery, TermSetQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DateTime, Term};

use super::automaton::{
    self, DEFAULT_STATES, Effort, MOST_STATES, Matcher, TooComplex, any_case, prefix, states_of, wildcard,
};
use super::constant::ConstantQuery;
use super::constants::all_if;
use super::flags::FlagQuery;
use super::guarded::union;
use super::kinds::InColumn;
use super::lookups::TermsLookup;
use super::options::{
    Fuzziness, Options, failed_to_create, field_clause, illegal, one_field, scalar_text, token, unfit,
    unreadable,
};
use super::pattern::Rewrite;
use super::positions::Wanted;
use super::ranges::Relation;
use super::regexp::{self, Flags};
use super::{Building, Clauses, QueryBuilder, SOURCE, dates};
use crate::fuzzy::{self, MAX_EXPANSIONS, Reach, ScoredFuzzyQuery};
use crate::knn::refused;
use crate::nested::inside::InsideQuery;
use crate::scripts::{SEQ_NO, VERSION};
use crate::term::CachedTermQuery;

/// What every document has, whether anybody gave it one or not.
const EVERYWHERE: [&str; 5] = [ID_FIELD, "_index", SEQ_NO, "_tier", VERSION];
/// Names that Elasticsearch has no answer for when asked who has one.
const UNANSWERED: [&str; 5] = [DOC_COUNT, "_feature", "_field_names", "_nested_path", SOURCE];

/// More words near a typed one than anybody would want to look at.
const MOST_EXPANSIONS: usize = 1024;

pub(super) fn scalar_term(field: Field, mapped: &MappedField, scalar: Scalar) -> Term {
    match scalar {
        Scalar::Text(text) => Term::from_field_text(field, &text),
        Scalar::Long(n) => Term::from_field_i64(field, n),
        Scalar::UnsignedLong(n) => Term::from_field_u64(field, n),
        Scalar::Double(n) => Term::from_field_f64(field, n),
        Scalar::Boolean(b) => Term::from_field_bool(field, b),
        Scalar::Date(nanos) => date_term(field, mapped.reading().date_count(nanos)),
        Scalar::Ip(ip) => Term::from_field_ip_addr(field, ip),
        Scalar::Binary(bytes) => Term::from_field_bytes(field, &bytes),
        // Ranges are looked up in their columns, see `ranges`.
        Scalar::Range(span) => Term::from_field_i64(field, span.from as i64),
        // As are points, see `searchable`.
        Scalar::Point(point) => Term::from_field_i64(field, point.held()),
        Scalar::Place(place) => Term::from_field_i64(field, mapped.reading().plane().hold(place)),
        Scalar::Shape(_) => Term::from_field_i64(field, 0),
    }
}

/// A date by the number the column has for it.
fn date_term(field: Field, count: i64) -> Term {
    Term::from_field_date(field, DateTime::from_timestamp_nanos(count))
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

pub(super) fn is_network(value: &Value) -> bool {
    value.as_str().is_some_and(|text| text.contains('/') && network(text).is_some())
}

/// The error for a value that a field of this type cannot have.
pub(super) fn cannot_have(name: &str, why: String) -> Error {
    // What is no flag is told in other words than in a document.
    let flag = why.strip_prefix("Failed to parse value [");
    let flag = flag.and_then(|rest| rest.strip_suffix("] as only [true] or [false] are allowed."));
    let why = match flag {
        Some(value) => format!("Can't parse boolean value [{value}], expected [true] or [false]"),
        None => why,
    };
    let cause = Problem::bad("illegal_argument_exception", why.clone());
    let problem = Problem::bad("query_shard_exception", format!("failed to create query: {why}"));
    super::options::on_shard(problem.because(cause).with("field", name))
}

impl QueryBuilder {
    /// What to look for to find `value`. `None` if no document can have it.
    pub(super) fn term(&self, name: &str, value: &Value) -> Result<Option<Term>> {
        let (field, field_type) = self.field(name)?;
        match field_type {
            FieldType::Text => return Ok(Some(Term::from_field_text(field, &scalar_text(value)?))),
            FieldType::Keyword => {
                return Ok(Some(Term::from_field_text(field, &self.keyword(name, scalar_text(value)?))));
            }
            _ => {}
        }
        let Some(mapped) = self.mapper.mapped(name) else {
            return Ok(Some(Term::from_field_text(field, &scalar_text(value)?)));
        };
        let wanted = mapped.wanted(value).map_err(|why| cannot_have(name, why))?;
        Ok(wanted.map(|scalar| scalar_term(field, mapped, scalar)))
    }

    /// Whether the values of a field can be looked up. If not, they are found
    /// by going through the column, or not at all, which is an error.
    pub(super) fn in_dictionary(&self, name: &str) -> Result<bool> {
        let Some(mapped) = self.mapped(name) else { return Ok(true) };
        if !mapped.indexed && !mapped.fast {
            return Err(failed_to_create(format!(
                "Cannot search on field [{name}] since it is not indexed nor has doc values."
            )));
        }
        // Terms of dates are cut to seconds, so only their column will do.
        Ok(mapped.indexed && mapped.field_type != FieldType::Date)
    }

    /// Whether finding a value in this field says anything about how good a
    /// match is. It does for words and flags, and for numbers only if the
    /// mapping has them be terms.
    fn is_weighed(&self, name: &str) -> bool {
        let weighed =
            matches!(self.field(name), Ok((_, FieldType::Text | FieldType::Keyword | FieldType::Boolean)));
        let weighed = weighed || self.mapped(name).is_some_and(|field| field.index_terms);
        self.is_old() || (weighed && name != ID_FIELD && self.is_scored(name))
    }

    /// The same score for every match, except in older indexes, where what
    /// tantivy makes of it stays.
    pub(super) fn unweighed(&self, query: Box<dyn Query>) -> Box<dyn Query> {
        if self.is_old() || query.is::<EmptyQuery>() { query } else { ConstantQuery::boxed(query, 1.0) }
    }
}

impl Building<'_> {
    pub(super) fn match_all(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("match_all", body)?;
        options.only(&[])?;
        self.finish(&options, Box::new(AllQuery))
    }

    pub(super) fn match_none(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("match_none", body)?;
        options.only(&[])?;
        self.finish(&options, Box::new(EmptyQuery))
    }

    pub(super) fn term_clause(&self, body: &Value) -> Result<Box<dyn Query>> {
        // The value goes by two names.
        let key = match one_field("term", body)?.1 {
            Value::Object(map) if !map.contains_key("value") && map.contains_key("term") => "term",
            _ => "value",
        };
        let (name, value, options) = field_clause("term", body, key, &["case_insensitive"])?;
        let any_case = options.flag("case_insensitive", false)?;
        let query = self.lenient_field(name, || {
            if any_case { self.any_case(name, value) } else { self.exact(name, value) }
        })?;
        self.finish(&options, query)
    }

    /// `make`, or nothing if the field is not mapped. Unlike leaving that to
    /// the caller this keeps the name of the clause.
    pub(super) fn lenient_field(
        &self,
        name: &str,
        make: impl FnOnce() -> Result<Box<dyn Query>>,
    ) -> Result<Box<dyn Query>> {
        match self.index.type_of(name) {
            Err(Error::Problem(problem)) if problem.kind == super::UNMAPPED => Ok(Box::new(EmptyQuery)),
            Err(error) => Err(error),
            Ok(_) => Ok(self.on(name, || None, self.of_documents(name, make()?))),
        }
    }

    /// Nested objects have the id and the sequence number of the document they
    /// are in, which alone has them in the index.
    pub(super) fn of_documents(&self, name: &str, query: Box<dyn Query>) -> Box<dyn Query> {
        match self.index.level() {
            Some(level)
                if matches!(name, ID_FIELD | SEQ_NO)
                    && !query.is::<EmptyQuery>()
                    && !query.is::<InsideQuery>() =>
            {
                Box::new(InsideQuery { around: query.into(), from: None, level })
            }
            _ => query,
        }
    }

    /// A query matching documents whose field equals `value` exactly.
    pub(super) fn exact(&self, name: &str, value: &Value) -> Result<Box<dyn Query>> {
        if let Some(constant) = self.constant(name) {
            return constant.like(&scalar_text(value)?, false);
        }
        if name == SEQ_NO {
            return self.numbered(std::slice::from_ref(value));
        }
        let (field, field_type) = self.index.field(name)?;
        self.searchable(name, "term")?;
        if let (FieldType::Ip, Some(text)) = (field_type, value.as_str())
            && let Some((first, last)) = network(text)
        {
            return self.between(name, Bound::Included(&first.into()), Bound::Included(&last.into()));
        }
        if let Some(field) = self.computed(name) {
            return self.computed_term(field, value);
        }
        if let Some(query) = self.token(name, scalar_text(value)?)? {
            return Ok(query);
        }
        if let Some(part) = self.index.part(name) {
            return self.exact_part(name, part, &scalar_text(value)?);
        }
        if let Some((field, ends)) = self.ends(name) {
            return Ok(self.index.unweighed(self.spans_with(field, ends, value)?));
        }
        if let Some(lengths) = self.index.beginnings(name) {
            let found = self.beginning(field, lengths, &scalar_text(value)?);
            return Ok(self.index.scored(name, found));
        }
        if self.index.is_shingle(name, value) {
            let found = self.exact_shingle(name, &scalar_text(value)?)?;
            return Ok(self.index.scored(name, found));
        }
        let by_word = self.index.in_dictionary(name)?;
        let term = match (field_type, self.index.mapper.mapped(name)) {
            (FieldType::Date, Some(mapped)) if !self.index.is_old() => {
                let (first, last) = dates::period(mapped, value, self.now)?;
                let (first, last) = (date_term(field, first), date_term(field, last));
                let within = RangeQuery::new(Bound::Included(first), Bound::Included(last));
                return Ok(ConstantQuery::boxed(Box::new(within), 1.0));
            }
            (FieldType::Date, Some(mapped)) => {
                let moment = dates::moment(mapped, value, self.now)?;
                moment.map(|count| date_term(field, count))
            }
            _ => self.index.term(name, value)?,
        };
        let query: Box<dyn Query> = match term {
            None => return Ok(Box::new(EmptyQuery)),
            Some(term) if by_word => CachedTermQuery::boxed(term, IndexRecordOption::WithFreqs),
            Some(term) => match term.value().as_bool() {
                Some(flag) => {
                    Box::new(FlagQuery { name: self.index.mapper.own_name(name).to_string(), flag })
                }
                None => Box::new(RangeQuery::new(Bound::Included(term.clone()), Bound::Included(term))),
            },
        };
        // What goes by the column has no statistics. And a range that covers a
        // whole split loses its score there.
        Ok(match self.index.is_weighed(name) && (by_word || self.index.is_old()) {
            true => self.beside_shingles(name, field, query),
            false => ConstantQuery::boxed(query, 1.0),
        })
    }

    fn any_case(&self, name: &str, value: &Value) -> Result<Box<dyn Query>> {
        if let Some(constant) = self.constant(name) {
            return constant.like(&scalar_text(value)?, true);
        }
        if !matches!(self.index.type_of(name)?, FieldType::Text | FieldType::Keyword) {
            return Err(unfit(format!(
                "[{name}] field which is of type [{}], does not support case insensitive term queries",
                self.type_name(name)
            )));
        }
        let text = scalar_text(value)?;
        self.whole_words(name, "term", &text)?;
        let key = self.index.mapper.keyed(name).map(|keyed| keyed.word("")).unwrap_or_default();
        let states = states_of(&text).saturating_add(states_of(&key));
        let matcher = self.compile(states, |effort| any_case(&key, &text, false, effort))?;
        if let Some(field) = self.computed(name) {
            return Ok(self.computed_like(field, matcher, text));
        }
        self.by_pattern(name, matcher, Rewrite::Constant)
    }

    /// Documents with any value in a field, or in any field of an object.
    pub(super) fn exists(&self, name: &str) -> Result<Box<dyn Query>> {
        let mapper = &self.index.mapper;
        let name = &*mapper.whole_name(name);
        if name == SEQ_NO && mapper.hides_numbers() {
            return Ok(Box::new(EmptyQuery));
        }
        if EVERYWHERE.contains(&name) && self.constant(name).is_none() || mapper.series_column(name).is_some()
        {
            return Ok(Box::new(AllQuery));
        }
        if let Some(constant) = self.constant(name) {
            return Ok(if constant.is_there() { Box::new(AllQuery) } else { Box::new(EmptyQuery) });
        }
        if matches!(name, SOURCE | DOC_COUNT) {
            self.index.type_of(name)?;
        }
        if UNANSWERED.contains(&name) {
            return Err(failed_to_create(format!("Cannot run exists query on [{name}]")));
        }
        if let Some(keyed) = mapper.keyed(name) {
            if !keyed.field.indexed && !keyed.field.fast {
                return Ok(Box::new(EmptyQuery));
            }
            let (first, after) = value_range(keyed.key);
            let term = |text: &str| Term::from_field_text(keyed.field.field, text);
            let any = RangeQuery::new(Bound::Included(term(&first)), Bound::Excluded(term(&after)));
            return Ok(self.index.unweighed(Box::new(any)));
        }
        let mut each: Vec<Box<dyn Query>> = Vec::new();
        if mapper.mapped(name).is_none() && mapper.field(name).is_some() {
            each.push(Box::new(ExistsQuery::new(name.to_string(), false)));
        }
        if mapper.constants_within(name).any(|field| field.value().is_some()) {
            return Ok(Box::new(AllQuery));
        }
        for field in mapper.within(name) {
            if let Some(field) = field.runtime.as_ref().and_then(|_| self.computed(&field.name)) {
                each.push(self.computed_anything(field));
                continue;
            }
            // Whichever field has the words has the column.
            let fast = mapper.indexed(&field.stored_as).is_some_and(|holder| holder.fast);
            each.push(match (fast, mapper.system_fields()) {
                (true, _) => Box::new(ExistsQuery::new(field.stored_as.clone(), false)),
                (false, Some(_)) if !field.kept && field.stored => continue,
                (false, Some(system)) => {
                    let listed = Term::from_field_text(system.field_names, &field.stored_as);
                    CachedTermQuery::boxed(listed, IndexRecordOption::Basic)
                }
                (false, None) => {
                    return Err(Error::invalid(format!(
                        "[exists] on field [{}] needs an index created by a later version; use a keyword field",
                        field.name
                    )));
                }
            });
        }
        if let Some(system) = mapper.system_fields() {
            let inside = |field: &str| {
                field.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            };
            let vectors = mapper.vectors().map(|field| (&*field.name, Kind::DenseVector));
            let features = mapper.feature_fields().map(|field| (&*field.name, field.options.kind));
            let completions = mapper.completions().map(|field| (&*field.name, Kind::Completion));
            let named = vectors.chain(features).chain(completions);
            for (field, kind) in named.filter(|(field, _)| inside(field)) {
                if kind == Kind::RankFeatures {
                    return Err(refused("[rank_features] fields do not support [exists] queries"));
                }
                let listed = Term::from_field_text(system.field_names, field);
                each.push(CachedTermQuery::boxed(listed, IndexRecordOption::Basic));
            }
        }
        Ok(match each.len() {
            0 => Box::new(EmptyQuery),
            1 => self.index.unweighed(each.pop().expect("length checked")),
            _ => ConstantQuery::boxed(union(each), 1.0),
        })
    }

    /// The type of a field as its mapping has it.
    pub(super) fn type_name(&self, name: &str) -> &'static str {
        self.index.kind_name(name)
    }

    fn is_computed(&self, name: &str) -> bool {
        self.index.mapper.mapped(name).is_some_and(|field| field.runtime.is_some())
    }

    /// The same for an error that says what sort of field it is as well.
    pub(super) fn told_type(&self, name: &str) -> String {
        let sort = if self.is_computed(name) { "a runtime field of type" } else { "of type" };
        format!("{sort} [{}]", self.type_name(name))
    }

    /// Values from `lower` to `upper`, on a field that holds no dates.
    fn between(&self, name: &str, lower: Bound<&Value>, upper: Bound<&Value>) -> Result<Box<dyn Query>> {
        if let Some(constant) = self.constant(name) {
            if (lower, upper) == (Bound::Unbounded, Bound::Unbounded) {
                return self.exists(name);
            }
            if !constant.is_mapped() {
                let kind = self.type_name(name);
                let why = format!("Field [{name}] of type [{kind}] does not support range queries");
                return Err(failed_to_create(why));
            }
            let text = |bound: Bound<&Value>| -> Result<Bound<String>> {
                Ok(match bound {
                    Bound::Included(value) => Bound::Included(scalar_text(value)?),
                    Bound::Excluded(value) => Bound::Excluded(scalar_text(value)?),
                    Bound::Unbounded => Bound::Unbounded,
                })
            };
            let within = (text(lower)?, text(upper)?);
            return Ok(constant.that(|value| within.contains(&value.to_owned())));
        }
        if name == SEQ_NO {
            return self.numbered_between(lower, upper);
        }
        let (field, field_type) = self.index.field(name)?;
        self.index.in_dictionary(name)?;
        if field_type == FieldType::Boolean && (lower, upper) != (Bound::Unbounded, Bound::Unbounded) {
            // There are only two values, false before true.
            let flag = |value: &Value| match self.index.mapper.mapped(name).map(|field| field.wanted(value)) {
                Some(Ok(Some(Scalar::Boolean(flag)))) => Ok(flag),
                Some(Err(why)) => Err(cannot_have(name, why)),
                _ => Ok(false),
            };
            let bound = |bound: Bound<&Value>| -> Result<Bound<bool>> {
                Ok(match bound {
                    Bound::Included(value) => Bound::Included(flag(value)?),
                    Bound::Excluded(value) => Bound::Excluded(flag(value)?),
                    Bound::Unbounded => Bound::Unbounded,
                })
            };
            let within = (bound(lower)?, bound(upper)?);
            let values: Vec<Value> =
                [false, true].into_iter().filter(|flag| within.contains(flag)).map(Value::Bool).collect();
            return self.any_of(name, &values);
        }
        if (lower, upper) == (Bound::Unbounded, Bound::Unbounded) {
            return self.exists(name);
        }
        if let Some(field) = self.computed(name) {
            return self.computed_between(field, lower, upper);
        }
        if self.index.beginnings(name).is_some() {
            let text = |bound: Bound<&Value>| -> Result<Bound<String>> {
                Ok(match bound {
                    Bound::Included(value) => Bound::Included(scalar_text(value)?),
                    Bound::Excluded(value) => Bound::Excluded(scalar_text(value)?),
                    Bound::Unbounded => Bound::Unbounded,
                })
            };
            let (lower, upper) = (text(lower)?, text(upper)?);
            let ends = (lower.as_ref().map(String::as_str), upper.as_ref().map(String::as_str));
            let matcher =
                self.compile(automaton::DEFAULT_STATES, |effort| automaton::between(ends.0, ends.1, effort))?;
            return self.by_pattern(name, matcher, Rewrite::Constant);
        }
        let ends = self.index.mapper.keyed(name).map(|keyed| value_range(keyed.key));
        let bound = |bound: Bound<&Value>, is_upper: bool| -> Result<Option<Bound<Term>>> {
            let (value, inclusive) = match bound {
                Bound::Unbounded => {
                    return Ok(Some(match &ends {
                        None => Bound::Unbounded,
                        Some((_, after)) if is_upper => Bound::Excluded(Term::from_field_text(field, after)),
                        Some((first, _)) => Bound::Included(Term::from_field_text(field, first)),
                    }));
                }
                Bound::Included(value) => (value, true),
                Bound::Excluded(value) => (value, false),
            };
            let term = match (field_type, self.index.mapper.mapped(name)) {
                (FieldType::Text, _) if self.index.is_old() => {
                    Some(Term::from_field_text(field, &scalar_text(value)?.to_lowercase()))
                }
                (
                    FieldType::Long | FieldType::UnsignedLong | FieldType::Double | FieldType::Ip,
                    Some(mapped),
                ) => {
                    let bound = mapped.bound(value, inclusive, is_upper);
                    let bound = bound.map_err(|why| cannot_have(name, why))?;
                    return Ok(bound.map(|bound| bound.map(|scalar| scalar_term(field, mapped, scalar))));
                }
                _ => self.index.term(name, value)?,
            };
            Ok(term.map(|term| if inclusive { Bound::Included(term) } else { Bound::Excluded(term) }))
        };
        // A range does not tell which words are in it.
        let words = || {
            let word = |value: &Value| {
                let term = self.index.term(name, value).ok().flatten();
                term.and_then(|term| term.value().as_str().map(str::to_string)).unwrap_or_default()
            };
            let (lower, upper) = (lower.map(word), upper.map(word));
            matches!(field_type, FieldType::Text | FieldType::Keyword).then_some(Wanted::Between {
                field,
                lower,
                upper,
                most: usize::MAX,
            })
        };
        let query = match (bound(lower, false)?, bound(upper, true)?) {
            // The column has whole texts, and words are asked for.
            (Some(lower), Some(upper))
                if field_type == FieldType::Text && self.index.in_dictionary(name)? =>
            {
                self.index.unweighed(Box::new(InvertedIndexRangeQuery::new(lower, upper)))
            }
            (Some(lower), Some(upper)) => self.index.unweighed(Box::new(RangeQuery::new(lower, upper))),
            _ => Box::new(EmptyQuery),
        };
        Ok(self.on(name, words, query))
    }

    pub(super) fn range(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, bounds) = one_field("range", body)?;
        let Value::Object(map) = bounds else {
            return Err(unreadable(format!("[range] query does not support [{name}]")));
        };
        let options = Options::of("range", map);
        options.only(&["gte", "gt", "lte", "lt", "format", "time_zone", "relation"])?;
        // A value that is one point lies within what it intersects.
        if Relation::parse(&options)? == Relation::Contains && self.ends(name).is_none() {
            let given = options.text("relation")?.unwrap_or_default();
            return Err(illegal(format!("[range] query does not support relation [{given}]")));
        }
        if !self.index.is_old() {
            dates::zone(&options)?;
        }
        let query = self.lenient_field(name, || self.range_of(name, &options))?;
        self.finish(&options, query)
    }

    pub(super) fn range_of(&self, name: &str, options: &Options<'_>) -> Result<Box<dyn Query>> {
        if let Some((field, ends)) = self.ends(name) {
            return Ok(self.index.unweighed(self.spans(field, ends, options, Relation::parse(options)?)?));
        }
        self.searchable(name, "range")?;
        let ends = ["gte", "gt", "lte", "lt"].into_iter().filter_map(|key| options.get(key)?.as_str());
        self.whole_words(name, "range", &ends.collect::<String>())?;
        let mapped = self.index.mapper.mapped(name);
        if let (FieldType::Date, Some(mapped)) = (self.index.type_of(name)?, mapped) {
            let field = mapped.field;
            self.index.in_dictionary(name)?;
            let (lower, upper) = dates::range(mapped, options, self.now, self.index.is_old())?;
            if (&lower, &upper) == (&Bound::Unbounded, &Bound::Unbounded) {
                return self.exists(name);
            }
            if let Some(field) = self.computed(name) {
                let date = |count| Scalar::Date(mapped.reading().date_of_count(count));
                return Ok(self.computed_within(field, lower.map(date), upper.map(date)));
            }
            let term = |count| date_term(field, count);
            return Ok(self.index.unweighed(Box::new(RangeQuery::new(lower.map(term), upper.map(term)))));
        }
        let lower = match (options.get("gte"), options.get("gt")) {
            (Some(from), _) => Bound::Included(from),
            (None, Some(after)) => Bound::Excluded(after),
            (None, None) => Bound::Unbounded,
        };
        let upper = match (options.get("lte"), options.get("lt")) {
            (Some(to), _) => Bound::Included(to),
            (None, Some(before)) => Bound::Excluded(before),
            (None, None) => Bound::Unbounded,
        };
        self.between(name, lower, upper)
    }

    pub(super) fn exists_clause(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("exists", body)?;
        options.only(&["field"])?;
        let name = options.text("field")?;
        let name = name.ok_or_else(|| unreadable("[exists] must be provided with a [field]"))?;
        if name.is_empty() {
            return Err(illegal("field name is null or empty"));
        }
        let query = self.exists_called(&name)?;
        self.finish(&options, query)
    }

    /// Documents with any value in one of the fields of a name that may have
    /// a `*` in it.
    pub(super) fn exists_called(&self, name: &str) -> Result<Box<dyn Query>> {
        if !name.contains('*') {
            return self.exists(name);
        }
        // A name without any letter asks for what is in the documents.
        let is_own = |own: &&&str| name.contains(|c| c != '*') && glob(name, own);
        let unanswered = UNANSWERED.iter().find(is_own).filter(|_| name.starts_with('_'));
        if let Some(always) = unanswered.or_else(|| EVERYWHERE.iter().find(is_own)) {
            return self.exists(always);
        }
        let mapper = &self.index.mapper;
        // Without a list of the fields that documents have, those that are
        // only in the source are not known to be there.
        let is_known = |field: &MappedField| field.indexed || field.fast || mapper.system_fields().is_some();
        let fields = mapper.matching(name).filter(|field| is_known(field)).map(|field| &*field.name);
        let constants = mapper.constants_called(name).map(|(name, _)| name);
        let vectors = mapper.vectors().map(|field| &*field.name);
        let features = mapper.feature_fields().map(|field| &*field.name);
        let completions = mapper.completions().map(|field| &*field.name);
        // Their other names.
        let others = mapper.other_names().filter(|(_, own)| !glob(name, own)).map(|(other, _)| other);
        let others = others.filter(|other| mapper.mapped(other).is_none_or(is_known));
        let rest = vectors.chain(features).chain(completions).chain(others);
        let each = fields.chain(constants).chain(rest.filter(|other| glob(name, other)));
        let each = each.map(|name| self.exists(name));
        let mut each = each.collect::<Result<Vec<_>>>()?;
        if each.iter().any(|query| query.is::<AllQuery>()) {
            return Ok(Box::new(AllQuery));
        }
        each.retain(|query| !query.is::<EmptyQuery>());
        Ok(match each.len() {
            0 => Box::new(EmptyQuery),
            _ => ConstantQuery::boxed(union(each), 1.0),
        })
    }

    pub(super) fn ids(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("ids", body)?;
        if let Some((unknown, _)) =
            options.iter().find(|(key, _)| !matches!(key.as_str(), "values" | "boost" | "_name"))
        {
            return Err(unreadable(format!("[ids] unknown field [{unknown}]")));
        }
        let values = match options.get("values") {
            None => &[],
            Some(Value::Array(values)) => &values[..],
            Some(one) => std::slice::from_ref(one),
        };
        let id = self.index.mapper.id_field();
        let terms =
            values.iter().map(|value| scalar_text(value).map(|text| Term::from_field_text(id, &text)));
        let terms = terms.collect::<Result<HashSet<_>>>()?;
        let most = self.index.settings.max_result_window;
        if terms.len() > most && !self.occasion.reads_by_id {
            let why = format!("Too many ids specified, allowed max result window is [{most}]");
            return Err(failed_to_create(why));
        }
        self.finish(&options, self.of_documents(ID_FIELD, set_of(terms.into_iter().collect())))
    }

    pub(super) fn terms(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("terms", body)?;
        let mut named = options.iter().filter(|(key, _)| !matches!(key.as_str(), "boost" | "_name"));
        let (name, values) = match (named.next(), named.next()) {
            (Some(only), None) => only,
            (Some(_), Some(_)) => return Err(unreadable("[terms] query does not support multiple fields")),
            (None, _) => {
                return Err(unreadable(
                    "[terms] query requires a field name, followed by array of terms or a document lookup \
                     specification",
                ));
            }
        };
        let values = match values {
            Value::Array(values) => values,
            // Taken care of before the query is built, if it is run.
            Value::Object(_) if TermsLookup::read(values).is_some() => match self.occasion.nearest {
                Clauses::Unasked => &Vec::new(),
                _ => return Err(super::not_yet("[terms] with a lookup in this place")),
            },
            Value::Object(lookup) => return Err(wrong_lookup(lookup)),
            _ => return Err(unreadable(format!("[terms] query does not support [{name}]"))),
        };
        if values.iter().any(Value::is_null) {
            return Err(unreadable("No value specified for terms query"));
        }
        let query = self.lenient_field(name, || self.any_of(name, values))?;
        self.finish(&options, query)
    }

    /// Documents with one of `values`, all as good as each other.
    pub(super) fn any_of(&self, name: &str, values: &[Value]) -> Result<Box<dyn Query>> {
        let most = self.index.settings.max_terms_count;
        if values.len() > most {
            return Err(failed_to_create(format!(
                "The number of terms [{}] used in the Terms Query request has exceeded the allowed maximum of \
                 [{most}]. This maximum can be set by changing the [index.max_terms_count] index level setting.",
                values.len()
            )));
        }
        if let Some(constant) = self.constant(name) {
            let like = |value| constant.is_like(&scalar_text(value)?, false);
            let each = values.iter().map(like).collect::<Result<Vec<_>>>()?;
            return Ok(all_if(each.contains(&true)));
        }
        if name == SEQ_NO {
            return self.numbered(values);
        }
        if values.is_empty() {
            self.index.type_of(name)?;
            return Ok(Box::new(EmptyQuery));
        }
        self.searchable(name, "term")?;
        if let Some(field) = self.computed(name).filter(|_| !values.iter().any(is_network)) {
            return self.computed_terms(field, values);
        }
        if self.index.part(name).is_some()
            || self.ends(name).is_some()
            || !self.index.in_dictionary(name)?
            || values.iter().any(|value| is_network(value) || self.index.is_shingle(name, value))
        {
            let each = values.iter().map(|value| self.exact(name, value)).collect::<Result<Vec<_>>>()?;
            return Ok(self.index.unweighed(union(each)));
        }
        if self.index.beginnings(name).is_some() {
            let texts = values.iter().map(scalar_text).collect::<Result<Vec<_>>>()?;
            let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
            let states = texts.iter().map(|text| states_of(text)).fold(0, u32::saturating_add);
            let matcher = self.compile(states, |effort| automaton::exactly(&texts, effort))?;
            return self.by_pattern(name, matcher, Rewrite::Constant);
        }
        let terms = values.iter().filter_map(|value| self.index.term(name, value).transpose());
        Ok(set_of(terms.collect::<Result<Vec<_>>>()?))
    }

    /// The text field or keyword a clause about parts of words is for.
    fn of_words(&self, name: &str, clause: &str, kinds: &str) -> Result<()> {
        let is_mapped = || self.constant(name).is_none_or(|constant| constant.is_mapped());
        match self.index.type_of(name)? {
            FieldType::Text | FieldType::Keyword if is_mapped() => Ok(()),
            _ => {
                let why = format!(
                    "Can only use {clause} queries on {kinds} fields - not on [{name}] which is {}",
                    self.told_type(name)
                );
                Err(if self.is_computed(name) { failed_to_create(why) } else { unfit(why) })
            }
        }
    }

    /// A part of a word as it has to be to match indexed ones. For text
    /// Elasticsearch leaves it alone, and `Cop` finds nothing; here it is
    /// put in the case the field's analyzer gives to words.
    pub(super) fn as_indexed(&self, name: &str, text: String) -> Result<String> {
        Ok(match (self.index.type_of(name)?, self.index.mapper.search_analyzer(name)) {
            // Whole texts, as they came.
            (FieldType::Text, _) if !self.index.is_old() && !self.index.in_dictionary(name)? => text,
            (FieldType::Text, Some(analyzer)) if !self.index.is_old() => analyzer.fold(&text),
            (FieldType::Text, _) => text.to_lowercase(),
            (FieldType::Keyword, _) => self.index.keyword(name, text),
            _ => text,
        })
    }

    /// Runs `make` with what one pattern may cost, and accounts for it.
    pub(super) fn compile(
        &self,
        states: u32,
        make: impl FnOnce(&mut Effort) -> Result<Matcher, TooComplex>,
    ) -> Result<Matcher> {
        let mut effort = Effort::new(states).within(self.spent.patterns.get());
        let made = make(&mut effort);
        let patterns = &self.spent.patterns;
        patterns.set(patterns.get().saturating_sub(effort.spent()));
        made.map_err(|TooComplex(why)| failed_to_create(why))
    }

    fn rewrite(&self, options: &Options<'_>) -> Result<Rewrite> {
        Ok(Rewrite::parse(options.text("rewrite")?)?.unwrap_or(Rewrite::Constant))
    }

    pub(super) fn prefix(&self, body: &Value) -> Result<Box<dyn Query>> {
        let (name, value, options) = field_clause("prefix", body, "value", &["case_insensitive", "rewrite"])?;
        let any_case = options.flag("case_insensitive", false)?;
        let rewrite = self.rewrite(&options)?;
        let query = self.lenient_field(name, || {
            let text = scalar_text(value)?;
            let most = self.index.settings.max_prefix_length;
            // It is not a pattern where all documents have the same.
            if text.len() > most && text.encode_utf16().count() > most && self.constant(name).is_none() {
                return Err(failed_to_create(format!(
                    "The length of prefix [{}] used in the Prefix Query request has exceeded the allowed \
                     maximum of [{most}]. This maximum can be set by changing the [index.max_regex_length] \
                     index level setting.",
                    text.encode_utf16().count()
                )));
            }
            self.starting(name, text, any_case, rewrite)
        })?;
        self.finish(&options, query)
    }

    pub(super) fn starting(
        &self,
        name: &str,
        text: String,
        any_case: bool,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        self.starting_with(name, &self.as_indexed(name, text)?, any_case, rewrite)
    }

    /// Words that begin with `text`, which is in the form of indexed ones.
    pub(super) fn starting_with(
        &self,
        name: &str,
        text: &str,
        any_case: bool,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        if let Some(constant) = self.constant(name) {
            return constant.starting(text, any_case);
        }
        self.of_words(name, "prefix", "keyword, text and wildcard")?;
        match self.index.mapper.mapped(name).map(|field| (field.part, field.kind)) {
            Some((Some(part), _)) if !any_case => self.beginning_part(name, part, text),
            // This one is known by its beginnings, across words.
            Some((None, Kind::SearchAsYouType)) if !any_case && text.contains(' ') => {
                self.beginning_part(name, Part::Beginnings(self.index.most_side_by_side(name)), text)
            }
            _ if !any_case && self.index.is_shingle(name, &Value::from(text)) => {
                let most = self.index.shingles(name).map_or(1, |made| made.sizes.max);
                self.beginning_part(name, Part::Shingles(most), text)
            }
            _ => {
                self.whole_words(name, "prefix", text)?;
                self.starting_word(name, text, any_case, rewrite)
            }
        }
    }

    pub(super) fn starting_word(
        &self,
        name: &str,
        text: &str,
        any_case: bool,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        let key = self.index.mapper.keyed(name).map(|keyed| keyed.word("")).unwrap_or_default();
        let matcher = self.compile(states_of(text), |effort| match text.strip_prefix(&key) {
            // The case of the key counts all the same.
            Some(value) if any_case => automaton::any_case(&key, value, true, effort),
            _ => prefix(text, false, effort),
        })?;
        if let Some(field) = self.computed(name) {
            return Ok(self.computed_like(field, matcher, format!("{text}*")));
        }
        self.by_pattern(name, matcher, rewrite)
    }

    pub(super) fn wildcard(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = ["value", "wildcard", "case_insensitive", "rewrite"];
        // The pattern goes by two names.
        let key = match one_field("wildcard", body)?.1 {
            Value::Object(map) if !map.contains_key("value") && map.contains_key("wildcard") => "wildcard",
            _ => "value",
        };
        let (name, value, options) = field_clause("wildcard", body, key, &known)?;
        let any_case = options.flag("case_insensitive", false)?;
        let rewrite = self.rewrite(&options)?;
        let query = self.lenient_field(name, || self.like(name, scalar_text(value)?, any_case, rewrite))?;
        self.finish(&options, query)
    }

    pub(super) fn like(
        &self,
        name: &str,
        pattern: String,
        any_case: bool,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        // A normalizer would change what the pattern says, letter by letter
        // it can be told which are part of it.
        let pattern = outside_of_operators(&pattern, |part| self.as_indexed(name, part))?;
        self.shaped_like(name, &pattern, any_case, rewrite)
    }

    /// Words like a pattern whose letters are in the form of indexed ones.
    pub(super) fn shaped_like(
        &self,
        name: &str,
        pattern: &str,
        any_case: bool,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        // A `?` says nothing about the others.
        if let Some(constant) = self.constant(name).filter(|constant| !constant.is_mapped()) {
            return constant.like(pattern, any_case);
        }
        self.of_words(name, "wildcard", "keyword, text and wildcard")?;
        self.whole_words(name, "wildcard", pattern)?;
        let matcher = self.compile(DEFAULT_STATES, |effort| wildcard(pattern, any_case, effort))?;
        if let Some(field) = self.computed(name) {
            return Ok(self.computed_like(field, matcher, pattern.to_string()));
        }
        self.by_pattern(name, matcher, rewrite)
    }

    /// Refuses what is longer than the index allows, counted as Java does.
    /// `what` ends in a space unless it is empty.
    pub(super) fn not_too_long(&self, text: &str, what: &str, place: &str) -> Result<()> {
        let (length, most) = (text.encode_utf16().count(), self.index.settings.max_regex_length);
        if length > most {
            return Err(failed_to_create(format!(
                "The length of {what}[{length}] used in the {place} has exceeded the allowed maximum of [{most}]. \
                 This maximum can be set by changing the [index.max_regex_length] index level setting."
            )));
        }
        Ok(())
    }

    /// The matcher of a regular expression that is not too long.
    pub(super) fn expression(
        &self,
        pattern: &str,
        flags: Flags,
        any_case: bool,
        states: u32,
    ) -> Result<Matcher> {
        self.compile(states.min(MOST_STATES), |effort| {
            regexp::compile(pattern, flags, any_case, effort).map_err(TooComplex)
        })
    }

    pub(super) fn regexp(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = ["flags", "flags_value", "case_insensitive", "max_determinized_states", "rewrite"];
        let (name, value, options) = field_clause("regexp", body, "value", &known)?;
        if options.has("flags_value") {
            return Err(super::not_yet("[regexp] option [flags_value]"));
        }
        let flags = match options.text("flags")? {
            Some(flags) => {
                Flags::parse(&flags).map_err(|unknown| illegal(format!("Unknown regexp flag [{unknown}]")))?
            }
            None => Flags::ALL,
        };
        let any_case = options.flag("case_insensitive", false)?;
        let states = options.whole("max_determinized_states")?.unwrap_or(DEFAULT_STATES as i32);
        let rewrite = self.rewrite(&options)?;
        let query = self.lenient_field(name, || {
            let pattern = scalar_text(value)?;
            self.not_too_long(&pattern, "regex ", "Regexp Query request")?;
            self.regular(name, &pattern, flags, any_case, states.max(0) as u32, rewrite)
        })?;
        self.finish(&options, query)
    }

    pub(super) fn regular(
        &self,
        name: &str,
        pattern: &str,
        flags: Flags,
        any_case: bool,
        states: u32,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        self.of_words(name, "regexp", "keyword and text")?;
        self.whole_words(name, "regexp", pattern)?;
        let matcher = self.expression(pattern, flags, any_case, states)?;
        if let Some(field) = self.computed(name) {
            return Ok(self.computed_like(field, matcher, format!("/{pattern}/")));
        }
        self.by_pattern(name, matcher, rewrite)
    }

    pub(super) fn fuzzy(&self, body: &Value) -> Result<Box<dyn Query>> {
        let known = ["fuzziness", "prefix_length", "max_expansions", "transpositions", "rewrite"];
        let (name, value, options) = field_clause("fuzzy", body, "value", &known)?;
        let (same, expansions, swaps) = reach_options(&options)?;
        let near = Near {
            fuzziness: match options.get("fuzziness") {
                None => Fuzziness::AUTO,
                some => Fuzziness::parse(some)?,
            },
            same,
            expansions,
            swaps,
            rewrite: Rewrite::parse(options.text("rewrite")?)?,
        };
        let query = self.lenient_field(name, || {
            self.near_word(name, &self.as_indexed(name, scalar_text(value)?)?, &near)
        })?;
        self.finish(&options, query)
    }

    /// Whether words of this field are found by going through its column.
    pub(super) fn is_only_in_column(&self, name: &str) -> Result<bool> {
        Ok(!self.index.is_old() && !self.index.in_dictionary(name)?)
    }

    /// Words near one, for such a field. All of them count, however many
    /// there are, as they are looked up document by document anyway.
    pub(super) fn near_in_column(&self, name: &str, term: Term, reach: Reach) -> Box<dyn Query> {
        self.in_column(name, InColumn::Near(fuzzy::Near { term, reach }))
    }

    /// Words near `text`, which is in the form of indexed ones.
    pub(super) fn near_word(&self, name: &str, text: &str, near: &Near) -> Result<Box<dyn Query>> {
        match self.of_words(name, "fuzzy", "keyword and text") {
            Err(Error::Problem(problem)) if problem.cause.is_some() && !self.is_computed(name) => {
                return Err(failed_to_create(problem.cause.expect("just checked").reason));
            }
            other => other?,
        }
        self.whole_words(name, "fuzzy", text)?;
        let expansions = match near.rewrite {
            Some(Rewrite::TopBlended(most)) => near.expansions.min(most),
            _ => near.expansions,
        };
        let edits = Reach::edits(near.fuzziness.edits(text));
        let reach = Reach { same: near.same, expansions, swaps: near.swaps, ..edits };
        if let Some(constant) = self.constant(name) {
            return Ok(constant.that(|value| reach.takes(text, value)));
        }
        if let Some(field) = self.computed(name) {
            return Ok(self.computed_near(field, text.to_string(), reach));
        }
        let field = self.index.field(name)?.0;
        let term = Term::from_field_text(field, text);
        if self.is_only_in_column(name)? {
            return Ok(self.near_in_column(name, term, reach));
        }
        if let Some(lengths) = self.index.beginnings(name) {
            return match near.rewrite {
                None | Some(Rewrite::TopBlended(_)) => {
                    Ok(self.index.scored(name, self.near_beginning(field, lengths, text, reach)?))
                }
                _ => self.by_pattern(name, self.near_matcher(text, reach)?, Rewrite::Constant),
            };
        }
        let query = Box::new(ScoredFuzzyQuery::new(term, reach, self.splits()));
        match near.rewrite {
            None | Some(Rewrite::TopBlended(_)) => {
                Ok(self.index.scored(name, self.beside_shingles(name, field, query)))
            }
            Some(Rewrite::Constant | Rewrite::ConstantFew | Rewrite::TopConstant(_)) => {
                Ok(ConstantQuery::boxed(query, 1.0))
            }
            Some(Rewrite::Top(_) | Rewrite::Scored) => {
                Err(super::not_yet("[fuzzy] with a [rewrite] that scores every word on its own"))
            }
        }
    }
}

/// How far a word may be from the one asked for, and what it then scores.
#[derive(Clone, Copy)]
pub(super) struct Near {
    pub fuzziness: Fuzziness,
    /// Letters at the beginning that have to be the same.
    pub same: usize,
    pub expansions: usize,
    pub swaps: bool,
    pub rewrite: Option<Rewrite>,
}

/// A pattern with `fold` applied to all of it but its `*`, `?` and what
/// follows a backslash.
pub(super) fn outside_of_operators(pattern: &str, fold: impl Fn(String) -> Result<String>) -> Result<String> {
    let mut out = String::with_capacity(pattern.len());
    let mut literal = String::new();
    let mut letters = pattern.chars();
    while let Some(letter) = letters.next() {
        let operator = match letter {
            '*' | '?' => letter.to_string(),
            '\\' => format!("\\{}", letters.next().map(String::from).unwrap_or_default()),
            letter => {
                literal.push(letter);
                continue;
            }
        };
        out.push_str(&fold(std::mem::take(&mut literal))?);
        out.push_str(&operator);
    }
    out.push_str(&fold(literal)?);
    Ok(out)
}

/// `prefix_length`, `max_expansions` and `transpositions`, which every
/// clause that tolerates typos has.
pub(super) fn reach_options(options: &Options<'_>) -> Result<(usize, usize, bool)> {
    let clause = options.clause;
    let of_fuzzy = clause == "fuzzy";
    let of_string = clause.ends_with("query_string");
    let key = |key: &'static str| if of_string { format!("fuzzy_{key}") } else { key.to_string() };
    let same = options.whole(&key("prefix_length"))?.unwrap_or(0);
    let same = usize::try_from(same).map_err(|_| match of_fuzzy || of_string {
        true => failed_to_create("prefixLength cannot be negative."),
        false => illegal(format!("[{clause}] requires prefix length to be non-negative.")),
    })?;
    let expansions = options.whole(&key("max_expansions"))?.unwrap_or(MAX_EXPANSIONS as i32);
    if expansions <= 0 {
        return Err(match of_fuzzy || of_string {
            true => failed_to_create("maxExpansions must be positive."),
            false => illegal(format!("[{clause}] requires maxExpansions to be positive.")),
        });
    }
    let swaps = options.flag(if of_fuzzy { "transpositions" } else { "fuzzy_transpositions" }, true)?;
    Ok((same, (expansions as usize).min(MOST_EXPANSIONS), swaps))
}

pub(super) fn set_of(terms: Vec<Term>) -> Box<dyn Query> {
    if terms.is_empty() { Box::new(EmptyQuery) } else { Box::new(TermSetQuery::new(terms)) }
}

/// What is wrong with a `terms` lookup nobody took care of.
fn wrong_lookup(lookup: &Map<String, Value>) -> Error {
    let cannot_read =
        |why: String| Problem::bad("x_content_parse_exception", format!("[terms_lookup] {why}")).into();
    let known = ["index", "id", "path", "routing"];
    if let Some((key, _)) = lookup.iter().find(|(key, _)| !known.contains(&key.as_str())) {
        return cannot_read(format!("unknown field [{key}]"));
    }
    let is_wrong = |(_, value): &(&String, &Value)| !value.is_string() && !value.is_null();
    if let Some((key, value)) = lookup.iter().find(is_wrong) {
        return cannot_read(format!("{key} doesn't support values of type: {}", token(value)));
    }
    let is_missing = |key: &&str| lookup.get(*key).is_none_or(Value::is_null);
    let missing: Vec<&str> = ["index", "id", "path"].into_iter().filter(is_missing).collect();
    illegal(format!("Required [{}]", missing.join(", ")))
}
