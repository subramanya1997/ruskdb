//! Numbers for buckets, which are found by the bucket of the parent and a
//! value.

use ruskdb_common::Result;

use super::block::{Lease, NOWHERE, Owners};
use super::column::Fetched;
use super::value::mix;

/// Possible buckets up to which each has a number whether it occurs or not.
const DIRECT: u64 = 1 << 14;
/// The same if something is kept inside of buckets.
const DIRECT_WITH_SUBS: u64 = 1 << 11;
/// The same once there have been as many values.
const SPREAD: u64 = 1 << 20;
/// Possible buckets up to which each has a place in a list.
const LISTED: u64 = 1 << 22;

/// Gives a number to each (owner, code) there is.
pub(crate) struct Slots {
    how: How,
    /// Codes are less than this.
    width: u64,
    direct: u64,
    /// What each number stands for, unless that can be worked out.
    known: Vec<(u32, u64)>,
    /// Numbers given out, or that could be.
    count: u32,
    /// How many buckets the parent has.
    buckets: u32,
    lease: Lease,
}

enum How {
    /// The number is worked out.
    Direct,
    /// It is in a list, plus one.
    Listed(Vec<u32>),
    /// It is in a hash table, plus one.
    Hashed(Vec<u32>),
}

impl Slots {
    /// For codes less than `width`.
    pub fn new(width: u64, with_subs: bool, lease: Lease) -> Self {
        let direct = if with_subs { DIRECT_WITH_SUBS } else { DIRECT };
        Self { how: How::Direct, width, direct, known: Vec::new(), count: 0, buckets: 0, lease }
    }

    /// All numbers given out are less than this.
    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn get(&self, number: u32) -> (u32, u64) {
        match &self.how {
            How::Direct => ((u64::from(number) / self.width) as u32, u64::from(number) % self.width),
            _ => self.known[number as usize],
        }
    }

    /// The codes of all numbers in turn, if the parent has one bucket and
    /// they have to be looked up.
    pub fn codes_of_only(&self) -> Option<impl Iterator<Item = u64>> {
        (self.buckets <= 1 && self.direct().is_none()).then(|| self.known.iter().map(|(_, code)| *code))
    }

    /// The width, if the number of a bucket is that of the parent's times
    /// the width plus the code, whether or not any document is in it.
    #[inline]
    pub fn direct(&self) -> Option<u64> {
        matches!(self.how, How::Direct).then_some(self.width)
    }

    /// Changes over to [`direct`](Self::direct) numbers if `seen` values are
    /// enough for that. Returns what the numbers up to now stood for.
    pub fn spread(&mut self, buckets: u32, seen: u64) -> Option<Vec<(u32, u64)>> {
        let possible = u64::from(buckets).saturating_mul(self.width);
        if matches!(self.how, How::Direct) || possible > SPREAD.min(seen) {
            return None;
        }
        self.how = How::Direct;
        self.direct = possible;
        self.count = possible as u32;
        Some(std::mem::take(&mut self.known))
    }

    /// Prepares for a parent with this many buckets, as
    /// [`assign`](Self::assign) does by itself.
    pub fn prepare(&mut self, buckets: u32) -> Result<()> {
        self.buckets = buckets;
        let possible = u64::from(buckets).saturating_mul(self.width);
        match &mut self.how {
            How::Direct if possible <= self.direct => {
                self.count = possible as u32;
                return Ok(());
            }
            How::Direct => {
                let known = (0..self.count).map(|number| self.get(number)).collect();
                self.known = known;
                self.how = How::Listed(Vec::new());
                return self.prepare(buckets);
            }
            How::Listed(list) if possible <= LISTED => {
                if (list.len() as u64) < possible {
                    let room = possible.max(2 * list.len() as u64).min(LISTED);
                    let mut wider = vec![0; room as usize];
                    if list.is_empty() {
                        for (number, (owner, code)) in self.known.iter().enumerate() {
                            wider[(u64::from(*owner) * self.width + code) as usize] = number as u32 + 1;
                        }
                    } else {
                        // Later owners come after earlier ones.
                        wider[..list.len()].copy_from_slice(list);
                    }
                    *list = wider;
                }
            }
            How::Listed(_) => {
                self.how = How::Hashed(Vec::new());
                self.make_room();
            }
            How::Hashed(_) => {}
        }
        self.account()
    }

    fn account(&mut self) -> Result<()> {
        let list = match &self.how {
            How::Direct => 0,
            How::Listed(list) | How::Hashed(list) => 4 * list.capacity(),
        };
        self.lease.hold(list + self.known.capacity() * size_of::<(u32, u64)>())
    }

    #[inline(always)]
    fn hash(owner: u32, code: u64) -> usize {
        mix(code ^ u64::from(owner).wrapping_mul(0x9e37_79b9_7f4a_7c15)) as usize
    }

    /// Makes the hash table fit for the next block.
    fn make_room(&mut self) {
        let How::Hashed(table) = &mut self.how else { return };
        let wanted = (2 * (self.known.len() + super::block::BLOCK)).next_power_of_two().max(4096);
        if table.len() >= wanted {
            return;
        }
        *table = vec![0; 2 * wanted];
        let mask = table.len() - 1;
        for (number, (owner, code)) in self.known.iter().enumerate() {
            let mut at = Self::hash(*owner, *code) & mask;
            while table[at] != 0 {
                at = (at + 1) & mask;
            }
            table[at] = number as u32 + 1;
        }
    }

