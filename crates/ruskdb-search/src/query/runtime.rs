//! Clauses on runtime fields. The values of every document that no other
//! clause leaves out are made and looked at.

use std::fmt;
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Problem, Result};
use ruskdb_geo::Area;
use ruskdb_split::Scalar;
use serde_json::Value;
use tantivy::query::{EmptyQuery, EnableScoring, Explanation, Query, Weight};
use tantivy::{DocId, Score, SegmentReader, Term};

use super::automaton::Matcher;
use super::constant::ConstantQuery;
use super::options::{scalar_text, uncreated};
use super::positions::{TooMany, Wanted};
use super::two_steps::{Judge, Judged, Judging, SteppingWeight};
use super::{Building, dates};
use crate::fuzzy::{Near, Reach};
use crate::geo::{self, Effort};
use crate::scripts::{Computed, Reader, number_text};

#[derive(Debug, Clone)]
pub(crate) struct RuntimeQuery {
    field: Computed,
    test: Arc<Test>,
    /// What is looked for, as explanations have it.
    words: Arc<str>,
}

/// What one of the values of a document has to be like, unless it is said
/// that all of them have to be.
#[derive(Debug)]
enum Test {
    Anything,
    Within(Bound<Scalar>, Bound<Scalar>),
    /// In ascending order.
    OneOf(Vec<Scalar>),
    Like(Arc<Matcher>),
    Near(Near),
    In(Box<Area>, geo::Wanted),
    /// None is in the area, but there are some.
    Outside(Box<Area>),
}

impl Test {
    fn accepts(&self, value: &Scalar) -> bool {
        match (self, value) {
            (Test::Anything, _) => true,
            (Test::OneOf(wanted), value) => wanted.binary_search_by(|one| one.order(value)).is_ok(),
            (Test::Within(lower, upper), value) => {
                (match lower {
                    Bound::Included(least) => value.order(least).is_ge(),
                    Bound::Excluded(below) => value.order(below).is_gt(),
                    Bound::Unbounded => true,
                }) && match upper {
                    Bound::Included(most) => value.order(most).is_le(),
                    Bound::Excluded(above) => value.order(above).is_lt(),
                    Bound::Unbounded => true,
                }
            }
            (Test::Like(matcher), Scalar::Text(text)) => matcher.matches(text),
            (Test::Near(near), Scalar::Text(text)) => near.takes(text),
            _ => false,
        }
    }

    fn accepts_points(&self, values: &[Scalar], effort: &mut Effort) -> Option<bool> {
        let mut held = values.iter().filter_map(|value| match value {
            Scalar::Point(point) => Some(point.held()),
            _ => None,
        });
        let (area, wanted) = match self {
            Test::In(area, wanted) => (area, wanted),
            Test::Outside(area) => (area, &geo::Wanted::Any),
            _ => return None,
        };
        Some(match wanted {
            geo::Wanted::These(places) => {
                let mut held: Vec<i64> = held.collect();
                held.sort_unstable();
                places.iter().all(|place| held.binary_search(place).is_ok())
            }
            geo::Wanted::Every => !values.is_empty() && held.all(|held| area.look(held, effort) == Ok(true)),
            geo::Wanted::Any => {
                let is_in = held.any(|held| area.look(held, effort) == Ok(true));
                !values.is_empty() && is_in != matches!(self, Test::Outside(_))
            }
        })
    }
}

impl RuntimeQuery {
    fn boxed(field: Computed, test: Test, words: String) -> Box<dyn Query> {
        let words = format!("{}:{words}", field.name()).into();
        ConstantQuery::boxed(Box::new(Self { field, test: test.into(), words }), 1.0)
    }

    pub fn field(&self) -> &str {
        self.field.name()
    }

    /// The words that are looked for, if it is that.
    pub(super) fn wanted(&self) -> Option<Wanted> {
        let field = self.field.field().field;
        let word = |value: &Scalar| match value {
            Scalar::Text(text) => text.clone(),
            _ => String::new(),
        };
        if self.field.field().field_type != FieldType::Keyword {
            return None;
        }
        Some(match &*self.test {
            Test::Anything | Test::In(..) | Test::Outside(_) => return None,
            Test::OneOf(all) => {
                Wanted::These(all.iter().map(|one| Term::from_field_text(field, &word(one))).collect())
            }
            Test::Within(lower, upper) => Wanted::Between {
                field,
                lower: lower.as_ref().map(word),
                upper: upper.as_ref().map(word),
                most: usize::MAX,
            },
            Test::Like(matcher) => Wanted::Like {
                field,
                matcher: matcher.clone(),
                most: usize::MAX,
                too_many: TooMany::KeepFirst,
            },
            Test::Near(near) => Wanted::Near(near.clone()),
        })
    }

