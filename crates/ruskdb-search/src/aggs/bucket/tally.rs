//! Counts the documents of each bucket, and passes them on to what is inside.

use std::sync::Arc;

use ruskdb_common::Result;

use crate::aggs::block::{Block, Budget, Lease, NOWHERE, Owners, Subs};
use crate::aggs::column::Fetched;
use crate::aggs::partial::{Group, Keyed, Partial};
use crate::aggs::slots::{Slots, visit};
use crate::aggs::value::Key;

pub(crate) struct Tally {
    pub subs: Subs,
    slots: Slots,
    counts: Vec<u64>,
    numbers: Vec<u32>,
    /// Values so far, if they are only counted.
    seen: u64,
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
            seen: 0,
            lease: Lease::new(budget),
        }
    }

    /// Whether it matters which documents of a block the values are of.
    pub fn needs_places(&self, block: &Block<'_>) -> bool {
        !self.subs.is_empty() || block.weights.is_some() || !matches!(block.owners, Owners::All(_))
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
        if self.subs.is_empty() && block.weights.is_none() && codes != Codes::Repeated {
            self.seen += fetched.raws.len() as u64;
            if self.count_only(block, fetched, code)? {
                return Ok(());
            }
        }
        self.slots.assign(fetched, block.owners, block.buckets, code, &mut self.numbers)?;
        let numbers = &mut self.numbers;
        if codes == Codes::Repeated && !fetched.aligned {
            for i in (1..numbers.len()).rev() {
                if fetched.at[i] == fetched.at[i - 1] && numbers[i] == numbers[i - 1] {
                    numbers[i] = NOWHERE;
                }
            }
        }
        let count = self.slots.count();
        make_room(&mut self.counts, count, &mut self.lease)?;
        let counts = &mut self.counts[..];
        match block.weights {
            None if codes == Codes::All => {
                add(counts, numbers);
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
        self.subs.pass(block, at, numbers, count)
    }

    /// Counts values without working out numbers first, if there are few
    /// possible buckets or many values.
    #[inline(always)]
    fn count_only(
        &mut self,
        block: &Block<'_>,
        fetched: &Fetched,
        code: impl Fn(u64) -> Option<u64> + Copy,
    ) -> Result<bool> {
        let before = self.slots.spread(block.buckets, self.seen);
        self.slots.prepare(block.buckets)?;
        let Some(width) = self.slots.direct() else { return Ok(false) };
        let number = |owner: u32, code: u64| (u64::from(owner) * width + code) as usize;
        if let Some(before) = before {
            let counts = std::mem::take(&mut self.counts);
            make_room(&mut self.counts, self.slots.count(), &mut self.lease)?;
            for ((owner, code), count) in before.into_iter().zip(counts) {
                self.counts[number(owner, code)] = count;
            }
        }
        make_room(&mut self.counts, self.slots.count(), &mut self.lease)?;
        let counts = &mut self.counts[..];
        visit(fetched, block.owners, |raw, owner| {
            if let Some(code) = code(raw) {
                counts[number(owner, code)] += 1;
            }
        });
        Ok(true)
    }

    /// The buckets inside each of these, in no order.
    pub fn counted(&self, owners: &[u32]) -> Vec<Vec<Counted>> {
        let mut out = vec![Vec::new(); owners.len()];
        self.each(owners, |place, bucket| out[place].push(bucket));
        out
    }

    /// Calls `with` for each bucket inside of these, with the place of the
    /// one it is in.
    #[inline(always)]
    pub fn each(&self, owners: &[u32], mut with: impl FnMut(usize, Counted)) {
        if let Some(width) = self.slots.direct() {
            for (place, &owner) in owners.iter().enumerate() {
                let first = u64::from(owner) * width;
                let own = self.counts.iter().skip(first as usize).take(width as usize);
                for (code, &count) in (0..).zip(own).filter(|(_, count)| **count > 0) {
                    with(place, Counted { code, number: (first + code) as u32, count });
                }
            }
            return;
        }
        if let ([owner], Some(codes)) = (owners, self.slots.codes_of_only()) {
            if *owner == 0 {
                for (number, (&count, code)) in self.counts.iter().zip(codes).enumerate() {
                    if count > 0 {
                        with(0, Counted { code, number: number as u32, count });
                    }
                }
            }
            return;
        }
        let there = owners.iter().copied().filter(|&owner| owner != NOWHERE);
        let last = there.max().map_or(0, |last| last as usize + 1);
        let mut places = vec![NOWHERE; last];
        for (place, owner) in owners.iter().enumerate() {
            if let Some(slot) = places.get_mut(*owner as usize) {
                *slot = place as u32;
            }
        }
        for (number, &count) in self.counts.iter().enumerate().filter(|(_, count)| **count > 0) {
            let (owner, code) = self.slots.get(number as u32);
            if let Some(&place) = places.get(owner as usize)
                && place != NOWHERE
            {
                with(place as usize, Counted { code, number: number as u32, count });
            }
        }
    }

    /// Finishes what is inside these buckets.
    pub fn groups(&mut self, wanted: &[Vec<Counted>]) -> Result<Vec<Vec<Group>>> {
        let numbers: Vec<u32> = wanted.iter().flatten().map(|bucket| bucket.number).collect();
        let mut subs: std::vec::IntoIter<Vec<Partial>> = self.subs.finish(&numbers)?.into_iter();
        let mut group =
            |bucket: &Counted| Group { count: bucket.count, subs: subs.next().unwrap_or_default() };
        Ok(wanted.iter().map(|buckets| buckets.iter().map(&mut group).collect()).collect())
    }

    /// The same in the order of their codes, with the keys of these.
    pub fn keyed(&mut self, mut wanted: Vec<Vec<Counted>>, key: impl Fn(u64) -> Key) -> Result<Vec<Partial>> {
        wanted.iter_mut().for_each(|buckets| buckets.sort_unstable_by_key(|bucket| bucket.code));
        let groups = self.groups(&wanted)?;
        let part = |(buckets, groups): (Vec<Counted>, Vec<Group>)| {
            if buckets.is_empty() {
                return Partial::Nothing;
            }
            let keys = buckets.iter().map(|bucket| key(bucket.code));
            Partial::Keyed(Box::new(Keyed { buckets: keys.zip(groups).collect(), ..Keyed::default() }))
        };
        Ok(wanted.into_iter().zip(groups).map(part).collect())
    }
}

/// Counts one for each of these numbers.
fn add(counts: &mut [u64], numbers: &[u32]) {
    /// Of so few, one often comes up twice in a row, and then the second
    /// has to wait for the first. Counted in turns they need not.
    const FEW: usize = 16;
    const TURNS: usize = 4;
    if counts.len() > FEW || numbers.len() < 8 * FEW {
        numbers.iter().for_each(|&number| counts[number as usize] += 1);
        return;
    }
    let mut parts = [[0u32; FEW]; TURNS];
    let (turns, rest) = numbers.as_chunks::<TURNS>();
    for numbers in turns {
        for (part, number) in parts.iter_mut().zip(numbers) {
            part[*number as usize % FEW] += 1;
        }
    }
    rest.iter().for_each(|&number| counts[number as usize] += 1);
    for (at, count) in counts.iter_mut().enumerate() {
        *count += parts.iter().map(|part| u64::from(part[at])).sum::<u64>();
    }
}

fn make_room(counts: &mut Vec<u64>, count: u32, lease: &mut Lease) -> Result<()> {
    let count = count as usize;
    if counts.len() >= count {
        return Ok(());
    }
    // In steps, as there may be more with every block.
    counts.resize((counts.len() * 2).clamp(count, count + (1 << 20)), 0);
    lease.hold(8 * counts.capacity())
}
