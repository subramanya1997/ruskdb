//! Several fields whose values together make a bucket. In a segment, the
//! values of each field become codes in the order buckets have, and the
//! codes of all of them one number.

use std::cmp::Ordering;
use std::sync::Arc;

use ruskdb_common::Result;
use serde_json::Value;
use tantivy::DocId;

use super::histogram::Coder;
use crate::aggs::block::{Budget, Lease};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::refused;
use crate::aggs::partial::Partial;
use crate::aggs::value::{Format, Key, NumberMap, Real};

/// Combinations of values that the documents of one block may have.
const MAX_COMBINED: usize = 1 << 20;

/// Where documents without a value are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    First,
    Last,
}

/// One of the fields.
pub(crate) struct Part {
    column: Column,
    by: By,
    /// Values have codes less than this.
    values: u64,
    descending: bool,
    /// Without it, documents that lack a value are in no bucket.
    missing: Option<Missing>,
    fetched: Fetched,
}

/// How values become codes.
enum By {
    /// Raw values, from the least there is.
    Raw(u64),
    /// Milliseconds, from the first there are.
    Millis(i64),
    Steps(Coder),
    /// Their place among all that occur in the segment.
    Listed(Box<Listed>),
}

/// Raw values, or the codes of the steps they are in.
struct Listed {
    steps: Option<Coder>,
    codes: Vec<u64>,
    places: NumberMap<u64, u32>,
    _leases: (Lease, Lease),
}

impl Part {
    /// For each value of a column.
    pub fn values(column: Column) -> Self {
        let (least, most) = match column.codes() {
            Some(codes) => (0, codes.saturating_sub(1)),
            None => column.bounds().unwrap_or((0, 0)),
        };
        let held = column.held();
        let (by, values) = match held.is_date() {
            true => (By::Millis(held.whole(least)), held.whole(most).wrapping_sub(held.whole(least)) as u64),
            false => (By::Raw(least), most - least),
        };
        Self::new(column, by, values.saturating_add(1))
    }

    /// For intervals of them.
    pub fn steps(column: Column, coder: Coder) -> Self {
        let width = coder.width;
        Self::new(column, By::Steps(coder), width)
    }

    fn new(column: Column, by: By, values: u64) -> Self {
        Self { column, by, values, descending: false, missing: None, fetched: Fetched::default() }
    }

    pub fn ordered(self, descending: bool, missing: Option<Missing>) -> Self {
        Self { descending, missing, ..self }
    }

    /// Codes are less than this.
    fn width(&self) -> u64 {
        self.values.saturating_add(u64::from(self.missing.is_some()))
    }

    /// Whether there may be far fewer values than codes.
    fn is_sparse(&self) -> bool {
        match self.by {
            By::Raw(_) | By::Millis(_) => self.column.codes().is_none(),
            By::Steps(_) => true,
            By::Listed(_) => false,
        }
    }

    /// Goes through the whole segment to number the values there are.
    fn list(&mut self, docs: DocId, budget: &Arc<Budget>) -> Result<()> {
        let steps = match std::mem::replace(&mut self.by, By::Raw(0)) {
            By::Steps(coder) => Some(coder),
            _ => None,
        };
        let code = |raw: u64| steps.as_ref().map_or(raw, |coder| coder.code(raw));
        let (codes, listed) = self.column.occurring(docs, budget, code)?;
        let mut numbered = Lease::new(budget);
        numbered.hold(32 * codes.len())?;
        let places = codes.iter().copied().zip(0..).collect();
        self.values = codes.len().max(1) as u64;
        self.by = By::Listed(Box::new(Listed { steps, codes, places, _leases: (listed, numbered) }));
        Ok(())
    }