    /// Why a document has the score it has.
    pub fn explain(&self, score: Score) -> Explanation {
        let boost = if score == 1.0 { String::new() } else { format!("^{score:?}") };
        if matches!(*self.test, Test::Anything) {
            return Explanation::new_with_string(format!("ConstantScore({self}){boost}"), score);
        }
        let mut product = Explanation::new("boost * runtime_field_score", score);
        product.add_const("boost", score);
        product.add_const("runtime_field_score is always 1", 1.0);
        let mut explanation = Explanation::new_with_string(format!("{self}{boost}"), score);
        explanation.add_detail(product);
        explanation
    }
}

impl fmt::Display for RuntimeQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.words)
    }
}

impl Query for RuntimeQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(SteppingWeight(Judged(self.clone()))))
    }
}

impl Judging for RuntimeQuery {
    type Judge = Asking;

    fn on(&self, segment: &SegmentReader) -> Self::Judge {
        let effort = Effort::new(self.field.mishap());
        Asking { values: self.field.on(segment), test: self.test.clone(), effort }
    }
}

/// The documents of a segment being looked at.
pub(super) struct Asking {
    values: Reader,
    test: Arc<Test>,
    effort: Effort,
}

impl Judge for Asking {
    fn accepts(&mut self, doc: DocId) -> bool {
        let Some(values) = self.values.values(doc) else { return false };
        let of_points = self.test.accepts_points(&values, &mut self.effort);
        of_points.unwrap_or_else(|| values.iter().any(|value| self.test.accepts(value)))
    }

    fn is_over(&self) -> bool {
        self.values.is_over()
    }
}

/// The error for a value that no field of the type can have.
fn cannot_be(why: String) -> Error {
    let is_number = why.starts_with("For input string");
    uncreated(Problem::bad(
        if is_number { "number_format_exception" } else { "illegal_argument_exception" },
        why,
    ))
}

/// A value as the reference writes it.
fn written(value: &Scalar) -> String {
    match value {
        Scalar::Text(text) => text.clone(),
        Scalar::Long(n) => n.to_string(),
        Scalar::UnsignedLong(n) => n.to_string(),
        Scalar::Double(n) => format!("{n:?}"),
        Scalar::Boolean(flag) => flag.to_string(),
        Scalar::Date(nanos) => nanos.div_euclid(1_000_000).to_string(),
        Scalar::Ip(ip) => ruskdb_split::ip_text(*ip),
        Scalar::Binary(_) | Scalar::Point(_) | Scalar::Place(_) | Scalar::Shape(_) | Scalar::Range(_) => {
            String::new()
        }
    }
}

/// A value as the word that a runtime field makes of it.
fn word_of(value: &Value) -> Result<String> {
    match value {
        Value::Number(number) => Ok(number_text(&number.to_string())),
        other => scalar_text(other),
    }
}

