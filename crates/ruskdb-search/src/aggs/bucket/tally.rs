//! Counts the documents of each bucket, and passes them on to what is inside.

use std::sync::Arc;

use ruskdb_common::Result;

use crate::aggs::block::{Block, Budget, Lease, NOWHERE, Subs};
use crate::aggs::column::Fetched;
use crate::aggs::partial::{Group, Partial};
use crate::aggs::slots::Slots;

pub(crate) struct Tally {
    pub subs: Subs,
    slots: Slots,
    counts: Vec<u64>,
    numbers: Vec<u32>,
    lease: Lease,
}

/// A bucket of a segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Counted {
    /// What its documents have in common, less than the width.
    pub code: u64,
    /// By which the subs know it, or [`NOWHERE`] if they do not.
    pub number: u32,
    pub count: u64,
}

/// What is known about the codes of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codes {
    /// Every value has one, and those of a document differ.
    All,
    /// Some values have none.
    Some,
    /// The same, and those of a document may repeat, one after the other.
    Repeated,
}

impl Tally {
    /// For buckets with codes less than `width`.
    pub fn new(width: u64, subs: Subs, budget: &Arc<Budget>) -> Self {
        Self {
            slots: Slots::new(width, !subs.is_empty(), Lease::new(budget)),
            subs,
            counts: Vec::new(),
            numbers: Vec::new(),
            lease: Lease::new(budget),
        }
    }

    /// Puts each value into the bucket with the code that `code` gives.
    #[inline(always)]
    pub fn collect(
        &mut self,
        block: &Block<'_>,
        fetched: &Fetched,
        codes: Codes,
        code: impl Fn(u64) -> Option<u64> + Copy,
    ) -> Result<()> {
        self.slots.assign(fetched, block.owners, block.buckets, code, &mut self.numbers)?;
        let numbers = &mut self.numbers;
        if codes == Codes::Repeated && !fetched.aligned {
            for i in (1..numbers.len()).rev() {
                if fetched.at[i] == fetched.at[i - 1] && numbers[i] == numbers[i - 1] {
                    numbers[i] = NOWHERE;
                }
            }
        }
        let count = self.slots.count() as usize;
        if self.counts.len() < count {
            // In steps, as there may be more with every block.
            let room = (self.counts.len() * 2).clamp(count, count + (1 << 20));
            self.counts.resize(room, 0);
            self.lease.hold(8 * self.counts.capacity())?;
        }
        let counts = &mut self.counts[..];
        match block.weights {
            None if codes == Codes::All => {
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
                out[place as usize].push(Counted { code, number: number as u32, count });
            }
        }
        out
    }

    /// Finishes what is inside these buckets.
    pub fn groups(&mut self, wanted: &[Vec<Counted>]) -> Result<Vec<Vec<Group>>> {
        let numbers: Vec<u32> = wanted.iter().flatten().map(|bucket| bucket.number).collect();
        let mut subs: std::vec::IntoIter<Vec<Partial>> = self.subs.finish(&numbers)?.into_iter();
        let mut group =
            |bucket: &Counted| Group { count: bucket.count, subs: subs.next().unwrap_or_default() };
        Ok(wanted.iter().map(|buckets| buckets.iter().map(&mut group).collect()).collect())
    }
}
