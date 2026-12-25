//! The values of runtime fields, made when they are asked for.

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Problem, java_text};
use ruskdb_script::{Refusal, Values};
use ruskdb_split::{FieldScript, MappedField, Reading, Scalar, parse_ip, read_error};
use serde_json::Value;
use tantivy::store::StoreReader;
use tantivy::{DocId, SegmentReader, TantivyDocument};

use super::{Fields, Ready, Run};
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// Fields that may lead to each other, each reading the next.
pub(super) const MAX_CHAIN: usize = 5;

/// The runtime fields that a script runs for, one because of the other.
#[derive(Debug, Clone, Default)]
pub(super) struct Chain(Arc<[Box<str>]>);

impl Chain {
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

/// A runtime field in one request.
#[derive(Clone)]
pub(crate) struct Computed {
    name: Arc<str>,
    is_bounded: bool,
    fields: Arc<Fields>,
    mishap: Mishap,
}

impl PartialEq for Computed {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.fields, &other.fields)
    }
}

impl fmt::Debug for Computed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Computed({})", self.name)
    }
}

impl Computed {
    /// None if that is no runtime field.
    pub fn of(name: &str, fields: &Arc<Fields>, mishap: &Mishap) -> Option<Self> {
        let runtime = fields.mapper.mapped(name)?.runtime.as_ref()?;
        if let Some(script) = &runtime.script {
            fields.announce(&script.script, mishap);
        }
        let (fields, mishap) = (fields.clone(), mishap.clone());
        Some(Self { name: name.into(), is_bounded: true, fields, mishap })
    }

    /// The same for a query, in which scripts may take their time.
    pub fn unbounded(self) -> Self {
        Self { is_bounded: false, ..self }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn field(&self) -> &MappedField {
        self.fields.mapper.mapped(&self.name).expect("looked up when this was made")
    }

    /// The field in the documents of a segment.
    pub fn on(&self, segment: &SegmentReader) -> Reader {
        let chain = Chain::default().to(&self.name).expect("one is not too many");
        Reader::new(&self.fields, self.field(), segment, &self.mishap, chain, self.is_bounded)
    }
}

/// Finds the values of a runtime field in one document after the other.
pub(crate) struct Reader {
    from: From,
    reading: Reading,
    mishap: Mishap,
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
    pace: Pace,
}

/// Blocks of stored documents that are at hand.
const STORE_BLOCKS: usize = 2;

impl Reader {
    pub(super) fn new(
        fields: &Arc<Fields>,
        field: &MappedField,
        segment: &SegmentReader,
        mishap: &Mishap,
        chain: Chain,
        is_bounded: bool,
    ) -> Self {
        let from = match field.runtime.as_ref().and_then(|runtime| runtime.script.clone()) {
            Some(script) => {
                // One that makes several fields goes by their common name.
                let own = script.member.as_ref().map_or(0, |member| member.len() + 1);
                let name = &field.name[..field.name.len() - own];
                let run = Ready::of_field(&script, name, is_bounded, fields, mishap).run(segment, chain);
                From::Script { run, script, emitted: Values::default() }
            }
            None => From::Source(Source {
                fields: fields.clone(),
                path: field.name.clone(),
                segment: segment.clone(),
                store: None,
                pace: Pace::new(),
            }),
        };
        Self { from, reading: field.reading().clone(), mishap: mishap.clone() }
    }

    /// The values of a document in ascending order. None once the work on
    /// the request is over, be it because they could not be found out.
    pub fn values(&mut self, doc: DocId) -> Option<Vec<Scalar>> {
        let values = self.attempt(doc)?;
        values.map_err(|refusal| self.mishap.set(problem(refusal))).ok()
    }

    /// The same for somebody who does something about an error.
    pub fn attempt(&mut self, doc: DocId) -> Option<Result<Vec<Scalar>, Refusal>> {
        let mut values = match &mut self.from {
            From::Script { run, script, emitted } => match made(run, script, emitted, &self.reading, doc)? {
                Ok(values) => values,
                Err(refusal) => return Some(Err(refusal)),
            },
            From::Source(source) => {
                source.pace.step(&self.mishap);
                if self.mishap.is_set() {
                    return None;
                }
                let found = source.values(doc, &self.reading);
                found.map_err(|error| self.mishap.set(unreadable(error))).ok()?
            }
        };
        values.sort_unstable_by(order);
        Some(Ok(values))
    }