    fn fetch(&mut self, docs: &[DocId]) {
        let fetched = &mut self.fetched;
        if self.column.is_empty() {
            fetched.raws.clear();
            fetched.at.clear();
            fetched.aligned = false;
        } else {
            self.column.fetch_distinct(docs, fetched);
        }
        let raws = fetched.raws.iter_mut();
        match &self.by {
            By::Raw(first) => raws.for_each(|raw| *raw -= first),
            By::Millis(first) => {
                let held = self.column.held();
                raws.for_each(|raw| *raw = held.whole(*raw).wrapping_sub(*first) as u64);
            }
            By::Listed(listed) => {
                let code = |raw: u64| listed.steps.as_ref().map_or(raw, |coder| coder.code(raw));
                raws.for_each(|raw| {
                    *raw = listed.places.get(&code(*raw)).copied().unwrap_or_default().into()
                });
            }
            By::Steps(coder) => raws.for_each(|raw| *raw = coder.code(*raw)),
        }
        if self.column.is_multivalued() && self.intervals().is_some() {
            self.fetched.drop_repeated();
        }
        let fetched = &mut self.fetched;
        if self.descending {
            let last = self.values - 1;
            fetched.raws.iter_mut().for_each(|code| *code = last - *code);
        }
        match self.missing {
            None => {}
            Some(Missing::Last) => fetched.fill(docs.len(), self.values),
            Some(Missing::First) => {
                fetched.raws.iter_mut().for_each(|code| *code += 1);
                fetched.fill(docs.len(), 0);
            }
        }
    }

    /// The intervals that values are taken for, if they are.
    fn intervals(&self) -> Option<&Coder> {
        match &self.by {
            By::Steps(coder) => Some(coder),
            By::Listed(listed) => listed.steps.as_ref(),
            _ => None,
        }
    }

    /// Which value a code is for, counted from the least one.
    fn value_of(&self, code: u64) -> Option<u64> {
        let code = match self.missing {
            Some(Missing::First) => code.checked_sub(1)?,
            Some(Missing::Last) if code == self.values => return None,
            _ => code,
        };
        Some(if self.descending { self.values - 1 - code } else { code })
    }

    /// What values stand for, which are in ascending order.
    fn keys_of(&self, values: &[u64]) -> Result<Vec<Key>> {
        Ok(match &self.by {
            By::Raw(first) => {
                self.column.keys(&values.iter().map(|value| value + first).collect::<Vec<_>>())?
            }
            By::Millis(first) => {
                values.iter().map(|value| Key::Long(first.wrapping_add(*value as i64))).collect()
            }
            By::Listed(listed) => {
                let codes: Vec<u64> = values.iter().map(|value| listed.codes[*value as usize]).collect();
                match &listed.steps {
                    Some(coder) => codes.iter().map(|code| coder.key(*code)).collect(),
                    None => self.column.keys(&codes)?,
                }
            }
            By::Steps(coder) => values.iter().map(|value| coder.key(*value)).collect(),
        })
    }

    fn keys(&self, codes: &[u64]) -> Result<Vec<Key>> {
        let own: Vec<Option<u64>> = codes.iter().map(|code| self.value_of(*code)).collect();
        let mut values: Vec<u64> = own.iter().copied().flatten().collect();
        values.sort_unstable();
        values.dedup();
        let keys = self.keys_of(&values)?;
        let key = |value: &Option<u64>| match value.map(|value| values.binary_search(&value)) {
            Some(Ok(at)) => keys[at].clone(),
            _ => Key::Missing,
        };
        Ok(own.iter().map(key).collect())
    }

    /// The first code that does not come before `key`, and whether it is that
    /// of `key`. It is [`width`](Self::width) if all come before.
    fn find(&self, key: &Key) -> Result<(u64, bool)> {
        if *key == Key::Missing {
            return Ok(match self.missing {
                Some(Missing::First) => (0, true),
                Some(Missing::Last) => (self.values, true),
                None => (0, false),
            });
        }
        let (place, exact) = match key {
            Key::Text(word) => self.column.code_of_word(word)?,
            Key::Address(address) => self.column.code_of_address(*address),
            key => {
                // Whichever way codes are made, those of greater values are
                // greater. There may be none at all.
                let known = match &self.by {
                    By::Listed(listed) => listed.codes.len() as u64,
                    _ => self.values,
                };
                let (mut from, mut to) = (0, known);
                while from < to {
                    let middle = from + (to - from) / 2;
                    match self.compare_value(middle, key)? {
                        Ordering::Less => from = middle + 1,
                        _ => to = middle,
                    }
                }
                (from, from < known && self.compare_value(from, key)?.is_eq())
            }
        };
        let place = place.min(self.values);
        let code = match (self.descending, exact) {
            (false, _) => place,
            (true, true) => self.values - 1 - place,
            (true, false) => self.values - place,
        };
        Ok((code + u64::from(self.missing == Some(Missing::First)), exact))
    }

