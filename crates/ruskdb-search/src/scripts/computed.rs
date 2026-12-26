//! The values of runtime fields, made when they are asked for.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Problem, java_text};
use ruskdb_geo::points_in;
use ruskdb_script::{Refusal, Values, java_double};
use ruskdb_split::{FieldScript, MappedField, Reading, Scalar, SourceVectors, read_error};
use serde_json::Value;
use serde_json::value::RawValue;
use tantivy::index::SegmentId;
use tantivy::store::StoreReader;
use tantivy::{DocId, SegmentReader, TantivyDocument};

use super::{Fields, Ready, Run, Splits};
use crate::nested::given::Given;
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// Fields that may lead to each other, each reading the next.
pub(super) const MAX_CHAIN: usize = 5;

/// The runtime fields that a script runs for, one because of the other.
#[derive(Debug, Clone, Default)]
pub(super) struct Chain(Arc<[Box<str>]>);

impl Chain {
    pub fn last(&self) -> Option<&str> {
        self.0.last().map(|name| &**name)
    }

    pub fn to(&self, name: &str) -> Result<Self, String> {
        let is_new = !self.0.iter().any(|known| **known == *name);
        let longer: Arc<[Box<str>]> = self.0.iter().cloned().chain([name.into()]).collect();
        if is_new && longer.len() <= MAX_CHAIN {
            return Ok(Self(longer));
        }
        let why = match is_new {
            true => "Field requires resolving too many dependent fields",
            false => "Cyclic dependency detected while resolving runtime fields",
        };
        Err(format!("{why}: {}", longer.join(" -> ")))
    }
}

/// A runtime field in one request, or another one that a script makes.
#[derive(Clone)]
pub(crate) struct Computed {
    name: Arc<str>,
    is_bounded: bool,
    /// Whether points are wanted as the script has them, and in its order.
    is_exact: bool,
    fields: Arc<Fields>,
    splits: Splits,
    mishap: Mishap,
}

impl PartialEq for Computed {
    fn eq(&self, other: &Self) -> bool {
        (&self.name, self.is_exact) == (&other.name, other.is_exact)
            && Arc::ptr_eq(&self.fields, &other.fields)
    }
}

impl fmt::Debug for Computed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Computed({})", self.name)
    }
}

impl Computed {
    /// None if that is no runtime field.
    pub fn of(name: &str, fields: &Arc<Fields>, occasion: &Occasion) -> Option<Self> {
        fields.mapper.mapped(name)?.runtime.as_ref()?;
        Some(Self { is_exact: false, ..Self::made(name, fields, occasion)? })
    }

    /// The same for a field that had its values made when documents were
    /// indexed, for all that its script gave out. None if it has no script.
    pub fn made(name: &str, fields: &Arc<Fields>, occasion: &Occasion) -> Option<Self> {
        let field = fields.mapper.mapped(name)?;
        match script_of(field) {
            Some(script) => fields.announce(&script.script, &occasion.mishap),
            None => {
                field.runtime.as_ref()?;
                if fields.level.is_some() || fields.mapper.is_shared(name) {
                    // The source is in the documents around, or has only a
                    // mark for the vector whose name this goes by.
                    occasion.mishap.expect_scripts();
                }
            }
        }
        let (fields, splits, mishap) = (fields.clone(), occasion.splits.clone(), occasion.mishap.clone());
        Some(Self { name: name.into(), is_bounded: true, is_exact: true, fields, splits, mishap })
    }

    /// The same with its points as they were made.
    pub fn unrounded(self) -> Self {
        Self { is_exact: true, ..self }
    }