    pub fn is_over(&self) -> bool {
        self.mishap.is_set()
    }

    /// Gives back what this thread holds for it.
    pub fn rest(&self) {
        if let From::Script { run, .. } = &self.from {
            run.rest();
        }
    }
}

pub(crate) fn problem(refusal: Refusal) -> Problem {
    match refusal {
        Refusal::Because(why) => Problem::bad("illegal_argument_exception", why),
        Refusal::Script(error) => Problem::from(error),
    }
}

fn unreadable(error: Error) -> Problem {
    match error {
        Error::Problem(problem) => *problem,
        other => Problem::new(500, "exception", other.to_string()),
    }
}

/// What a script says the values are.
fn made(
    run: &mut Run,
    script: &FieldScript,
    emitted: &mut Values,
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
        Err(error) if !script.continues => return Some(Err(error.into())),
        _ => {}
    }
    if script.member.is_some() {
        return Some(Ok(values));
    }
    let days = |millis: &i64| {
        millis.checked_mul(1_000_000).map(Scalar::Date).ok_or_else(|| {
            Refusal::Because(format!("date [{millis}] is out of range: the years 1678 to 2261 are supported"))
        })
    };
    Some(Ok(match reading.field_type {
        FieldType::Boolean => emitted.longs().iter().map(|flag| Scalar::Boolean(*flag != 0)).collect(),
        FieldType::Double => emitted.doubles().iter().copied().map(Scalar::Double).collect(),
        FieldType::Long => emitted.longs().iter().copied().map(Scalar::Long).collect(),
        FieldType::Date => match emitted.longs().iter().map(days).collect() {
            Ok(dates) => dates,
            Err(refusal) => return Some(Err(refusal)),
        },
        FieldType::Ip => emitted.strings().filter_map(|ip| parse_ip(&ip)).map(Scalar::Ip).collect(),
        _ => emitted.strings().map(|text| Scalar::Text(text.into_owned())).collect(),
    }))
}

/// A value as the field has it. What does not fit is not there.
fn fitting(reading: &Reading, value: &Value) -> Option<Scalar> {
    match (reading.field_type, value) {
        (_, Value::Null) => None,
        (FieldType::Keyword, value) => Some(Scalar::Text(java_text(value))),
        (FieldType::Boolean, Value::String(text)) if text.is_empty() => None,
        _ => reading.read(value).ok().flatten(),
    }
}

impl Source {
    fn values(&mut self, doc: DocId, reading: &Reading) -> Result<Vec<Scalar>, Error> {
        let store = match &self.store {
            Some(store) => store,
            None => self.store.insert(self.segment.get_store_reader(STORE_BLOCKS).map_err(read_error)?),
        };
        let stored: TantivyDocument = store.get(doc).map_err(read_error)?;
        let mut values = Vec::new();
        if let Some(source) = self.fields.mapper.source_of(&stored) {
            let source: Value = serde_json::from_str(source).map_err(Error::internal)?;
            collect(&source, &self.path, reading, &mut values);
        }
        Ok(values)
    }
}

/// The values that are at `path`, which may lead through lists.
fn collect(source: &Value, path: &str, reading: &Reading, out: &mut Vec<Scalar>) {
    match source {
        Value::Array(items) => items.iter().for_each(|item| collect(item, path, reading, out)),
        Value::Object(_) if path.is_empty() => {}
        // Any number of the parts may be one name with dots in it.
        Value::Object(object) => {
            let ends = path.match_indices('.').map(|(at, _)| at).chain([path.len()]);
            for end in ends {
                if let Some(inner) = object.get(&path[..end]) {
                    collect(inner, path.get(end + 1..).unwrap_or_default(), reading, out);
                }
            }
        }
        value if path.is_empty() => out.extend(fitting(reading, value)),
        _ => {}
    }
}

/// How values of one type are ordered.
pub(crate) fn order(a: &Scalar, b: &Scalar) -> Ordering {
    use Scalar::*;
    match (a, b) {
        (Text(a), Text(b)) => a.cmp(b),
        (Long(a), Long(b)) | (Date(a), Date(b)) => a.cmp(b),
        (UnsignedLong(a), UnsignedLong(b)) => a.cmp(b),
        (Double(a), Double(b)) => a.total_cmp(b),
        (Boolean(a), Boolean(b)) => a.cmp(b),
        (Ip(a), Ip(b)) => a.cmp(b),
        (Binary(a), Binary(b)) => a.cmp(b),
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
