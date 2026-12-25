//! Counts the documents of each value of a field, and passes them on to
//! what is inside the buckets.

use ruskdb_common::Result;

use super::include::Allowed;
use crate::aggs::block::{Block, Budget, Lease, NOWHERE, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::partial::Group;
use crate::aggs::slots::Slots;
use crate::aggs::value::Key;

pub(crate) struct Counter {
    pub column: Column,
    pub subs: Subs,
    pub allowed: Allowed,
    slots: Slots,
    counts: Vec<u64>,
    /// Raw values less than this do not occur.
    base: u64,
    fetched: Fetched,
    numbers: Vec<u32>,
    lease: Lease,
}

/// A bucket of a segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Counted {
    pub raw: u64,
    /// By which the subs know it, or [`NOWHERE`] if they do not.
    pub number: u32,
    pub count: u64,
}

impl Counter {
    pub fn new(column: Column, allowed: Allowed, subs: Subs, budget: &std::sync::Arc<Budget>) -> Self {
        let (base, last) = match column.codes() {
            Some(codes) => (0, codes.saturating_sub(1)),
            None => column.bounds().unwrap_or((0, 0)),
        };
        let slots = Slots::new((last - base).saturating_add(1), !subs.is_empty(), Lease::new(budget));
        let (counts, fetched, numbers) = Default::default();
        Self { column, subs, allowed, slots, counts, base, fetched, numbers, lease: Lease::new(budget) }
    }

    /// How many different values there may be.
    pub fn values(&self) -> u64 {
        match self.column.codes() {
            Some(codes) => codes,
            None => self.column.bounds().map_or(0, |(first, last)| (last - first).saturating_add(1)),
        }
    }

    pub fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        self.column.fetch_distinct(block.docs, &mut self.fetched);
        let base = self.base;
        let (fetched, numbers) = (&self.fetched, &mut self.numbers);
        match &self.allowed {
            Allowed::All => {
                self.slots.assign(fetched, block.owners, block.buckets, |raw| Some(raw - base), numbers)?;
            }
            allowed => {
                let code = |raw: u64| allowed.has(raw).then(|| raw - base);
                self.slots.assign(fetched, block.owners, block.buckets, code, numbers)?;
            }
        }
        let count = self.slots.count() as usize;
        if self.counts.len() < count {
            self.counts.resize(count.max(self.counts.len() * 2).min(count + (1 << 20)), 0);
            self.lease.hold(8 * self.counts.capacity())?;
        }
        let counts = &mut self.counts[..];
        match block.weights {
            None if self.allowed.is_all() => {
                numbers.iter().for_each(|&number| counts[number as usize] += 1);
            }
            None => {
                numbers.iter().filter(|&&n| n != NOWHERE).for_each(|&number| counts[number as usize] += 1);
            }
            Some(_) => {
                for (i, &number) in numbers.iter().enumerate() {
                    if number != NOWHERE {
                        counts[number as usize] += block.weight(fetched.at(i));
                    }
                }
            }
        }
        let at = (!fetched.aligned).then_some(&fetched.at[..]);
        self.subs.pass(block, at, numbers, count as u32)
    }

    /// The buckets inside each of these, in no order.
    pub fn counted(&self, owners: &[u32]) -> Vec<Vec<Counted>> {
        let mut out = vec![Vec::new(); owners.len()];
        let last = owners.iter().copied().max().map_or(0, |last| last as usize + 1);
        let mut places = vec![NOWHERE; last];
        for (place, owner) in owners.iter().enumerate() {
            places[*owner as usize] = place as u32;
        }
        for (number, &count) in self.counts.iter().enumerate().filter(|(_, count)| **count > 0) {
            let (owner, code) = self.slots.get(number as u32);
            if let Some(&place) = places.get(owner as usize)
                && place != NOWHERE
            {
                out[place as usize].push(Counted { raw: code + self.base, number: number as u32, count });
            }
        }
        out
    }

    /// Every raw value that occurs in the segment, in ascending order,
    /// whatever the query.
    pub fn everything(&mut self, docs: u32) -> Vec<u64> {
        if let Some(codes) = self.column.codes() {
            return (0..codes).filter(|&code| self.allowed.has(code)).collect();
        }
        let mut raws = Vec::new();
        let all: Vec<u32> = (0..docs).collect();
        for docs in all.chunks(1 << 16) {
            self.column.fetch(docs, &mut self.fetched);
            raws.extend(self.fetched.raws.iter().copied().filter(|&raw| self.allowed.has(raw)));
            raws.sort_unstable();
            raws.dedup();
        }
        raws
    }

    /// Finishes the buckets that are wanted of each owner, which come out in
    /// ascending order of their keys.
    pub fn groups(&mut self, mut wanted: Vec<Vec<Counted>>) -> Result<Vec<Vec<(Key, Group)>>> {
        wanted.iter_mut().for_each(|some| some.sort_unstable_by_key(|bucket| bucket.raw));
        // Each word is looked up once.
        let mut raws: Vec<u64> = wanted.iter().flatten().map(|bucket| bucket.raw).collect();
        if wanted.len() > 1 {
            raws.sort_unstable();
            raws.dedup();
        }
        let keys = self.column.keys(&raws)?;
        let numbers: Vec<u32> = wanted.iter().flatten().map(|bucket| bucket.number).collect();
        let mut subs = self.subs.finish(&numbers)?.into_iter();
        let mut out = Vec::with_capacity(wanted.len());
        for some in wanted {
            let mut from = 0;
            let mut groups = Vec::with_capacity(some.len());
            for bucket in some {
                from += raws[from..].partition_point(|raw| *raw < bucket.raw);
                let subs = subs.next().unwrap_or_default();
                groups.push((keys[from].clone(), Group { count: bucket.count, subs }));
            }
            out.push(groups);
        }
        Ok(out)
    }

    /// The only owner there is, for a parent that has just one bucket.
    pub fn owners_of_one(block: &Block<'_>) -> bool {
        matches!(block.owners, Owners::All(_))
    }
}