    /// The same for a query, in which scripts may take their time.
    pub fn unbounded(self) -> Self {
        Self { is_bounded: false, ..self }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn mishap(&self) -> &Mishap {
        &self.mishap
    }

    pub fn field(&self) -> &MappedField {
        self.fields.mapper.mapped(&self.name).expect("looked up when this was made")
    }

    /// The field in the documents of a segment.
    pub fn on(&self, segment: &SegmentReader) -> Reader {
        let chain = Chain::default().to(&self.name).expect("one is not too many");
        let (fields, splits) = (&self.fields, &self.splits);
        let reader = Reader::new(fields, self.field(), segment, splits, &self.mishap, chain, self.is_bounded);
        Reader { is_exact: self.is_exact, ..reader }
    }
}

fn script_of(field: &MappedField) -> Option<&FieldScript> {
    match &field.runtime {
        Some(runtime) => runtime.script.as_ref(),
        None => field.script.as_deref(),
    }
}

/// Finds the values of such a field in one document after the other.
pub(crate) struct Reader {
    from: From,
    /// Whether they are only made in searches. Then they are in ascending
    /// order, and not in that of the script.
    is_runtime: bool,
    is_exact: bool,
    reading: Reading,
    mishap: Mishap,
    segment: SegmentId,
}

enum From {
    Script { run: Run, script: FieldScript, emitted: Values },
    Source(Source),
}

/// What documents have under the name of a field.
struct Source {
    fields: Arc<Fields>,
    path: String,
    segment: SegmentReader,
    store: Option<StoreReader>,
    /// Instead of that for nested objects.
    given: Option<Given>,
    vectors: Option<Arc<SourceVectors>>,
    splits: Splits,
    pace: Pace,
}

/// Blocks of stored documents that are at hand.
const STORE_BLOCKS: usize = 2;

impl Reader {
    pub(super) fn new(
        fields: &Arc<Fields>,
        field: &MappedField,
        segment: &SegmentReader,
        splits: &Splits,
        mishap: &Mishap,
        chain: Chain,
        is_bounded: bool,
    ) -> Self {
        let from = match script_of(field).cloned() {
            Some(script) => {
                // One that makes several fields goes by their common name.
                let own = script.member.as_ref().map_or(0, |member| member.len() + 1);
                let name = &field.name[..field.name.len() - own];
                let run = Ready::of_field(&script, name, is_bounded, fields, splits, mishap);
                let run = run.run(Some(segment), chain);
                From::Script { run, script, emitted: Values::default() }
            }
            None => From::Source(Source {
                fields: fields.clone(),
                path: field.name.clone(),
                segment: segment.clone(),
                store: None,
                given: None,
                vectors: None,
                splits: splits.clone(),
                pace: Pace::new(),
            }),
        };
        Self {
            from,
            is_runtime: field.runtime.is_some(),
            is_exact: false,
            reading: field.reading().clone(),
            mishap: mishap.clone(),
            segment: segment.segment_id(),
        }
    }

    /// The values of a document. None once the work on the request is over,
    /// be it because they could not be found out.
    pub fn values(&mut self, doc: DocId) -> Option<Vec<Scalar>> {
        let values = self.attempt(doc);
        let values =
            values.and_then(|made| made.map_err(|refusal| self.mishap.set(Problem::from(refusal))).ok());
        if values.is_none() && self.is_over() {
            self.mishap.miss(self.segment, doc);
        }
        values
    }

    /// The same for somebody who does something about an error.
    pub fn attempt(&mut self, doc: DocId) -> Option<Result<Vec<Scalar>, Refusal>> {
        let mut values = match &mut self.from {
            From::Script { run, script, emitted } => {
                match made(run, script, emitted, self.is_runtime, &self.reading, doc)? {
                    Ok(values) => values,
                    // Nothing of it is in the index, whatever it gave out before.
                    Err(_) if script.continues && !self.is_runtime => Vec::new(),
                    Err(refusal) => return Some(Err(refusal)),
                }
            }
            From::Source(source) => {
                source.pace.step(&self.mishap);
                // Any source may take longer than all before it.
                if self.mishap.is_due() {
                    return None;
                }
                let found = source.values(doc, &self.reading);
                found.map_err(|error| self.mishap.set(unreadable(error))).ok()?
            }
        };
        if self.reading.field_type == FieldType::Point {
            if self.is_exact {
                return Some(Ok(values));
            }
            if let Err(why) = round(&mut values) {
                return Some(Err(Refusal::Because(why)));
            }
        }
        if self.is_runtime || self.reading.field_type == FieldType::Boolean {
            values.sort_unstable_by(Scalar::order);
        }
        Some(Ok(values))
    }

    pub fn is_over(&self) -> bool {
        self.mishap.is_set()
    }

    pub fn mishap(&self) -> &Mishap {
        &self.mishap
    }

