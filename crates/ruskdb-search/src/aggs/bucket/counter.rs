//! Counts the documents of each value of a field.

use std::sync::Arc;

use ruskdb_common::Result;

use super::include::Allowed;
use super::tally::{Codes, Counted, Tally};
use super::tuple::Tuples;
use crate::aggs::block::{Block, Budget, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::partial::Group;
use crate::aggs::value::{Held, Key, hash_key};

pub(crate) struct Counter {
    pub tally: Tally,
    from: From,
}

/// Where values come from.
#[allow(clippy::large_enum_variant)] // There is one for each collector.
enum From {
    One {
        column: Box<Column>,
        budget: Arc<Budget>,
        allowed: Allowed,
        /// Raw values less than this do not occur. Codes count from here.
        base: u64,
        fetched: Fetched,
    },
    Many(Tuples),
}

impl Counter {
    pub fn new(column: Column, allowed: Allowed, subs: Subs, budget: &Arc<Budget>) -> Self {
        let (base, last) = match column.codes() {
            Some(codes) => (0, codes.saturating_sub(1)),
            None => column.bounds().unwrap_or((0, 0)),
        };
        let tally = Tally::new((last - base).saturating_add(1), subs, budget);
        let (column, budget, fetched) = (column.into(), budget.clone(), Fetched::default());
        Self { tally, from: From::One { column, budget, allowed, base, fetched } }
    }

    /// For values of several fields together.
    pub fn of_tuples(tuples: Tuples, subs: Subs, budget: &Arc<Budget>) -> Self {
        Self { tally: Tally::new(tuples.width, subs, budget), from: From::Many(tuples) }
    }

    pub fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let (column, allowed, base, fetched) = match &mut self.from {
            From::One { column, .. } if column.is_empty() => return Ok(()),
            From::One { column, allowed, base, fetched, .. } => (column, allowed, *base, fetched),
            From::Many(tuples) => {
                return self.tally.collect(block, tuples.fetch(block.docs)?, Codes::All, Some);
            }
        };
        fetched.only_values = !self.tally.needs_places(block);
        column.fetch_distinct(block.docs, fetched);
        match &*allowed {
            Allowed::All => self.tally.collect(block, fetched, Codes::All, |raw| Some(raw - base)),
            allowed => {
                let code = |raw: u64| allowed.has(raw).then(|| raw - base);
                self.tally.collect(block, fetched, Codes::Some, code)
            }
        }
    }

    /// The code of every value of a field that occurs in the segment, in
    /// ascending order, whatever the query.
    pub fn everything(&self, docs: u32) -> Result<Vec<u64>> {
        let From::One { column, budget, allowed, base, .. } = &self.from else { return Ok(Vec::new()) };
        if let (Some(codes), Held::Word) = (column.codes(), column.held()) {
            column.check_all();
            return Ok((0..codes).filter(|&code| allowed.has(code)).collect());
        }
        // Not every code of an address is that of one.
        let (raws, _lease) = column.occurring(docs, budget, |raw| raw)?;
        Ok(raws.into_iter().filter(|&raw| allowed.has(raw)).map(|raw| raw - base).collect())
    }

    /// The raw value a code stands for.
    pub fn raw(&self, code: u64) -> u64 {
        match &self.from {
            From::One { base, .. } => code + base,
            From::Many(_) => code,
        }
    }

    /// What codes stand for, which are in ascending order.
    fn keys(&self, codes: &[u64]) -> Result<Vec<Key>> {
        match &self.from {
            From::One { column, base: 0, .. } => column.keys(codes),
            From::One { column, base, .. } => {
                column.keys(&codes.iter().map(|code| code + base).collect::<Vec<_>>())
            }
            From::Many(tuples) => Ok(tuples.keys(codes)?.into_iter().map(Key::Many).collect()),
        }
    }

    /// Hashes of what codes stand for, in no order.
    pub fn hashes(&self, mut codes: Vec<u64>) -> Result<Vec<u64>> {
        codes.sort_unstable();
        match &self.from {
            From::One { column, base, .. } => {
                codes.iter_mut().for_each(|code| *code += base);
                column.hashes(&codes)
            }
            From::Many(_) => Ok(self.keys(&codes)?.iter().map(hash_key).collect()),
        }
    }

    /// Finishes the buckets that are wanted of each owner, which come out in
    /// ascending order of their keys.
    pub fn groups(&mut self, mut wanted: Vec<Vec<Counted>>) -> Result<Vec<Vec<(Key, Group)>>> {
        wanted.iter_mut().for_each(|some| some.sort_unstable_by_key(|bucket| bucket.code));
        // Each word is looked up once.
        let mut codes: Vec<u64> = wanted.iter().flatten().map(|bucket| bucket.code).collect();
        if wanted.len() > 1 {
            codes.sort_unstable();
            codes.dedup();
        }
        let keys = self.keys(&codes)?;
        let groups = self.tally.groups(&wanted)?;
        let with_keys = |(buckets, groups): (Vec<Counted>, Vec<Group>)| {
            let mut from = 0;
            let with_key = |(bucket, group): (Counted, Group)| {
                from += codes[from..].partition_point(|code| *code < bucket.code);
                (keys[from].clone(), group)
            };
            buckets.into_iter().zip(groups).map(with_key).collect()
        };
        Ok(wanted.into_iter().zip(groups).map(with_keys).collect())
    }
}