    /// The number of the bucket each value belongs to. `code` tells its code,
    /// or that it belongs to none.
    #[inline(always)]
    pub fn assign(
        &mut self,
        fetched: &Fetched,
        owners: Owners<'_>,
        buckets: u32,
        code: impl Fn(u64) -> Option<u64> + Copy,
        out: &mut Vec<u32>,
    ) -> Result<()> {
        self.prepare(buckets)?;
        self.make_room();
        out.clear();
        let width = self.width;
        let known = &mut self.known;
        match &mut self.how {
            How::Direct => {
                each(fetched, owners, code, out, |owner, code| (u64::from(owner) * width + code) as u32)
            }
            How::Listed(list) => each(fetched, owners, code, out, |owner, code| {
                let place = &mut list[(u64::from(owner) * width + code) as usize];
                if *place == 0 {
                    known.push((owner, code));
                    *place = known.len() as u32;
                }
                *place - 1
            }),
            How::Hashed(table) => {
                // Several values of a document may be more than there is
                // room for.
                let mut short = false;
                let mask = table.len() - 1;
                each(fetched, owners, code, out, |owner, code| {
                    let mut at = Self::hash(owner, code) & mask;
                    loop {
                        match table[at] {
                            0 if known.len() * 4 >= table.len() * 3 => {
                                short = true;
                                return NOWHERE;
                            }
                            0 => {
                                known.push((owner, code));
                                table[at] = known.len() as u32;
                                return known.len() as u32 - 1;
                            }
                            number if known[number as usize - 1] == (owner, code) => return number - 1,
                            _ => at = (at + 1) & mask,
                        }
                    }
                });
                if short {
                    self.make_room();
                    return self.assign(fetched, owners, buckets, code, out);
                }
            }
        }
        if !matches!(self.how, How::Direct) {
            self.count = self.known.len() as u32;
        }
        self.account()
    }
}

#[inline(always)]
fn each(
    fetched: &Fetched,
    owners: Owners<'_>,
    code: impl Fn(u64) -> Option<u64>,
    out: &mut Vec<u32>,
    mut number: impl FnMut(u32, u64) -> u32,
) {
    let mut one = |raw: u64, owner: u32| code(raw).map_or(NOWHERE, |code| number(owner, code));
    let raws = &fetched.raws;
    // Pushing one by one would check for room each time.
    match owners {
        Owners::All(owner) => out.extend(raws.iter().map(|&raw| one(raw, owner))),
        Owners::Each(owners) if fetched.aligned => {
            out.extend(raws.iter().zip(owners).map(|(&raw, &owner)| one(raw, owner)));
        }
        Owners::Each(owners) => {
            out.extend(raws.iter().zip(&fetched.at).map(|(&raw, &at)| one(raw, owners[at as usize])));
        }
    }
}

/// Calls `with` for each value and the bucket of the parent it is in.
#[inline(always)]
pub(crate) fn visit(fetched: &Fetched, owners: Owners<'_>, mut with: impl FnMut(u64, u32)) {
    let raws = &fetched.raws;
    match owners {
        Owners::All(owner) => raws.iter().for_each(|&raw| with(raw, owner)),
        Owners::Each(owners) if fetched.aligned => {
            raws.iter().zip(owners).for_each(|(&raw, &owner)| with(raw, owner));
        }
        Owners::Each(owners) => {
            raws.iter().zip(&fetched.at).for_each(|(&raw, &at)| with(raw, owners[at as usize]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggs::block::Budget;
    use std::collections::HashMap;

    /// Numbers stay the same as the parent grows, through every way of
    /// finding them.
    #[test]
    fn numbers_stay() {
        for width in [3u64, 1000, 1 << 17, u64::MAX] {
            let mut slots = Slots::new(width, false, Lease::new(&Budget::new()));
            let mut seen: HashMap<u32, (u32, u64)> = HashMap::new();
            let mut out = Vec::new();
            for round in 1..60u32 {
                let buckets = round * 3;
                let owners: Vec<u32> = (0..900).map(|i| mix(i + u64::from(round)) as u32 % buckets).collect();
                let raws: Vec<u64> =
                    owners.iter().map(|&o| mix(u64::from(o * 7 % 50)) % width.min(1 << 40)).collect();
                let fetched = Fetched::one_each(raws);
                let odd = |raw: u64| (raw % 10 != 7).then_some(raw);
                slots.assign(&fetched, Owners::Each(&owners), buckets, odd, &mut out).unwrap();
                for ((number, owner), raw) in out.iter().zip(&owners).zip(&fetched.raws) {
                    if raw % 10 == 7 {
                        assert_eq!(*number, NOWHERE);
                        continue;
                    }
                    assert!(*number < slots.count());
                    assert_eq!(slots.get(*number), (*owner, *raw));
                    assert_eq!(*seen.entry(*number).or_insert((*owner, *raw)), (*owner, *raw));
                }
            }
        }
    }
}
