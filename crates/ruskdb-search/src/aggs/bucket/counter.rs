//! Counts the documents of each value of a field.

use std::sync::Arc;

use ruskdb_common::Result;

use super::include::Allowed;
use super::tally::{Codes, Counted, Tally};
use crate::aggs::block::{Block, Budget, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::partial::Group;
use crate::aggs::value::Key;

pub(crate) struct Counter {
    pub column: Column,
    pub tally: Tally,
    allowed: Allowed,
    /// Raw values less than this do not occur. Codes count from here.
    pub base: u64,
    fetched: Fetched,
}

impl Counter {
    pub fn new(column: Column, allowed: Allowed, subs: Subs, budget: &Arc<Budget>) -> Self {
        let (base, last) = match column.codes() {
            Some(codes) => (0, codes.saturating_sub(1)),
            None => column.bounds().unwrap_or((0, 0)),
        };
        let tally = Tally::new((last - base).saturating_add(1), subs, budget);
        Self { column, tally, allowed, base, fetched: Fetched::default() }
    }

    pub fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        self.fetched.only_values = !self.tally.needs_places(block);
        self.column.fetch_distinct(block.docs, &mut self.fetched);
        let base = self.base;
        match &self.allowed {
            Allowed::All => self.tally.collect(block, &self.fetched, Codes::All, |raw| Some(raw - base)),
            allowed => {
                let code = |raw: u64| allowed.has(raw).then(|| raw - base);
                self.tally.collect(block, &self.fetched, Codes::Some, code)
            }
        }
    }

    /// The code of every value that occurs in the segment, in ascending
    /// order, whatever the query.
    pub fn everything(&mut self, docs: u32) -> Vec<u64> {
        if let Some(codes) = self.column.codes() {
            return (0..codes).filter(|&code| self.allowed.has(code)).collect();
        }
        let mut codes = Vec::new();
        let all: Vec<u32> = (0..docs).collect();
        for docs in all.chunks(1 << 16) {
            self.column.fetch(docs, &mut self.fetched);
            let raws = self.fetched.raws.iter().copied();
            codes.extend(raws.filter(|&raw| self.allowed.has(raw)).map(|raw| raw - self.base));
            codes.sort_unstable();
            codes.dedup();
        }
        codes
    }

    /// Finishes the buckets that are wanted of each owner, which come out in
    /// ascending order of their keys.
    pub fn groups(&mut self, mut wanted: Vec<Vec<Counted>>) -> Result<Vec<Vec<(Key, Group)>>> {
        wanted.iter_mut().for_each(|some| some.sort_unstable_by_key(|bucket| bucket.code));
        // Each word is looked up once.
        let mut raws: Vec<u64> = wanted.iter().flatten().map(|bucket| bucket.code + self.base).collect();
        if wanted.len() > 1 {
            raws.sort_unstable();
            raws.dedup();
        }
        let keys = self.column.keys(&raws)?;
        let groups = self.tally.groups(&wanted)?;
        let with_keys = |(buckets, groups): (Vec<Counted>, Vec<Group>)| {
            let mut from = 0;
            let with_key = |(bucket, group): (Counted, Group)| {
                from += raws[from..].partition_point(|raw| *raw < bucket.code + self.base);
                (keys[from].clone(), group)
            };
            buckets.into_iter().zip(groups).map(with_key).collect()
        };
        Ok(wanted.into_iter().zip(groups).map(with_keys).collect())
    }
}