    fn compare_value(&self, value: u64, key: &Key) -> Result<Ordering> {
        let own = match (&self.by, self.intervals()) {
            (By::Listed(listed), Some(coder)) => coder.start(listed.codes[value as usize]),
            (_, Some(coder)) => coder.start(value),
            _ => self.keys_of(&[value])?.pop().unwrap_or(Key::Missing),
        };
        Ok(own.cmp(key))
    }
}

/// All the fields, in the order they decide.
pub(crate) struct Tuples {
    parts: Vec<Part>,
    /// Codes are less than this.
    pub width: u64,
    fetched: Fetched,
    spare: Fetched,
    budget: Arc<Budget>,
}

impl Tuples {
    /// `docs` is how many the segment has.
    pub fn new(mut parts: Vec<Part>, docs: DocId, budget: &Arc<Budget>) -> Result<Self> {
        let width = loop {
            let product = parts.iter().try_fold(1u64, |width, part| width.checked_mul(part.width()));
            if let Some(width) = product {
                break width;
            }
            let sparse = parts.iter_mut().filter(|part| part.is_sparse());
            match sparse.max_by_key(|part| part.values) {
                Some(part) => part.list(docs, budget)?,
                None => {
                    return Err(refused(
                        "The fields have too many different values for a bucket of each combination",
                    ));
                }
            }
        };
        let (fetched, spare) = (Fetched::default(), Fetched::default());
        Ok(Self { parts, width, fetched, spare, budget: budget.clone() })
    }

    /// The codes of `docs`, each once per document.
    pub fn fetch(&mut self, docs: &[DocId]) -> Result<&Fetched> {
        let (all, spare) = (&mut self.fetched, &mut self.spare);
        for (n, part) in self.parts.iter_mut().enumerate() {
            part.fetch(docs);
            let (own, width) = (&part.fetched, part.width());
            if n == 0 {
                all.raws.clone_from(&own.raws);
                all.at.clone_from(&own.at);
                all.aligned = own.aligned;
                continue;
            }
            if all.aligned && own.aligned {
                all.raws.iter_mut().zip(&own.raws).for_each(|(code, own)| *code = *code * width + own);
                continue;
            }
            spare.raws.clear();
            spare.at.clear();
            let mut from = 0;
            for (i, code) in all.raws.iter().enumerate() {
                let at = all.at(i);
                while from < own.raws.len() && own.at(from) < at {
                    from += 1;
                }
                let same = (from..own.raws.len()).take_while(|other| own.at(*other) == at);
                for other in same {
                    spare.raws.push(code * width + own.raws[other]);
                    spare.at.push(at as u32);
                }
                if spare.raws.len() > MAX_COMBINED {
                    return Err(refused(format!(
                        "The fields have more than [{MAX_COMBINED}] combinations of values in [{}] documents",
                        docs.len()
                    )));
                }
            }
            spare.aligned = false;
            std::mem::swap(all, spare);
        }
        self.budget.work(self.fetched.raws.len())?;
        Ok(&self.fetched)
    }

    /// What codes stand for, one key for each field.
    pub fn keys(&self, codes: &[u64]) -> Result<Vec<Vec<Key>>> {
        let mut keys: Vec<Vec<Key>> = codes.iter().map(|_| Vec::with_capacity(self.parts.len())).collect();
        let mut scale = self.width;
        for part in &self.parts {
            scale /= part.width();
            let own: Vec<u64> = codes.iter().map(|code| code / scale % part.width()).collect();
            keys.iter_mut().zip(part.keys(&own)?).for_each(|(all, key)| all.push(key));
        }
        Ok(keys)
    }

