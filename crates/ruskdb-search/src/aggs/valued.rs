//! Scripts that give an aggregation its values: all those of a document at
//! once, or one for each value of a field.

use std::collections::HashMap;
use std::fmt;

use ruskdb_common::Result;
use ruskdb_script::{Lang, Refusal, Values as Results};
use ruskdb_split::Scalar;
use tantivy::DocId;

use super::column::{Column, Fetched};
use super::options::refused;
use super::source::Values;
use super::tree::Segment;
use super::value::{Held, Key, java_double};
use crate::query::mishap::Mishap;
use crate::scripts::{Ready, Run};

/// How many words to remember, as many documents have the same ones.
const MAX_WORDS: usize = 10_000;

const NANOS_PER_MILLI: i128 = 1_000_000;

/// A script and what its results are taken for.
pub(crate) struct Valued {
    ready: Ready,
    /// The field whose values it is given.
    field: Option<Values>,
    held: Held,
}

impl fmt::Debug for Valued {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.ready.fmt(f)
    }
}

impl Valued {
    pub fn new(ready: Ready, field: Option<Values>, held: Held) -> Result<Self> {
        let gets_words = field.as_ref().is_some_and(|_| held == Held::Word);
        if gets_words && ready.script().lang() == Lang::Expression {
            let reason = "Cannot use expression with text variable";
            return Err(ruskdb_common::Problem::bad("general_script_exception", reason).into());
        }
        Ok(Self { ready, field, held })
    }

    pub fn on(&self, segment: &Segment<'_>) -> Result<Reader> {
        let field = self.field.as_ref().map(|field| field.open(segment)).transpose()?;
        Ok(Reader {
            run: self.ready.on(segment.reader),
            field: field.map(|column| Given { column, fetched: Fetched::default(), words: HashMap::new() }),
            held: self.held,
            results: Results::default(),
        })
    }
}

/// Runs the script on one document of a segment after the other.
pub(crate) struct Reader {
    run: Run,
    field: Option<Given>,
    held: Held,
    results: Results,
}

/// The values of the field.
struct Given {
    column: Column,
    fetched: Fetched,
    words: HashMap<u64, Box<str>>,
}

impl Reader {
    /// The values of a document, in ascending order. None once the work on
    /// the request is over.
    pub fn attempt(&mut self, doc: DocId, score: f32) -> Option<Result<Vec<Scalar>, Refusal>> {
        let values = match &mut self.field {
            None => self.all(doc, score)?,
            Some(field) => field.changed(&mut self.run, self.held, doc, score)?,
        };
        Some(values.map(|mut values| {
            values.sort_unstable_by(Scalar::order);
            values
        }))
    }

    pub fn mishap(&self) -> &Mishap {
        self.run.mishap()
    }

    /// Gives back what this thread holds for it.
    pub fn rest(&self) {
        self.run.rest();
    }

    /// What the script says of the document as a whole.
    fn all(&mut self, doc: DocId, score: f32) -> Option<Result<Vec<Scalar>, Refusal>> {
        let (held, results) = (self.held, &mut self.results);
        let ran = self.run.attempt(doc, |env| {
            env.set_score(score.into());
            match held {
                Held::Word => env.run_texts(results),
                _ => env.run_numbers(held != Held::Double, results),
            }
        })?;
        if let Err(error) = ran {
            return Some(Err(error.into()));
        }
        let longs = self.results.longs().iter();
        Some(Ok(match held {
            Held::Word => self.results.strings().map(|text| Scalar::Text(text.into_owned())).collect(),
            Held::Double => self.results.doubles().iter().map(|number| Scalar::Double(*number)).collect(),
            Held::Boolean => return Some(longs.map(|number| flag(*number)).collect()),
            Held::Date => longs.map(|millis| date(*millis)).collect(),
            _ => longs.map(|number| Scalar::Long(*number)).collect(),
        }))
    }
}

impl Given {
    /// What the script makes of each value of the field.
    fn changed(
        &mut self,
        run: &mut Run,
        held: Held,
        doc: DocId,
        score: f32,
    ) -> Option<Result<Vec<Scalar>, Refusal>> {
        let mut values = Vec::new();
        match held {
            // A document has each word once.
            Held::Word => self.column.fetch_distinct(&[doc], &mut self.fetched),
            _ => self.column.fetch(&[doc], &mut self.fetched),
        }
        for raw in &self.fetched.raws {
            let ran = if held == Held::Word {
                if self.words.len() >= MAX_WORDS {
                    self.words.clear();
                }
                let word = match self.words.entry(*raw) {
                    std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
                    std::collections::hash_map::Entry::Vacant(new) => match word(&self.column, *raw) {
                        Ok(word) => new.insert(word),
                        Err(error) => return Some(Err(Refusal::Because(error.to_string()))),
                    },
                };
                run.attempt(doc, |env| {
                    env.set_score(score.into());
                    env.set_text(word);
                    env.run_text()
                })?
                .map(|text| text.map(Scalar::Text))
            } else {
                let number = self.column.held().number(*raw);
                run.attempt(doc, |env| {
                    env.set_score(score.into());
                    env.set_number(number);
                    env.run_changed()
                })?
                .map(|number| {
                    Some(if held == Held::Date { date(number as i64) } else { Scalar::Double(number) })
                })
            };
            match ran {
                Ok(value) => values.extend(value),
                Err(error) => return Some(Err(error.into())),
            }
        }
        Some(Ok(values))
    }
}

/// A value of a field as text, as a script gets it.
fn word(column: &Column, raw: u64) -> Result<Box<str>> {
    Ok(match column.keys(&[raw])?.pop() {
        Some(Key::Text(text)) => text,
        Some(Key::Long(number)) => number.to_string().into(),
        Some(Key::Unsigned(number)) => number.to_string().into(),
        Some(Key::Double(number)) => java_double(number.get()).into(),
        _ => return Err(refused("a script was given a value that is no text")),
    })
}

fn date(millis: i64) -> Scalar {
    Scalar::Date(i128::from(millis) * NANOS_PER_MILLI)
}

/// The number that a column of [`Held::Date`] has for a date.
pub(super) fn date_count(nanos: i128) -> i64 {
    (nanos / NANOS_PER_MILLI) as i64
}

fn flag(number: i64) -> Result<Scalar, Refusal> {
    match number {
        0 | 1 => Ok(Scalar::Boolean(number == 1)),
        _ => Err(Refusal::Because(format!("Unsupported script value [{number}], expected a boolean"))),
    }
}