impl Building<'_> {
    /// The runtime field of this name, if it is one.
    pub(super) fn computed(&self, name: &str) -> Option<Computed> {
        Computed::of(name, self.index.fields(), self.occasion).map(Computed::unbounded)
    }

    /// What `value` stands for in a runtime field, if any document can have
    /// it.
    fn computed_value(&self, field: &Computed, value: &Value) -> Result<Option<Scalar>> {
        let mapped = field.field();
        match mapped.field_type {
            FieldType::Keyword => Ok(Some(Scalar::Text(word_of(value)?))),
            // One moment, be it the first of a day.
            FieldType::Date => {
                let moment = dates::moment(mapped, value, self.now).map_err(|error| match error {
                    Error::Problem(why) => {
                        let mut why = *why;
                        uncreated(why.cause.take().map_or(why, |cause| *cause))
                    }
                    other => other,
                })?;
                Ok(moment.map(|count| Scalar::Date(mapped.reading().date_of_count(count))))
            }
            _ => mapped.wanted(value).map_err(cannot_be),
        }
    }

    pub(super) fn computed_term(&self, field: Computed, value: &Value) -> Result<Box<dyn Query>> {
        let Some(wanted) = self.computed_value(&field, value)? else { return Ok(Box::new(EmptyQuery)) };
        let words = written(&wanted);
        // Zero is the same number with either sign, though not in a set.
        let wanted = match wanted {
            Scalar::Double(0.0) => vec![Scalar::Double(-0.0), Scalar::Double(0.0)],
            wanted => vec![wanted],
        };
        Ok(RuntimeQuery::boxed(field, Test::OneOf(wanted), words))
    }

    pub(super) fn computed_terms(&self, field: Computed, values: &[Value]) -> Result<Box<dyn Query>> {
        let mut wanted = Vec::with_capacity(values.len());
        for value in values {
            wanted.extend(self.computed_value(&field, value)?);
        }
        if wanted.is_empty() {
            return Ok(Box::new(EmptyQuery));
        }
        wanted.sort_unstable_by(Scalar::order);
        wanted.dedup_by(|a, b| a.order(b).is_eq());
        let words: Vec<String> = wanted.iter().map(written).collect();
        Ok(RuntimeQuery::boxed(field, Test::OneOf(wanted), format!("[{}]", words.join(", "))))
    }

    /// Values from `lower` to `upper`, which are no dates.
    pub(super) fn computed_between(
        &self,
        field: Computed,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
    ) -> Result<Box<dyn Query>> {
        let mapped = field.field();
        let bound = |bound: Bound<&Value>, is_upper: bool| -> Result<Option<Bound<Scalar>>> {
            let (value, included) = match bound {
                Bound::Unbounded => return Ok(Some(Bound::Unbounded)),
                Bound::Included(value) => (value, true),
                Bound::Excluded(value) => (value, false),
            };
            if mapped.field_type != FieldType::Keyword {
                let bound = mapped.bound(value, included, is_upper);
                return bound.map_err(cannot_be);
            }
            let text = Scalar::Text(word_of(value)?);
            Ok(Some(if included { Bound::Included(text) } else { Bound::Excluded(text) }))
        };
        Ok(match (bound(lower, false)?, bound(upper, true)?) {
            (Some(lower), Some(upper)) => self.computed_within(field, lower, upper),
            _ => Box::new(EmptyQuery),
        })
    }

    pub(super) fn computed_within(
        &self,
        field: Computed,
        lower: Bound<Scalar>,
        upper: Bound<Scalar>,
    ) -> Box<dyn Query> {
        let ends = match field.field().field_type {
            FieldType::Long | FieldType::Date => [i64::MIN.to_string(), i64::MAX.to_string()],
            FieldType::Double => ["-Infinity".into(), "Infinity".into()],
            _ => ["*".into(), "*".into()],
        };
        let [first, last] = ends;
        let from = match &lower {
            Bound::Included(value) => format!("[{}", written(value)),
            Bound::Excluded(value) => format!("{{{}", written(value)),
            Bound::Unbounded => format!("[{first}"),
        };
        let to = match &upper {
            Bound::Included(value) => format!("{}]", written(value)),
            Bound::Excluded(value) => format!("{}}}", written(value)),
            Bound::Unbounded => format!("{last}]"),
        };
        RuntimeQuery::boxed(field, Test::Within(lower, upper), format!("{from} TO {to}"))
    }

    /// Documents with any value in a field.
    pub(super) fn computed_anything(&self, field: Computed) -> Box<dyn Query> {
        let kind = match field.field().field_type {
            FieldType::Keyword => "String",
            FieldType::Double => "Double",
            FieldType::Boolean => "Boolean",
            FieldType::Ip => "Ip",
            FieldType::Point => "GeoPoint",
            _ => "Long",
        };
        // Even points that are not on the earth.
        RuntimeQuery::boxed(field.unrounded(), Test::Anything, format!("{kind}ScriptFieldExistsQuery"))
    }

    pub(super) fn computed_like(&self, field: Computed, matcher: Matcher, words: String) -> Box<dyn Query> {
        RuntimeQuery::boxed(field, Test::Like(matcher.into()), words)
    }

    /// Documents with points in an area, all of them or only one.
    pub(super) fn computed_in(&self, field: Computed, area: Area, wanted: geo::Wanted) -> Box<dyn Query> {
        let test = Test::In(area.into(), wanted);
        RuntimeQuery::boxed(field, test, "GeoPointScriptFieldGeoShapeQuery".into())
    }

    /// Documents with points, none of which is in an area.
    pub(super) fn computed_outside(&self, field: Computed, area: Area) -> Box<dyn Query> {
        let test = Test::Outside(area.into());
        RuntimeQuery::boxed(field, test, "GeoPointScriptFieldGeoShapeQuery".into())
    }

    pub(super) fn computed_near(&self, field: Computed, word: String, reach: Reach) -> Box<dyn Query> {
        let words = format!("{word}~{}", reach.edits);
        let term = Term::from_field_text(field.field().field, &word);
        RuntimeQuery::boxed(field, Test::Near(Near { term, reach }), words)
    }
}