    /// The first code that comes after these keys, `None` if none can.
    pub fn after(&self, keys: &[Key]) -> Result<Option<u64>> {
        let mut first: u128 = 0;
        let mut all_exact = true;
        for (part, key) in self.parts.iter().zip(keys) {
            first *= u128::from(part.width());
            if all_exact {
                let (code, exact) = part.find(key)?;
                first += u128::from(code);
                all_exact = exact;
            }
        }
        first += u128::from(all_exact);
        Ok(u64::try_from(first).ok().filter(|first| *first < self.width))
    }
}

/// Makes numbers of the same kind out of the keys of each field, where
/// indexes have it with different types.
pub(crate) fn unify_parts(parts: &mut [Partial]) {
    let mut keys: Vec<&mut Vec<Key>> = Vec::new();
    for part in parts {
        if let Partial::Keyed(keyed) = part {
            keys.extend(keyed.buckets.iter_mut().filter_map(|(key, _)| match key {
                Key::Many(keys) => Some(keys),
                _ => None,
            }));
        }
    }
    let fields = keys.first().map_or(0, |keys| keys.len());
    for field in 0..fields {
        let numbers = keys.iter().map(|keys| &keys[field]).filter(|key| key.number().is_some());
        let mut kinds = numbers.map(std::mem::discriminant);
        let first = kinds.next();
        if kinds.all(|kind| Some(kind) == first) {
            continue;
        }
        for keys in &mut keys {
            if let Some(number) = keys[field].number() {
                keys[field] = Key::Double(Real::new(number));
            }
        }
    }
}

/// How a value is written inside of a key: as text if its field has a format.
pub(crate) fn key_json(key: &Key, format: &Format) -> Value {
    match (key, format) {
        (Key::Long(flag), Format::Boolean) => (*flag != 0).into(),
        (Key::Unsigned(number), Format::Unsigned) => number.to_string().into(),
        (key, _) => format.key(key).map_or_else(|| key.to_json(), Into::into),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(raws: Vec<u64>, descending: bool, missing: Option<Missing>) -> Part {
        let values = raws.iter().copied().max().unwrap_or(0) + 1;
        Part::new(Column::of_test(raws), By::Raw(0), values).ordered(descending, missing)
    }

    /// Codes are in the order of the keys, and the first one after any keys
    /// is where that order says.
    #[test]
    fn codes_have_the_order_of_keys() {
        let numbers = |seed: u64, most: u64| -> Vec<u64> {
            (0..200u64).map(|n| crate::aggs::value::mix(n * 7 + seed) % most).collect()
        };
        let docs: Vec<DocId> = (0..200).collect();
        for (descending, missing) in
            [(false, None), (true, None), (false, Some(Missing::First)), (true, Some(Missing::Last))]
        {
            let parts = vec![
                part(numbers(1, 5), descending, missing),
                part(numbers(2, 9), !descending, missing),
                part(numbers(3, 3), descending, missing),
            ];
            let mut tuples = Tuples::new(parts, 200, &Budget::new()).unwrap();
            let mut codes = tuples.fetch(&docs).unwrap().raws.clone();
            codes.sort_unstable();
            codes.dedup();
            let keys = tuples.keys(&codes).unwrap();
            let number = |key: &Key, descending: bool| {
                let number = key.number().unwrap();
                if descending { -number } else { number }
            };
            let order = |keys: &[Key]| {
                [number(&keys[0], descending), number(&keys[1], !descending), number(&keys[2], descending)]
            };
            assert!(keys.is_sorted_by(|a, b| order(a) < order(b)), "{keys:?}");
            // Also after keys that no document has.
            for a in 0..7 {
                for b in 0..11 {
                    for c in 0..4 {
                        let after = [a, b, c].map(Key::Unsigned);
                        let first = tuples.after(&after).unwrap().unwrap_or(u64::MAX);
                        for (code, keys) in codes.iter().zip(&keys) {
                            assert_eq!(
                                *code >= first,
                                order(keys) > order(after.as_slice()),
                                "{keys:?} {after:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
