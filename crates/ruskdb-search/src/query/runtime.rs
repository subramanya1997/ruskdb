//! Clauses on runtime fields. The values of every document that no other
//! clause leaves out are made and looked at.

use std::fmt;
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Problem, Result};
use ruskdb_split::Scalar;
use serde_json::Value;
use tantivy::query::{EmptyQuery, EnableScoring, Explanation, Query, Weight};
use tantivy::{DocId, Score, SegmentReader};

use super::automaton::Matcher;
use super::constant::ConstantQuery;
use super::judged::{Judge, JudgedWeight, Judging};
use super::options::{scalar_text, uncreated};
use super::{Building, dates};
use crate::fuzzy::{Reach, edit_distance};
use crate::scripts::{Computed, Reader};

#[derive(Debug, Clone)]
pub(crate) struct RuntimeQuery {
    field: Computed,
    test: Arc<Test>,
    /// What is looked for, as explanations have it.
    words: Arc<str>,
}

/// What one of the values of a document has to be like.
#[derive(Debug)]
enum Test {
    Anything,
    Within(Bound<Scalar>, Bound<Scalar>),
    /// In ascending order.
    OneOf(Vec<Scalar>),
    Like(Matcher),
    Near(String, Reach),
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
            (Test::Near(word, reach), Scalar::Text(text)) => is_near(word, text, reach),
            _ => false,
        }
    }
}

/// Whether so few edits lead from one word to the other.
fn is_near(word: &str, text: &str, reach: &Reach) -> bool {
    let edits = usize::from(reach.edits);
    // The beginning has to be the same, letter by letter.
    let start = |text: &str| text.char_indices().nth(reach.same).map_or(text.len(), |(at, _)| at);
    let ((same, word), (start, text)) = (word.split_at(start(word)), text.split_at(start(text)));
    // Texts that are much longer are not worth a look at their letters.
    let most = word.chars().count() + edits;
    if same != start || text.chars().take(most + 1).count() > most {
        return false;
    }
    if reach.swaps { edit_distance(word, text) <= edits } else { distance(word, text) <= edits }
}

/// Edits from one word to the other, where a swap is two of them.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut line: Vec<usize> = (0..=b.len()).collect();
    for (i, letter) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut line[0], i + 1);
        for (j, other) in b.iter().enumerate() {
            let changed = diagonal + usize::from(letter != *other);
            diagonal = line[j + 1];
            line[j + 1] = changed.min(line[j] + 1).min(diagonal + 1);
        }
    }
    line[b.len()]
}

impl RuntimeQuery {
    fn boxed(field: Computed, test: Test, words: String) -> Box<dyn Query> {
        let words = format!("{}:{words}", field.name()).into();
        ConstantQuery::boxed(Box::new(Self { field, test: test.into(), words }), 1.0)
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
        Ok(Box::new(JudgedWeight(self.clone())))
    }
}

impl Judging for RuntimeQuery {
    type Judge = Asking;

    fn on(&self, segment: &SegmentReader) -> Self::Judge {
        Asking { values: self.field.on(segment), test: self.test.clone() }
    }
}

/// The documents of a segment being looked at.
pub(super) struct Asking {
    values: Reader,
    test: Arc<Test>,
}

impl Judge for Asking {
    fn accepts(&mut self, doc: DocId) -> bool {
        self.values.values(doc).is_some_and(|values| values.iter().any(|value| self.test.accepts(value)))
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
        Scalar::Binary(_) | Scalar::Point(_) | Scalar::Range(_) => String::new(),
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
            FieldType::Keyword => Ok(Some(Scalar::Text(scalar_text(value)?))),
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
        Ok(RuntimeQuery::boxed(field, Test::OneOf(vec![wanted]), words))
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
        wanted.dedup();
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
            let text = Scalar::Text(scalar_text(value)?);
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
            _ => "Long",
        };
        RuntimeQuery::boxed(field, Test::Anything, format!("{kind}ScriptFieldExistsQuery"))
    }

    pub(super) fn computed_like(&self, field: Computed, matcher: Matcher, words: String) -> Box<dyn Query> {
        RuntimeQuery::boxed(field, Test::Like(matcher), words)
    }

    pub(super) fn computed_near(&self, field: Computed, word: String, reach: Reach) -> Box<dyn Query> {
        let words = format!("{word}~{}", reach.edits);
        RuntimeQuery::boxed(field, Test::Near(word, reach), words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_near_each_other() {
        let near = |word: &str, text: &str, edits: u8, same: usize, swaps: bool| {
            is_near(word, text, &Reach { same, swaps, ..Reach::edits(edits) })
        };
        assert!(near("valve", "vlave", 1, 0, true));
        assert!(!near("valve", "vlave", 1, 0, false));
        assert!(near("valve", "vlave", 2, 0, false));
        assert!(near("valve", "valves", 1, 5, true));
        assert!(!near("valve", "halve", 1, 1, true));
        assert!(!near("a", &"b".repeat(100_000), 2, 0, true));
        assert!(near("né", "ne", 1, 1, false));
        assert_eq!(distance("pipe", "pump"), 3);
        assert_eq!(distance("", "abc"), 3);
    }
}
