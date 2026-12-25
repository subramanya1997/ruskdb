//! `random_score`: a number from 0 to 1 that has nothing to do with the
//! document, but is the same whenever the same is asked for.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use parking_lot::RwLock;
use ruskdb_common::{Problem, Result};
use ruskdb_split::{SeqNos, SplitNumbers};
use serde_json::Value;
use tantivy::index::SegmentId;
use tantivy::{DocId, SegmentReader, TantivyError};

use super::numbers::{FieldColumn, Numbers};
use crate::fetch::Values;
use crate::query::Building;
use crate::query::options::{Options, failed_to_create, token, unreadable};

/// Words of a column at hand. Finding one takes far longer than looking at
/// it.
const MAX_WORDS: usize = 1024;

/// The sequence numbers of the documents that are searched, if a function
/// goes by them. They are not kept in the segments.
#[derive(Debug, Clone, Default)]
pub(crate) struct Numbering(Arc<Splits>);

#[derive(Debug, Default)]
struct Splits {
    is_wanted: AtomicBool,
    by_segment: RwLock<HashMap<SegmentId, Arc<SplitNumbers>>>,
}

impl Numbering {
    /// Whether they have to be there before a split is searched.
    pub fn is_wanted(&self) -> bool {
        self.0.is_wanted.load(Relaxed)
    }

    pub fn add(&self, segments: &[SegmentReader], numbers: &Arc<SplitNumbers>) {
        let mut known = self.0.by_segment.write();
        known.extend(segments.iter().map(|segment| (segment.segment_id(), numbers.clone())));
    }

    fn of(&self, segment: &SegmentReader) -> tantivy::Result<SeqNos> {
        let numbers = self.0.by_segment.read().get(&segment.segment_id()).cloned();
        let numbers = numbers.ok_or_else(|| {
            TantivyError::InvalidArgument("[random_score] by [_seq_no] is not supported here yet".into())
        })?;
        numbers.seq_nos(segment).map_err(|error| TantivyError::InternalError(error.to_string()))
    }
}

/// What tells one document from another.
#[derive(Debug, Clone)]
enum By {
    /// Where it is, which changes when splits are merged.
    Place,
    SeqNo(Numbering),
    Field(FieldColumn),
}

#[derive(Debug, Clone)]
pub(super) struct Random {
    by: By,
    seed: u64,
    /// As it was given.
    text: String,
}

/// Spreads what differs in any bit over all bits.
fn mixed(mut n: u64) -> u64 {
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}

/// The same on every node and in every version, unlike those of the standard
/// library.
fn hash(bytes: &[u8]) -> u64 {
    let step = |hash: u64, byte: &u8| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    mixed(bytes.iter().fold(0xcbf2_9ce4_8422_2325, step))
}

impl Building<'_> {
    pub(super) fn random_score(&self, options: &Options<'_>) -> Result<Random> {
        for (key, _) in options.iter() {
            if !["field", "seed"].contains(&key.as_str()) {
                return Err(unreadable(format!("{} query does not support [{key}]", options.clause)));
            }
        }
        let seed = match options.get("seed") {
            None => None,
            Some(Value::Number(n)) => Some(n.as_i64().ok_or_else(|| {
                unreadable("random_score seed must be an int, long or string, not 'VALUE_NUMBER'")
            })? as u64),
            Some(Value::String(text)) => Some(hash(text.as_bytes())),
            Some(other) => {
                return Err(unreadable(format!(
                    "random_score seed must be an int/long or string, not '{}'",
                    token(other)
                )));
            }
        };
        let field = options.text("field")?;
        let by = match (seed, field.as_deref()) {
            (None, _) => By::Place,
            (Some(_), None | Some("_seq_no")) => {
                self.occasion.numbering.0.is_wanted.store(true, Relaxed);
                By::SeqNo(self.occasion.numbering.clone())
            }
            (Some(_), Some(name)) => By::Field(self.field_column(name)?.ok_or_else(|| {
                failed_to_create(format!(
                    "Field [{name}] is not mapped on [{}] and cannot be used as a source of random numbers.",
                    self.index.fields.index
                ))
            })?),
        };
        // Without one it is another time that makes the difference.
        let seed = seed.unwrap_or(self.now as u64);
        let text = options.get("seed").map_or(seed.to_string(), ruskdb_common::java_text);
        Ok(Random { by, seed: mixed(seed ^ hash(self.index.fields.index.as_bytes())), text })
    }
}

