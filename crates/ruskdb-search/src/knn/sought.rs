//! A vector to look for, as a field takes it.

use std::sync::Arc;

use ruskdb_common::{DenseVector, Error, Problem};
use ruskdb_vector::{Element, Numbers, Scorer, Similarity, Space};
use serde_json::Value;

use crate::query::on_shard;

/// A vector that can be compared with those of a field.
#[derive(Debug, Clone)]
pub(crate) struct Sought {
    pub field: Arc<str>,
    /// What the vectors of the field are like.
    pub space: Space,
    pub scorer: Arc<Scorer>,
    /// Documents with a lower score do not count.
    pub least: Option<f32>,
}

/// The query cannot be made for this index, because of what it says.
pub(crate) fn refused(why: impl Into<String>) -> Error {
    let why = why.into();
    let reason = format!("failed to create query: {why}");
    on_shard(
        Problem::bad("query_shard_exception", reason)
            .because(Problem::bad("illegal_argument_exception", why)),
    )
}

impl Sought {
    /// `None` if the field has no vectors yet, and nobody knows what they
    /// will be like.
    pub fn new(
        field: &Arc<str>,
        vector: &DenseVector,
        given: &Value,
        by: Option<Similarity>,
        least: Option<f32>,
    ) -> Result<Option<Self>, Error> {
        let Some(space) = vector.space() else { return Ok(None) };
        if space.element == Element::Bit && by.is_some_and(|by| by != Similarity::L2Norm) {
            return Err(refused("[l2_norm] is the only supported similarity for bit vectors"));
        }
        let numbers = read(given, space).map_err(refused)?;
        let asked = Space { similarity: by.unwrap_or(space.similarity), ..space };
        let scorer = space.scorer_by(asked.similarity, &numbers).map_err(refused)?;
        let least = least.map(|similarity| asked.least_score(similarity));
        Ok(Some(Self { field: field.clone(), space, scorer: Arc::new(scorer), least }))
    }
}

fn read(given: &Value, space: Space) -> Result<Numbers, String> {
    let Space { element, dims: wanted, .. } = space;
    let fits = |dims: usize| match dims == wanted {
        true => Ok(()),
        false => Err(format!(
            "The query vector has a different number of dimensions [{dims}] than the document vectors [{wanted}]."
        )),
    };
    let number = |item: &Value| match item {
        Value::String(text) => {
            text.trim().parse::<f32>().map_err(|_| format!("For input string: \"{text}\""))
        }
        item => item.as_f64().map(|n| n as f32).ok_or_else(|| format!("[{item}] is not a number")),
    };
    let items = match given {
        Value::String(text) => {
            let numbers = ruskdb_vector::decode_query(text, element, wanted)?;
            return fits(numbers.dims(element)).map(|()| numbers);
        }
        Value::Array(items) => &items[..],
        one => std::slice::from_ref(one),
    };
    fits(items.len() * if element == Element::Bit { 8 } else { 1 })?;
    element.numbers(items.iter().map(number).collect::<Result<_, _>>()?)
}