    /// Gives back what this thread holds for it.
    pub fn rest(&self) {
        if let From::Script { run, .. } = &self.from {
            run.rest();
        }
    }
}

/// Makes of points what an index would have.
fn round(values: &mut [Scalar]) -> Result<(), String> {
    for value in values {
        if let Scalar::Point(point) = value {
            *point = point.rounded()?;
        }
    }
    Ok(())
}

fn unreadable(error: Error) -> Problem {
    match error {
        Error::Problem(problem) => *problem,
        other => Problem::new(500, "exception", other.to_string()),
    }
}

/// What a script says the values are. The ones it has given out before it
/// failed are good if it may fail and `is_runtime`.
fn made(
    run: &mut Run,
    script: &FieldScript,
    emitted: &mut Values,
    is_runtime: bool,
    reading: &Reading,
    doc: DocId,
) -> Option<Result<Vec<Scalar>, Refusal>> {
    let mut values = Vec::new();
    let result = match &script.member {
        Some(member) => run.attempt(doc, |env| {
            env.run_composite(|name, value| {
                if name == member {
                    values.extend(fitting(reading, &value));
                }
            })
        })?,
        None => run.attempt(doc, |env| env.run_field(emitted))?,
    };
    match result {
        // Told to stop, it fails too.
        Err(_) if run.is_over() => return None,
        Err(error) if !(script.continues && is_runtime) => return Some(Err(error.into())),
        _ => {}
    }
    if script.member.is_some() {
        return Some(Ok(values));
    }
    Some(Ok(reading.emitted(emitted)))
}

/// A value as the field has it. What does not fit is not there.
fn fitting(reading: &Reading, value: &Value) -> Option<Scalar> {
    match (reading.field_type, value) {
        (_, Value::Null) => None,
        (FieldType::Keyword, Value::Number(n)) => Some(Scalar::Text(number_text(&n.to_string()))),
        (FieldType::Keyword, value) => Some(Scalar::Text(java_text(value))),
        (FieldType::Boolean, Value::String(text)) if text.is_empty() => None,
        _ => reading.read(value).ok().flatten(),
    }
}

impl Source {
    fn values(&mut self, doc: DocId, reading: &Reading) -> Result<Vec<Scalar>, Error> {
        let mut values = Vec::new();
        if let Some(level) = self.fields.level {
            let given = match &mut self.given {
                Some(given) => given,
                None => self.given.insert(self.splits.given(level, self.segment.segment_id())?),
            };
            let object = given.of(doc, false)?.to_string();
            collect(&object, &self.path, reading, &mut values).map_err(Error::internal)?;
            return Ok(values);
        }
        let store = match &self.store {
            Some(store) => store,
            None => self.store.insert(self.segment.get_store_reader(STORE_BLOCKS).map_err(read_error)?),
        };
        let stored: TantivyDocument = store.get(doc).map_err(read_error)?;
        let (mapper, splits, id) = (&self.fields.mapper, &self.splits, self.segment.segment_id());
        let open = || splits.vectors(id, &mut self.vectors);
        if let Some(source) = mapper.source_of(&stored, doc, |name| mapper.is_shared(name), open)? {
            collect(&source, &self.path, reading, &mut values).map_err(Error::internal)?;
        }
        Ok(values)
    }
}

/// A number the way Java writes it: a whole one with all its digits, however
/// many, others as a double.
pub(crate) fn number_text(number: &str) -> String {
    match number.parse() {
        Ok(double) if number.contains(['.', 'e', 'E']) => java_double(double),
        _ if number == "-0" => "0".into(),
        _ => number.into(),
    }
}

/// The values that are at `path`, which may lead through lists. Of what lies
/// beside it nothing is made, and numbers are taken as they are written.
fn collect(source: &str, path: &str, reading: &Reading, out: &mut Vec<Scalar>) -> serde_json::Result<()> {
    let first = source.trim_start().as_bytes().first();
    match first {
        // A list may be a point, and so may be an object.
        _ if path.is_empty() && reading.field_type == FieldType::Point => {
            let value: Value = serde_json::from_str(source)?;
            out.extend(points_in(&value).flatten().filter_map(|point| fitting(reading, point)));
        }
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(source)?;
            for item in items {
                collect(item.get(), path, reading, out)?;
            }
        }
        Some(b'{') if path.is_empty() => {}
        // Any number of the parts may be one name with dots in it.
        Some(b'{') => {
            let object: BTreeMap<String, &RawValue> = serde_json::from_str(source)?;
            let ends = path.match_indices('.').map(|(at, _)| at).chain([path.len()]);
            for end in ends {
                if let Some(inner) = object.get(&path[..end]) {
                    collect(inner.get(), path.get(end + 1..).unwrap_or_default(), reading, out)?;
                }
            }
        }
        Some(b'-' | b'0'..=b'9') if path.is_empty() && reading.field_type == FieldType::Keyword => {
            out.push(Scalar::Text(number_text(source.trim())));
        }
        _ if path.is_empty() => out.extend(fitting(reading, &serde_json::from_str(source)?)),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_java_writes_them() {
        let texts = [
            ("7", "7"),
            ("-0", "0"),
            ("-0.0", "-0.0"),
            ("1.10", "1.1"),
            ("1e7", "1.0E7"),
            ("0.0001", "1.0E-4"),
            ("12345678.9", "1.23456789E7"),
            ("-123456789012345678901234567890", "-123456789012345678901234567890"),
        ];
        for (number, text) in texts {
            assert_eq!(number_text(number), text);
        }
    }

    #[test]
    fn fields_may_not_go_round_in_circles() {
        let chain = |names: &[&str]| names.iter().try_fold(Chain::default(), |chain, name| chain.to(name));
        assert!(chain(&["a", "b", "c", "d", "e"]).is_ok());
        let why = chain(&["a", "b", "a"]).unwrap_err();
        assert_eq!(why, "Cyclic dependency detected while resolving runtime fields: a -> b -> a");
        let why = chain(&["a", "b", "c", "d", "e", "f"]).unwrap_err();
        assert!(why.starts_with("Field requires resolving too many dependent fields: a -> b"), "{why}");
    }
}