impl fmt::Display for Random {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = match &self.by {
            By::Place => "null",
            By::SeqNo(_) => "_seq_no",
            By::Field(field) => &field.name,
        };
        write!(f, "random score function (seed: {}, field: {field})", self.text)
    }
}

impl Random {
    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<RandomHere> {
        let by = match &self.by {
            By::Place => ByHere::Place(hash(segment.segment_id().uuid_string().as_bytes())),
            By::SeqNo(numbering) => ByHere::SeqNo(numbering.of(segment)?),
            By::Field(field) if field.is_number() => ByHere::Number(Numbers::on(field, segment)?, Vec::new()),
            By::Field(field) => ByHere::Value(field.on(segment)?, HashMap::new()),
        };
        Ok(RandomHere { by, seed: self.seed })
    }
}

enum ByHere {
    Place(u64),
    SeqNo(SeqNos),
    Number(Numbers, Vec<f64>),
    Value(Values, HashMap<u64, u64>),
}

pub(super) struct RandomHere {
    by: ByHere,
    seed: u64,
}

impl RandomHere {
    pub fn value(&mut self, doc: DocId) -> Result<f64, Problem> {
        let own = match &mut self.by {
            ByHere::Place(segment) => *segment ^ u64::from(doc),
            ByHere::SeqNo(numbers) => numbers.get(doc),
            ByHere::Number(numbers, read) => {
                numbers.read(doc, read);
                read.iter().copied().reduce(f64::min).unwrap_or(0.0).to_bits()
            }
            ByHere::Value(values, known) => {
                let unread = |error: String| Problem::new(500, "exception", error);
                first_hash(values, known, doc).map_err(unread)?
            }
        };
        // As many bits as a score holds exactly.
        Ok((mixed(self.seed ^ mixed(own)) >> 40) as f64 / f64::from(1 << 24))
    }
}

/// Of the first value of a document, or zero.
fn first_hash(values: &Values, known: &mut HashMap<u64, u64>, doc: DocId) -> Result<u64, String> {
    let code = match values {
        Values::Ip(column) => {
            let first = column.values_for_doc(doc).min();
            return Ok(first.map_or(0, |ip| hash(&ip.octets())));
        }
        Values::Text(column) => column.codes(doc).min(),
        Values::Bytes(column) => column.term_ords(doc).min(),
        _ => None,
    };
    let Some(code) = code else { return Ok(0) };
    if let Some(hash) = known.get(&code) {
        return Ok(*hash);
    }
    let mut bytes = Vec::new();
    match values {
        Values::Text(column) => bytes = column.text(code).map_err(|error| error.to_string())?.into_bytes(),
        Values::Bytes(column) => {
            column.ord_to_bytes(code, &mut bytes).map_err(|error| error.to_string())?;
        }
        _ => {}
    }
    if known.len() >= MAX_WORDS {
        known.clear();
    }
    let hash = hash(&bytes);
    known.insert(code, hash);
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chances_are_even() {
        for by in [|n: u32| u64::from(n), |n: u32| f64::from(n).to_bits()] {
            let mut tenths = [0; 10];
            for n in 0..100_000 {
                let chance = (mixed(7 ^ mixed(by(n))) >> 40) as f64 / f64::from(1 << 24);
                assert!((0.0..1.0).contains(&chance));
                tenths[(chance * 10.0) as usize] += 1;
            }
            assert!(tenths.iter().all(|count| (9_600..10_400).contains(count)), "{tenths:?}");
        }
    }
}
